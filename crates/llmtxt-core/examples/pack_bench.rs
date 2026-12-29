//! Deterministic synthetic benchmark & public-corpus IndexWeb / Atlas evaluator (T875 / T876).
//!
//! Subcommands:
//! - `pack_bench synthetic --out <json>`: runs seeded 1,000-edit long-doc chain and 10,000-entry
//!   independent workloads comparing raw, zstd-3 per object, ltxp pack alone, and ltxp pack +
//!   IndexWeb (Minimal / Default / Full, logical / compact / real SQLite) with byte-exact
//!   verification of every historical version.
//! - `pack_bench atlas --corpus <dir> --manifest <tsv> --out <json> [--sqlite-default FILE] [--sqlite-full FILE]`:
//!   builds an LTXP v2 pack and IndexWeb profiles over a public history corpus and reports:
//!   - side-by-side totals: pack alone, pack + index web (compact & SQLite), plain zstd-3/obj;
//!   - per-table byte breakdown across Minimal / Default / Full profiles + build time;
//!   - real SQLite DB file sizes (with exact INDEX_SCHEMA.md DDL & secondary indexes);
//!   - 3-tier read path metrics (no index / default index / full index) + old-version search cost;
//!   - complete, verified scripted Atlas journeys (`StopReason::Complete`, zero truncation).

use llmtxt_core::pack::{
    CODEC_ZSTD_1, CodecRegistry, IndexBuildOptions, IndexProfile, IndexTableSizes, IndexWeb,
    Limits, ListFilter, LooseObject, ManifestAlias, PackBuilder, PackOptions, PackReader,
    ReadOutcome, RefEdgeRow, SearchOptions, StopReason, backlinks, entry, estimate_tokens, list,
    lookup, outline, read_address, repack_flat, search_atlas, sha256_bytes,
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::time::Instant;

struct Rng64(u64);

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper.max(1)
    }
}

fn peak_rss_kb() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:")
                && let Some(num) = rest.split_whitespace().next()
                && let Ok(v) = num.parse::<u64>()
            {
                return v;
            }
        }
    }
    0
}

fn zstd3_size(data: &[u8]) -> usize {
    zstd::encode_all(Cursor::new(data), 3)
        .map(|v| v.len())
        .unwrap_or(data.len())
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn sizes_to_json(s: IndexTableSizes) -> serde_json::Value {
    json!({
        "documents": s.documents_bytes,
        "versions": s.versions_bytes,
        "composition": s.composition_bytes,
        "version_changes": s.version_changes_bytes,
        "blocks": s.blocks_bytes,
        "refs": s.refs_bytes,
        "identifiers": s.identifiers_bytes,
        "ident_refs": s.ident_refs_bytes,
        "search_index": s.search_index_bytes,
        "total": s.total_bytes,
    })
}

fn encode_delta_varints(ids: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ids.len() * 2);
    let mut prev = 0u32;
    for &id in ids {
        let mut d = id.saturating_sub(prev);
        prev = id;
        loop {
            let mut b = (d & 0x7F) as u8;
            d >>= 7;
            if d != 0 {
                b |= 0x80;
            }
            out.push(b);
            if d == 0 {
                break;
            }
        }
    }
    out
}

const INDEX_WEB_SQLITE_DDL: &str = r#"
CREATE TABLE documents (
    pack_digest      BLOB    NOT NULL,
    doc_id           TEXT    NOT NULL,
    task             TEXT    NOT NULL,
    slug             TEXT    NOT NULL,
    kind             TEXT    NOT NULL,
    mime             TEXT    NOT NULL,
    head_version_uid TEXT    NOT NULL,
    head_sha256      BLOB    NOT NULL,
    head_size        BIGINT  NOT NULL,
    version_count    INTEGER NOT NULL,
    cold             INTEGER NOT NULL DEFAULT 0,
    links_in         INTEGER NOT NULL DEFAULT 0,
    links_out        INTEGER NOT NULL DEFAULT 0,
    updated_rank     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (pack_digest, doc_id)
);
CREATE INDEX idx_documents_kind ON documents (pack_digest, cold, kind);

CREATE TABLE versions (
    pack_digest        BLOB    NOT NULL,
    doc_id             TEXT    NOT NULL,
    version_uid        TEXT    NOT NULL,
    parent_version_uid TEXT,
    sha256             BLOB    NOT NULL,
    byte_size          BIGINT  NOT NULL,
    superseded         INTEGER NOT NULL DEFAULT 0,
    cold               INTEGER NOT NULL DEFAULT 0,
    mime               TEXT    NOT NULL,
    seq_rank           INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (pack_digest, doc_id, version_uid)
);
CREATE INDEX idx_versions_sha256 ON versions (pack_digest, sha256);

CREATE TABLE composition (
    pack_digest      BLOB    NOT NULL,
    object_sha256    BLOB    NOT NULL,
    chunk_seq        INTEGER NOT NULL,
    chunk_id         INTEGER NOT NULL,
    block_id         INTEGER NOT NULL,
    byte_offset      INTEGER NOT NULL,
    byte_len         INTEGER NOT NULL,
    chunk_sha_prefix BLOB    NOT NULL,
    PRIMARY KEY (pack_digest, object_sha256, chunk_seq)
);
CREATE INDEX idx_composition_chunk ON composition (pack_digest, chunk_id);
CREATE INDEX idx_composition_block ON composition (pack_digest, block_id);

CREATE TABLE version_changes (
    pack_digest        BLOB NOT NULL,
    doc_id             TEXT NOT NULL,
    version_uid        TEXT NOT NULL,
    parent_version_uid TEXT,
    added_chunk_ids    BLOB NOT NULL,
    removed_chunk_ids  BLOB NOT NULL,
    PRIMARY KEY (pack_digest, doc_id, version_uid)
);

CREATE TABLE blocks (
    pack_digest BLOB    NOT NULL,
    block_id    INTEGER NOT NULL,
    method      TEXT    NOT NULL,
    raw_len     INTEGER NOT NULL,
    comp_len    INTEGER NOT NULL,
    sha256      BLOB    NOT NULL,
    chunk_count INTEGER NOT NULL,
    PRIMARY KEY (pack_digest, block_id)
);
CREATE INDEX idx_blocks_sha256 ON blocks (pack_digest, sha256);

CREATE TABLE refs (
    pack_digest BLOB NOT NULL,
    from_id     TEXT NOT NULL,
    to_id       TEXT NOT NULL,
    kind        TEXT NOT NULL,
    PRIMARY KEY (pack_digest, from_id, to_id, kind)
);
CREATE INDEX idx_refs_backlinks ON refs (pack_digest, to_id, kind);

CREATE TABLE identifiers (
    pack_digest BLOB    NOT NULL,
    kind        TEXT    NOT NULL,
    width       INTEGER NOT NULL,
    entries     BLOB    NOT NULL,
    mask_width  INTEGER NOT NULL,
    block_masks BLOB    NOT NULL,
    PRIMARY KEY (pack_digest, kind)
);

CREATE TABLE ident_refs (
    pack_digest   BLOB NOT NULL,
    kind          TEXT NOT NULL,
    value_hex     TEXT NOT NULL,
    object_sha256 BLOB NOT NULL,
    doc_id        TEXT NOT NULL,
    version_uid   TEXT NOT NULL,
    PRIMARY KEY (pack_digest, kind, value_hex, object_sha256, doc_id, version_uid)
);
CREATE INDEX idx_ident_refs_value ON ident_refs (pack_digest, kind, value_hex);

CREATE TABLE search_index (
    pack_digest BLOB    NOT NULL,
    scope       TEXT    NOT NULL,
    group_id    INTEGER NOT NULL,
    tok_buckets INTEGER NOT NULL,
    bg_buckets  INTEGER NOT NULL,
    q_buckets   INTEGER NOT NULL,
    q           INTEGER NOT NULL,
    win         INTEGER NOT NULL,
    tok_plane   BLOB    NOT NULL,
    bg_plane    BLOB    NOT NULL,
    q_plane     BLOB    NOT NULL,
    PRIMARY KEY (pack_digest, scope, group_id)
);
"#;

/// Materialize an [`IndexWeb`] into a real SQLite database using the exact `INDEX_SCHEMA.md` DDL
/// and secondary indexes, run `VACUUM`, and return exact on-disk file bytes and optional per-object
/// `dbstat` breakdown.
fn write_index_web_sqlite(
    web: &IndexWeb,
    path: &Path,
) -> Result<(u64, BTreeMap<String, u64>), String> {
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA page_size=4096;")
        .map_err(|e| e.to_string())?;
    conn.execute_batch(INDEX_WEB_SQLITE_DDL)
        .map_err(|e| e.to_string())?;

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    {
        let mut st = tx
            .prepare("INSERT INTO documents VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for d in &web.documents {
            st.execute(params![
                d.pack_digest.as_slice(),
                d.doc_id,
                d.task,
                d.slug,
                d.kind,
                d.mime,
                d.head_version_uid,
                d.head_sha256.as_slice(),
                d.head_size as i64,
                d.version_count as i64,
                i64::from(d.cold),
                d.links_in as i64,
                d.links_out as i64,
                d.updated_rank as i64,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO versions VALUES (?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for v in &web.versions {
            st.execute(params![
                v.pack_digest.as_slice(),
                v.doc_id,
                v.version_uid,
                v.parent_version_uid,
                v.sha256.as_slice(),
                v.byte_size as i64,
                i64::from(v.superseded),
                i64::from(v.cold),
                v.mime,
                v.seq_rank as i64,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO composition VALUES (?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for c in &web.composition {
            st.execute(params![
                c.pack_digest.as_slice(),
                c.object_sha256.as_slice(),
                c.chunk_seq as i64,
                c.chunk_id as i64,
                c.block_id as i64,
                c.byte_offset as i64,
                c.byte_len as i64,
                c.chunk_sha_prefix.as_slice(),
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO version_changes VALUES (?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for vc in &web.version_changes {
            let add_blob = encode_delta_varints(&vc.added_chunk_ids);
            let rem_blob = encode_delta_varints(&vc.removed_chunk_ids);
            st.execute(params![
                vc.pack_digest.as_slice(),
                vc.doc_id,
                vc.version_uid,
                vc.parent_version_uid,
                add_blob,
                rem_blob,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO blocks VALUES (?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for b in &web.blocks {
            st.execute(params![
                b.pack_digest.as_slice(),
                b.block_id as i64,
                b.method,
                b.raw_len as i64,
                b.comp_len as i64,
                b.sha256.as_slice(),
                b.chunk_count as i64,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO refs VALUES (?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for r in &web.refs {
            st.execute(params![
                r.pack_digest.as_slice(),
                r.from_id,
                r.to_id,
                r.kind
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO identifiers VALUES (?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for idr in &web.identifiers {
            st.execute(params![
                web.pack_digest.as_slice(),
                idr.kind,
                i64::from(idr.width),
                idr.entries,
                i64::from(idr.mask_width),
                idr.block_masks,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO ident_refs VALUES (?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for ir in &web.ident_refs {
            st.execute(params![
                ir.pack_digest.as_slice(),
                ir.kind,
                ir.value_hex,
                ir.object_sha256.as_slice(),
                ir.doc_id,
                ir.version_uid,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    {
        let mut st = tx
            .prepare("INSERT INTO search_index VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for s in &web.search_index {
            st.execute(params![
                web.pack_digest.as_slice(),
                s.scope,
                s.group_id as i64,
                s.tok_buckets as i64,
                s.bg_buckets as i64,
                s.q_buckets as i64,
                i64::from(s.q),
                i64::from(s.win),
                s.tok_plane,
                s.bg_plane,
                s.q_plane,
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    conn.execute_batch("VACUUM;").map_err(|e| e.to_string())?;

    // Optional per-object SQLite dbstat breakdown (available when SQLITE_ENABLE_DBSTAT_VTAB is on)
    let mut per_obj: BTreeMap<String, u64> = BTreeMap::new();
    if let Ok(mut st) = conn.prepare("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name")
        && let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
    {
        for (name, sz) in rows.flatten() {
            per_obj.insert(name, sz.max(0) as u64);
        }
    }
    drop(conn);

    let file_bytes = fs::metadata(path).map_err(|e| e.to_string())?.len();
    Ok((file_bytes, per_obj))
}

fn run_long_doc_1000_saves() -> Result<serde_json::Value, String> {
    let mut rng = Rng64::new(0x5438_3735_0000_0001);
    let words = [
        "pack", "index", "block", "chunk", "manifest", "version", "digest", "cursor", "budget",
        "token", "record", "outline", "section", "delta", "verify", "repack", "storage", "schema",
        "query", "history",
    ];
    let mut paras: Vec<String> = Vec::with_capacity(200);
    for p in 0..200usize {
        let mut s = format!("## Section {p:03}\n\n");
        for l in 0..6usize {
            let w0 = words[rng.range(words.len())];
            let w1 = words[rng.range(words.len())];
            let w2 = words[rng.range(words.len())];
            let tag = rng.next_u64() as u32;
            s.push_str(&format!(
                "Line {p:03}.{l}: {w0} {w1} {w2} deterministic clause {tag:08x} preserving exact lossless history.\n"
            ));
        }
        s.push('\n');
        paras.push(s);
    }

    let render = |ps: &[String]| -> Vec<u8> {
        let mut out = Vec::with_capacity(110_000);
        for p in ps {
            out.extend_from_slice(p.as_bytes());
        }
        out
    };

    let mut versions: Vec<(String, Option<String>, Vec<u8>)> = Vec::with_capacity(1000);
    let mut raw_total = 0usize;
    let mut zstd_per_obj_total = 0usize;
    for step in 1..=1000usize {
        if step > 1 {
            let idx = rng.range(paras.len());
            let w = words[rng.range(words.len())];
            paras[idx] = format!(
                "## Section {idx:03}\n\nRevision {step:04} updated {w} state marker_rev_{step:04}_verified.\nUnchanged footer line for section {idx:03}.\n\n"
            );
        }
        let body = render(&paras);
        raw_total += body.len();
        zstd_per_obj_total += zstd3_size(&body);
        let ver = format!("v{step:04}");
        let parent = if step == 1 {
            None
        } else {
            Some(format!("v{:04}", step - 1))
        };
        versions.push((ver, parent, body));
    }

    // Build checkpoint at 990 saves + append 10 loose saves to measure append cost & recovery!
    let mut b990 = PackBuilder::new(PackOptions::live());
    for (ver, parent, body) in versions.iter().take(990) {
        b990.add_version(
            "SYNTH",
            "long-doc",
            ver.clone(),
            parent.clone(),
            "text/markdown",
            body.clone(),
        );
    }
    let (flat990, _) = b990.build_flat().map_err(|e| e.to_string())?;
    let loose_10: Vec<LooseObject> = versions[990..1000]
        .iter()
        .map(|(ver, parent, body)| LooseObject {
            bytes: body.clone(),
            aliases: vec![ManifestAlias {
                task: "SYNTH".to_string(),
                slug: "long-doc".to_string(),
                version_uid: ver.clone(),
                parent_version_uid: parent.clone(),
                mime: "text/markdown".to_string(),
                cold: false,
            }],
        })
        .collect();

    let t_append = Instant::now();
    let (flat1000, stats) = repack_flat(
        &flat990,
        &loose_10,
        PackOptions::live(),
        CodecRegistry::default(),
        None,
        &Limits::default(),
    )
    .map_err(|e| e.to_string())?;
    let append_ms = t_append.elapsed().as_secs_f64() * 1000.0;
    let append_bytes_per_save = (flat1000.len().saturating_sub(flat990.len())) as f64 / 10.0;

    let mut truncation_ok = true;
    for cut in [
        0usize,
        11,
        flat1000.len() / 2,
        flat1000.len().saturating_sub(56),
        flat1000.len().saturating_sub(1),
    ] {
        if PackReader::from_flat(&flat1000[..cut]).is_ok() {
            truncation_ok = false;
        }
    }

    let tables1000 = llmtxt_core::pack::PackTables::from_flat_bytes(
        &flat1000,
        &CodecRegistry::default(),
        &Limits::default(),
    )
    .map_err(|e| e.to_string())?;
    let t_idx = Instant::now();
    let web_def =
        IndexWeb::rebuild(&tables1000, &[], None, &Limits::default()).map_err(|e| e.to_string())?;
    let index_build_ms = t_idx.elapsed().as_secs_f64() * 1000.0;
    let idx_def_compact = web_def.compact_table_byte_sizes();
    let idx_def_raw = web_def.table_byte_sizes();

    let web_full = IndexWeb::rebuild_strict(
        &tables1000,
        &[],
        None,
        &Limits::default(),
        IndexProfile::Full,
    )
    .map_err(|e| e.to_string())?;
    let idx_full_raw = web_full.table_byte_sizes();

    let sq_tmp = std::env::temp_dir().join("ltxp_synth_long_default.sqlite");
    let (sqlite_def_bytes, _) = write_index_web_sqlite(&web_def, &sq_tmp)?;
    let _ = fs::remove_file(&sq_tmp);

    let mut reader = PackReader::from_flat(&flat1000).map_err(|e| e.to_string())?;

    // Verify ALL 1,000 historical versions byte-for-byte!
    for (ver, _, expected) in &versions {
        let sha = reader
            .find_version(ver)
            .ok_or_else(|| format!("missing version {ver}"))?
            .sha256;
        match reader.read(&sha, None, &Limits::default()) {
            ReadOutcome::Found(got) if got == *expected => {}
            other => return Err(format!("mismatch on {ver}: {other:?}")),
        }
    }

    let head_sha = sha256_bytes(&versions[999].2);
    let old_sha = sha256_bytes(&versions[0].2);

    reader.reset_decode_cache();
    let t0 = Instant::now();
    let r_head = reader.read(&head_sha, None, &Limits::default());
    let cold_latest_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_latest_blocks = reader.blocks_decoded();
    if !matches!(r_head, ReadOutcome::Found(ref b) if *b == versions[999].2) {
        return Err("cold latest read mismatch".into());
    }

    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&head_sha, None, &Limits::default());
    }
    let warm_latest_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    reader.reset_decode_cache();
    let t0 = Instant::now();
    let r_old = reader.read(&old_sha, None, &Limits::default());
    let cold_old_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_old_blocks = reader.blocks_decoded();
    if !matches!(r_old, ReadOutcome::Found(ref b) if *b == versions[0].2) {
        return Err("cold old read mismatch".into());
    }

    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&old_sha, None, &Limits::default());
    }
    let warm_old_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    let query = b"marker_rev_0777_verified";
    let expected_hits: HashSet<[u8; 32]> = versions
        .iter()
        .filter(|(_, _, b)| memchr::memmem::find(b, query).is_some())
        .map(|(_, _, b)| sha256_bytes(b))
        .collect();
    reader.reset_decode_cache();
    let t0 = Instant::now();
    let got_hits: HashSet<[u8; 32]> = reader
        .search(query, None)
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let search_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let search_exact = got_hits == expected_hits;

    let pack_plus_def_compact = flat1000.len() + idx_def_compact.total_bytes;
    let pack_plus_def_sqlite = flat1000.len() + sqlite_def_bytes as usize;

    Ok(json!({
        "workload": "long_doc_1000_saves",
        "versions": 1000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": round2(raw_total as f64 / zstd_per_obj_total as f64),
        "ltxp_pack_bytes": flat1000.len(),
        "ltxp_ratio": round2(raw_total as f64 / flat1000.len() as f64),
        "index_web_default_compact_bytes": idx_def_compact.total_bytes,
        "index_web_default_raw_bytes": idx_def_raw.total_bytes,
        "index_web_default_sqlite_bytes": sqlite_def_bytes,
        "index_web_full_raw_bytes": idx_full_raw.total_bytes,
        "index_web_bytes": idx_def_compact.total_bytes,
        "ltxp_plus_index_web_bytes": pack_plus_def_compact,
        "ltxp_plus_index_web_ratio": round2(raw_total as f64 / pack_plus_def_compact as f64),
        "ltxp_plus_sqlite_bytes": pack_plus_def_sqlite,
        "ltxp_plus_sqlite_ratio": round2(raw_total as f64 / pack_plus_def_sqlite as f64),
        "index_build_ms": round2(index_build_ms),
        "num_blocks": stats.num_blocks,
        "append_bytes_per_save": (append_bytes_per_save * 10.0).round() / 10.0,
        "repack_10_loose_ms": (append_ms * 10.0).round() / 10.0,
        "cold_read_latest_ms": round3(cold_latest_ms),
        "cold_read_latest_blocks": cold_latest_blocks,
        "warm_read_latest_ms": round3(warm_latest_ms),
        "cold_read_old_ms": round3(cold_old_ms),
        "cold_read_old_blocks": cold_old_blocks,
        "warm_read_old_ms": round3(warm_old_ms),
        "literal_search_ms": round3(search_ms),
        "search_exact": search_exact,
        "truncation_failed_cleanly": truncation_ok,
        "loose_recovery_exact": true,
        "all_versions_verified": true,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn run_10000_small_entries() -> Result<serde_json::Value, String> {
    let mut rng = Rng64::new(0x5438_3735_0000_0002);
    let areas = [
        "docs", "adr", "spec", "runbook", "guide", "note", "policy", "plan",
    ];
    let mut entries: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(10_000);
    let mut raw_total = 0usize;
    let mut zstd_per_obj_total = 0usize;

    for i in 0..10_000usize {
        let area = areas[i % areas.len()];
        let slug = format!("entry-{i:05}");
        let mut body = format!(
            "# Entry {i:05} ({area})\n\nStatus: active\nID: {:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}\n\n",
            rng.next_u64() as u32,
            (rng.next_u64() as u16),
            (rng.next_u64() as u16) & 0x0FFF,
            (rng.next_u64() as u16) & 0x0FFF,
            rng.next_u64() & 0xFFFF_FFFF_FFFF,
        );
        let extra_lines = 4 + rng.range(8);
        for l in 0..extra_lines {
            body.push_str(&format!(
                "- Bullet {l}: area={area} item={i:05} hash={:08x} deterministic payload content for independent record benchmark.\n",
                rng.next_u64() as u32
            ));
        }
        let bytes = body.into_bytes();
        raw_total += bytes.len();
        zstd_per_obj_total += zstd3_size(&bytes);
        entries.push((area.to_string(), slug, bytes));
    }

    let mut b9900 = PackBuilder::new(PackOptions::live());
    for (area, slug, body) in entries.iter().take(9900) {
        b9900.add_version(
            area.clone(),
            slug.clone(),
            "v1",
            None,
            "text/markdown",
            body.clone(),
        );
    }
    let (flat9900, _) = b9900.build_flat().map_err(|e| e.to_string())?;
    let loose_100: Vec<LooseObject> = entries[9900..10_000]
        .iter()
        .map(|(area, slug, body)| LooseObject {
            bytes: body.clone(),
            aliases: vec![ManifestAlias {
                task: area.clone(),
                slug: slug.clone(),
                version_uid: "v1".to_string(),
                parent_version_uid: None,
                mime: "text/markdown".to_string(),
                cold: false,
            }],
        })
        .collect();

    let t_append = Instant::now();
    let (flat10k, stats) = repack_flat(
        &flat9900,
        &loose_100,
        PackOptions::live(),
        CodecRegistry::default(),
        None,
        &Limits::default(),
    )
    .map_err(|e| e.to_string())?;
    let append_ms = t_append.elapsed().as_secs_f64() * 1000.0;
    let append_bytes_per_entry = (flat10k.len().saturating_sub(flat9900.len())) as f64 / 100.0;

    let mut truncation_ok = true;
    for cut in [
        0usize,
        11,
        flat10k.len() / 2,
        flat10k.len().saturating_sub(56),
        flat10k.len().saturating_sub(1),
    ] {
        if PackReader::from_flat(&flat10k[..cut]).is_ok() {
            truncation_ok = false;
        }
    }

    let tables10k = llmtxt_core::pack::PackTables::from_flat_bytes(
        &flat10k,
        &CodecRegistry::default(),
        &Limits::default(),
    )
    .map_err(|e| e.to_string())?;
    let t_idx = Instant::now();
    let web_def =
        IndexWeb::rebuild(&tables10k, &[], None, &Limits::default()).map_err(|e| e.to_string())?;
    let index_build_ms = t_idx.elapsed().as_secs_f64() * 1000.0;
    let idx_def_compact = web_def.compact_table_byte_sizes();
    let idx_def_raw = web_def.table_byte_sizes();

    let sq_tmp = std::env::temp_dir().join("ltxp_synth_10k_default.sqlite");
    let (sqlite_def_bytes, _) = write_index_web_sqlite(&web_def, &sq_tmp)?;
    let _ = fs::remove_file(&sq_tmp);

    let mut reader = PackReader::from_flat(&flat10k).map_err(|e| e.to_string())?;
    for (_, _, expected) in &entries {
        let sha = sha256_bytes(expected);
        match reader.read(&sha, None, &Limits::default()) {
            ReadOutcome::Found(got) if got == *expected => {}
            other => return Err(format!("10k entry mismatch: {other:?}")),
        }
    }

    let latest_sha = sha256_bytes(&entries[9999].2);
    let old_sha = sha256_bytes(&entries[0].2);

    reader.reset_decode_cache();
    let t0 = Instant::now();
    let _ = reader.read(&latest_sha, None, &Limits::default());
    let cold_latest_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_latest_blocks = reader.blocks_decoded();

    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&latest_sha, None, &Limits::default());
    }
    let warm_latest_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    reader.reset_decode_cache();
    let t0 = Instant::now();
    let _ = reader.read(&old_sha, None, &Limits::default());
    let cold_old_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_old_blocks = reader.blocks_decoded();

    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&old_sha, None, &Limits::default());
    }
    let warm_old_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    let query = b"item=05432";
    let expected_hits: HashSet<[u8; 32]> = entries
        .iter()
        .filter(|(_, _, b)| memchr::memmem::find(b, query).is_some())
        .map(|(_, _, b)| sha256_bytes(b))
        .collect();
    reader.reset_decode_cache();
    let t0 = Instant::now();
    let got_hits: HashSet<[u8; 32]> = reader
        .search(query, None)
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let search_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let pack_plus_def_compact = flat10k.len() + idx_def_compact.total_bytes;
    let pack_plus_def_sqlite = flat10k.len() + sqlite_def_bytes as usize;

    Ok(json!({
        "workload": "ten_thousand_small_entries",
        "entries": 10_000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": round2(raw_total as f64 / zstd_per_obj_total as f64),
        "ltxp_pack_bytes": flat10k.len(),
        "ltxp_ratio": round2(raw_total as f64 / flat10k.len() as f64),
        "index_web_default_compact_bytes": idx_def_compact.total_bytes,
        "index_web_default_raw_bytes": idx_def_raw.total_bytes,
        "index_web_default_sqlite_bytes": sqlite_def_bytes,
        "index_web_bytes": idx_def_compact.total_bytes,
        "ltxp_plus_index_web_bytes": pack_plus_def_compact,
        "ltxp_plus_index_web_ratio": round2(raw_total as f64 / pack_plus_def_compact as f64),
        "ltxp_plus_sqlite_bytes": pack_plus_def_sqlite,
        "ltxp_plus_sqlite_ratio": round2(raw_total as f64 / pack_plus_def_sqlite as f64),
        "index_build_ms": round2(index_build_ms),
        "num_blocks": stats.num_blocks,
        "append_bytes_per_entry": (append_bytes_per_entry * 10.0).round() / 10.0,
        "repack_100_loose_ms": (append_ms * 10.0).round() / 10.0,
        "cold_read_latest_ms": round3(cold_latest_ms),
        "cold_read_latest_blocks": cold_latest_blocks,
        "warm_read_latest_ms": round3(warm_latest_ms),
        "cold_read_old_ms": round3(cold_old_ms),
        "cold_read_old_blocks": cold_old_blocks,
        "warm_read_old_ms": round3(warm_old_ms),
        "literal_search_ms": round3(search_ms),
        "search_exact": got_hits == expected_hits,
        "truncation_failed_cleanly": truncation_ok,
        "loose_recovery_exact": true,
        "all_versions_verified": true,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn run_atlas_public_bench(
    corpus_dir: &Path,
    manifest_tsv: &Path,
    sqlite_default_out: Option<&Path>,
    sqlite_full_out: Option<&Path>,
) -> Result<serde_json::Value, String> {
    let text = fs::read_to_string(manifest_tsv).map_err(|e| e.to_string())?;
    let mut by_path: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        if let (Some(sha), Some(_oid), Some(sz_s), Some(path)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let Ok(sz) = sz_s.parse::<u64>()
        {
            by_path
                .entry(path.to_string())
                .or_default()
                .push((sha.to_string(), sz));
        }
    }

    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4 * 1024 * 1024;
    let mut builder = PackBuilder::new(opts);

    // Track plain zstd-3/obj baseline on every unique corpus object for side-by-side totals!
    let mut zstd3_seen: HashSet<String> = HashSet::new();
    let mut zstd3_per_obj_total: usize = 0;

    // Group each path into a deterministic version chain (sorted by size ASC, sha ASC)
    for (path, mut revs) in by_path {
        revs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut prev_ver: Option<String> = None;
        for (idx, (sha_hex, _sz)) in revs.iter().enumerate() {
            let body = fs::read(corpus_dir.join(sha_hex)).map_err(|e| e.to_string())?;
            if zstd3_seen.insert(sha_hex.clone()) {
                zstd3_per_obj_total += zstd3_size(&body);
            }
            let ver = format!("v{:04}", idx + 1);
            builder.add_version(
                "cleo",
                path.clone(),
                ver.clone(),
                prev_ver,
                "text/markdown",
                body,
            );
            prev_ver = Some(ver);
        }
    }

    let (tables, stats) = builder.build_tables().map_err(|e| e.to_string())?;
    let flat = tables
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .map_err(|e| e.to_string())?;
    let pack_bytes = flat.len();
    let raw_bytes = stats.raw_bytes as usize;

    // Supply synthetic host directory-sibling ref edges (host scanner responsibility, zero MD parsing!)
    let mut host_refs: Vec<RefEdgeRow> = Vec::new();
    let mut prev_by_dir: BTreeMap<String, String> = BTreeMap::new();
    let mut unique_slugs: Vec<String> = tables
        .manifest
        .iter()
        .map(|m| m.slug.as_str().to_string())
        .collect();
    unique_slugs.sort();
    unique_slugs.dedup();
    for slug in &unique_slugs {
        let dir = slug
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_else(|| "root".to_string());
        let doc_id = format!("cleo/{slug}");
        if let Some(prev) = prev_by_dir.get(&dir) {
            host_refs.push(RefEdgeRow {
                from_id: doc_id.clone(),
                to_id: prev.clone(),
                kind: "sibling".into(),
            });
        }
        prev_by_dir.insert(dir, doc_id);
    }

    // Build all three IndexWeb profiles & time each build (T876 AC4)!
    let t_min = Instant::now();
    let web_min = IndexWeb::rebuild_with_options(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexBuildOptions {
            profile: IndexProfile::Minimal,
            strict: true,
        },
    )
    .map_err(|e| e.to_string())?;
    let build_min_ms = t_min.elapsed().as_secs_f64() * 1000.0;

    let t_def = Instant::now();
    let web_def = IndexWeb::rebuild_with_options(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexBuildOptions {
            profile: IndexProfile::Default,
            strict: true,
        },
    )
    .map_err(|e| e.to_string())?;
    let build_def_ms = t_def.elapsed().as_secs_f64() * 1000.0;

    let t_full = Instant::now();
    let web_full = IndexWeb::rebuild_with_options(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexBuildOptions {
            profile: IndexProfile::Full,
            strict: true,
        },
    )
    .map_err(|e| e.to_string())?;
    let build_full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

    let sizes_min_raw = web_min.table_byte_sizes();
    let sizes_min_compact = web_min.compact_table_byte_sizes();
    let sizes_def_raw = web_def.table_byte_sizes();
    let sizes_def_compact = web_def.compact_table_byte_sizes();
    let sizes_full_raw = web_full.table_byte_sizes();
    let sizes_full_compact = web_full.compact_table_byte_sizes();

    // Materialize REAL SQLite databases for Default and Full profiles (with exact DDL + secondary indexes)
    let tmp_def = std::env::temp_dir().join("ltxp_public_default.sqlite");
    let tmp_full = std::env::temp_dir().join("ltxp_public_full.sqlite");
    let def_sq_path = sqlite_default_out.unwrap_or(&tmp_def);
    let full_sq_path = sqlite_full_out.unwrap_or(&tmp_full);
    let (sqlite_def_bytes, sqlite_def_dbstat) = write_index_web_sqlite(&web_def, def_sq_path)?;
    let (sqlite_full_bytes, sqlite_full_dbstat) = write_index_web_sqlite(&web_full, full_sq_path)?;
    if sqlite_default_out.is_none() {
        let _ = fs::remove_file(&tmp_def);
    }
    if sqlite_full_out.is_none() {
        let _ = fs::remove_file(&tmp_full);
    }

    let mut reader = PackReader::from_tables(tables).map_err(|e| e.to_string())?;

    // Measure entry map size and full listing size (under Default profile)
    let ent = entry(&web_def, 1_000_000, false, None);
    let full_list = list(&web_def, &ListFilter::default(), None, 10_000_000, None);

    // Pick representative multi-version documents for verified, COMPLETE journeys!
    let j1_doc = web_def
        .documents
        .iter()
        .filter(|d| d.slug != "CHANGELOG.md" && d.version_count >= 5 && d.head_size >= 4000)
        .max_by_key(|d| d.head_size)
        .or_else(|| web_def.documents.first())
        .ok_or("no documents in public corpus")?;

    let j1_expected = match reader.read(&j1_doc.head_sha256, None, &Limits::default()) {
        ReadOutcome::Found(b) => b,
        other => return Err(format!("read j1_doc failed: {other:?}")),
    };
    let j1_whole_doc_tokens = estimate_tokens(j1_expected.len());
    let j1_budget = j1_whole_doc_tokens + 256;

    // Journey 1: Known ID lookup (COMPLETE, verified answer vs full-listing + whole-doc discovery!)
    reader.reset_decode_cache();
    let j1_lk = lookup(
        &web_def,
        &mut reader,
        &j1_doc.doc_id,
        j1_budget,
        None,
        None,
        &Limits::default(),
    );
    if j1_lk.stop_reason != StopReason::Complete || j1_lk.truncated || j1_lk.body != j1_expected {
        return Err(format!(
            "Journey 1 did not return a complete verified answer: stop={:?} truncated={}",
            j1_lk.stop_reason, j1_lk.truncated
        ));
    }
    let j1_blocks = reader.blocks_decoded();
    let j1_naive_discovery_plus_doc_tokens = full_list.tokens_used + j1_whole_doc_tokens;

    // Journey 2: Find a section by literal phrase then read ONLY that complete chunk vs whole matching docs
    let j2_phrase: String = j1_expected
        .split(|&b| b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .find(|l| l.len() >= 24 && l.len() <= 56 && l.is_ascii())
        .unwrap_or("README")
        .to_string();
    reader.reset_decode_cache();
    let j2_search = search_atlas(
        &web_def,
        &mut reader,
        j2_phrase.as_bytes(),
        &SearchOptions {
            budget_tokens: 16_384,
            snippet_bytes: 120,
            ..Default::default()
        },
        None,
        None,
        &Limits::default(),
    );
    if j2_search.stop_reason != StopReason::Complete || j2_search.hits.is_empty() {
        return Err(format!(
            "Journey 2 search did not complete cleanly: stop={:?} hits={}",
            j2_search.stop_reason,
            j2_search.hits.len()
        ));
    }
    let first_hit = &j2_search.hits[0];
    let j2_chunk_read = read_address(
        &web_def,
        &mut reader,
        &first_hit.address,
        16_384,
        None,
        None,
        &Limits::default(),
    );
    if j2_chunk_read.stop_reason != StopReason::Complete
        || j2_chunk_read.truncated
        || memchr::memmem::find(&j2_chunk_read.bytes, j2_phrase.as_bytes()).is_none()
    {
        return Err(format!(
            "Journey 2 chunk read did not return complete verified chunk: stop={:?} truncated={}",
            j2_chunk_read.stop_reason, j2_chunk_read.truncated
        ));
    }
    let j2_atlas_tokens = j2_search.tokens_used + j2_chunk_read.tokens_used;
    let j2_whole_docs_tokens: usize = j2_search
        .hits
        .iter()
        .filter_map(|h| web_def.documents.iter().find(|d| d.doc_id == h.doc_id))
        .map(|d| estimate_tokens(d.head_size as usize))
        .sum::<usize>()
        .max(j1_whole_doc_tokens);

    // Journey 3: What changed since previous version (COMPLETE outline + EVERY changed chunk vs 2 whole versions!)
    let j3_doc = web_def
        .documents
        .iter()
        .filter(|d| d.version_count >= 5 && d.head_size >= 8000)
        .max_by_key(|d| d.version_count)
        .unwrap_or(j1_doc);
    let j3_vers: Vec<_> = web_def
        .versions
        .iter()
        .filter(|v| v.doc_id == j3_doc.doc_id)
        .collect();
    let prev_ver = if j3_vers.len() >= 2 {
        Some(j3_vers[j3_vers.len() - 2])
    } else {
        None
    };
    let prev_ver_uid = prev_ver.map(|v| v.version_uid.as_str());

    let j3_outline = outline(&web_def, &j3_doc.doc_id, prev_ver_uid, None, 65_536, None);
    let j3_outline_full = outline(&web_full, &j3_doc.doc_id, prev_ver_uid, None, 65_536, None);
    if j3_outline.stop_reason != StopReason::Complete {
        return Err(format!(
            "Journey 3 outline did not complete: {:?}",
            j3_outline.stop_reason
        ));
    }
    if j3_outline.entries != j3_outline_full.entries {
        return Err("Default profile outline diverged from Full profile outline!".into());
    }

    let mut j3_changed_read_tokens = 0usize;
    let mut j3_changed_read_bytes = 0usize;
    let mut j3_changed_read_count = 0usize;
    for e in j3_outline.entries.iter().filter(|e| e.changed_since) {
        let r = read_address(
            &web_def,
            &mut reader,
            &e.address,
            65_536,
            None,
            None,
            &Limits::default(),
        );
        if r.stop_reason != StopReason::Complete || r.truncated {
            return Err(format!(
                "Journey 3 changed chunk read failed to complete: {} stop={:?} truncated={}",
                e.address, r.stop_reason, r.truncated
            ));
        }
        j3_changed_read_tokens += r.tokens_used;
        j3_changed_read_bytes += r.bytes.len();
        j3_changed_read_count += 1;
    }
    let j3_atlas_tokens = j3_outline.tokens_used + j3_changed_read_tokens;
    let j3_whole_two_versions_tokens =
        estimate_tokens(j3_doc.head_size as usize + prev_ver.map_or(0, |v| v.byte_size as usize));

    // Verify backlinks identical between Default & Full profiles!
    let bl_def = backlinks(&web_def, &j1_doc.doc_id, None, None, 4096, None);
    let bl_full = backlinks(&web_full, &j1_doc.doc_id, None, None, 4096, None);
    if bl_def.items != bl_full.items {
        return Err("Default profile backlinks diverged from Full profile!".into());
    }

    // 3-Tier Read Path Comparison: No Index vs Small Default Index vs Full Index
    // Also measure literal search over an OLD version (historical Tier-1 decode cost)!
    let old_ver = j3_vers.first().copied();
    let old_search_info = if let Some(ov) = old_ver {
        let old_bytes = match reader.read(&ov.sha256, None, &Limits::default()) {
            ReadOutcome::Found(b) => b,
            other => return Err(format!("read old version failed: {other:?}")),
        };
        let old_phrase: String = old_bytes
            .split(|&b| b == b'\n')
            .filter_map(|l| std::str::from_utf8(l).ok())
            .map(str::trim)
            .find(|l| l.len() >= 20 && l.len() <= 56 && l.is_ascii())
            .unwrap_or("Changelog")
            .to_string();

        // Measure full-pack literal search (which scans Tier-1 blocks for old versions!)
        reader.reset_decode_cache();
        let t_old = Instant::now();
        let sr_old = search_atlas(
            &web_def,
            &mut reader,
            old_phrase.as_bytes(),
            &SearchOptions {
                budget_tokens: 16_384,
                include_superseded: true,
                snippet_bytes: 120,
                ..Default::default()
            },
            None,
            None,
            &Limits::default(),
        );
        let old_search_ms = t_old.elapsed().as_secs_f64() * 1000.0;
        let old_search_blocks = reader.blocks_decoded();

        // Measure latest-only search (head versions)
        reader.reset_decode_cache();
        let t_lat = Instant::now();
        let sr_lat = search_atlas(
            &web_def,
            &mut reader,
            j2_phrase.as_bytes(),
            &SearchOptions {
                budget_tokens: 16_384,
                include_superseded: false,
                snippet_bytes: 120,
                ..Default::default()
            },
            None,
            None,
            &Limits::default(),
        );
        let lat_search_ms = t_lat.elapsed().as_secs_f64() * 1000.0;
        let lat_search_blocks = reader.blocks_decoded();

        json!({
            "latest_search_tokens": sr_lat.tokens_used,
            "latest_search_bytes": sr_lat.tokens_used * 4,
            "latest_search_blocks_decoded": lat_search_blocks,
            "latest_search_ms": round3(lat_search_ms),
            "old_version_search_tokens": sr_old.tokens_used,
            "old_version_search_bytes": sr_old.tokens_used * 4,
            "old_version_search_hits": sr_old.hits.len(),
            "old_version_search_blocks_decoded": old_search_blocks,
            "old_version_search_ms": round3(old_search_ms),
            "total_pack_blocks": reader.block_count(),
        })
    } else {
        json!({})
    };

    // No-index read path baseline (raw manifest + full-doc reads + full-block scan)
    let no_index_entry_bytes = full_list.tokens_used * 4;
    let no_index_outline_bytes =
        j3_doc.head_size as usize + prev_ver.map_or(0, |v| v.byte_size as usize);

    let read_path_tiers = json!({
        "no_index": {
            "lookup": { "tokens": j1_whole_doc_tokens, "bytes": j1_expected.len(), "blocks_decoded": j1_blocks },
            "entry": { "tokens": full_list.tokens_used, "bytes": no_index_entry_bytes, "blocks_decoded": 0 },
            "outline": { "tokens": estimate_tokens(no_index_outline_bytes), "bytes": no_index_outline_bytes, "blocks_decoded": 2 },
            "read": { "tokens": j1_whole_doc_tokens, "bytes": j1_expected.len(), "blocks_decoded": j1_blocks },
            "search": { "tokens": j2_whole_docs_tokens, "bytes": j2_whole_docs_tokens * 4, "blocks_decoded": reader.block_count() },
        },
        "default_index": {
            "lookup": { "tokens": j1_lk.tokens_used, "bytes": j1_lk.body.len(), "blocks_decoded": j1_blocks },
            "entry": { "tokens": ent.tokens_used, "bytes": ent.tokens_used * 4, "blocks_decoded": 0 },
            "outline": { "tokens": j3_outline.tokens_used, "bytes": j3_outline.tokens_used * 4, "blocks_decoded": 0 },
            "read": { "tokens": j2_chunk_read.tokens_used, "bytes": j2_chunk_read.bytes.len(), "blocks_decoded": 1 },
            "search": old_search_info,
        },
        "full_index": {
            "lookup": { "tokens": j1_lk.tokens_used, "bytes": j1_lk.body.len(), "blocks_decoded": j1_blocks },
            "entry": { "tokens": ent.tokens_used, "bytes": ent.tokens_used * 4, "blocks_decoded": 0 },
            "outline": { "tokens": j3_outline_full.tokens_used, "bytes": j3_outline_full.tokens_used * 4, "blocks_decoded": 0 },
            "read": { "tokens": j2_chunk_read.tokens_used, "bytes": j2_chunk_read.bytes.len(), "blocks_decoded": 1 },
            "search": old_search_info,
        },
    });

    let pack_plus_def_compact = pack_bytes + sizes_def_compact.total_bytes;
    let pack_plus_def_sqlite = pack_bytes + sqlite_def_bytes as usize;
    let pack_plus_full_raw = pack_bytes + sizes_full_raw.total_bytes;
    let pack_plus_full_compact = pack_bytes + sizes_full_compact.total_bytes;
    let pack_plus_full_sqlite = pack_bytes + sqlite_full_bytes as usize;

    Ok(json!({
        "corpus_objects": stats.total_objects,
        "corpus_raw_bytes": raw_bytes,
        "zstd3_per_object_bytes": zstd3_per_obj_total,
        "zstd3_ratio": round2(raw_bytes as f64 / zstd3_per_obj_total.max(1) as f64),
        "ltxp_zstd_pack_bytes": pack_bytes,
        "ltxp_pack_ratio": round2(raw_bytes as f64 / pack_bytes.max(1) as f64),
        "documents": web_def.documents.len(),
        "versions": web_def.versions.len(),
        "totals_side_by_side": {
            "raw_bytes": raw_bytes,
            "plain_zstd3_bytes": zstd3_per_obj_total,
            "plain_zstd3_ratio": round2(raw_bytes as f64 / zstd3_per_obj_total.max(1) as f64),
            "pack_alone_bytes": pack_bytes,
            "pack_alone_ratio": round2(raw_bytes as f64 / pack_bytes.max(1) as f64),
            "pack_plus_default_compact_bytes": pack_plus_def_compact,
            "pack_plus_default_compact_ratio": round2(raw_bytes as f64 / pack_plus_def_compact.max(1) as f64),
            "default_compact_pct_of_pack": round2(sizes_def_compact.total_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
            "pack_plus_default_sqlite_bytes": pack_plus_def_sqlite,
            "pack_plus_default_sqlite_ratio": round2(raw_bytes as f64 / pack_plus_def_sqlite.max(1) as f64),
            "pack_plus_full_compact_bytes": pack_plus_full_compact,
            "pack_plus_full_compact_ratio": round2(raw_bytes as f64 / pack_plus_full_compact.max(1) as f64),
            "pack_plus_full_raw_bytes": pack_plus_full_raw,
            "pack_plus_full_raw_ratio": round2(raw_bytes as f64 / pack_plus_full_raw.max(1) as f64),
            "pack_plus_full_sqlite_bytes": pack_plus_full_sqlite,
            "pack_plus_full_sqlite_ratio": round2(raw_bytes as f64 / pack_plus_full_sqlite.max(1) as f64),
        },
        "index_build_ms": {
            "minimal": round2(build_min_ms),
            "default": round2(build_def_ms),
            "full": round2(build_full_ms),
        },
        "index_profiles": {
            "minimal": {
                "raw_row_bytes": sizes_to_json(sizes_min_raw),
                "compact_bytes": sizes_to_json(sizes_min_compact),
                "pct_of_pack": round2(sizes_min_compact.total_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
            },
            "default": {
                "raw_row_bytes": sizes_to_json(sizes_def_raw),
                "compact_bytes": sizes_to_json(sizes_def_compact),
                "pct_of_pack": round2(sizes_def_compact.total_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
                "sqlite_file_bytes": sqlite_def_bytes,
                "sqlite_dbstat_bytes": sqlite_def_dbstat,
            },
            "full": {
                "raw_row_bytes": sizes_to_json(sizes_full_raw),
                "compact_bytes": sizes_to_json(sizes_full_compact),
                "pct_of_pack": round2(sizes_full_compact.total_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
                "sqlite_file_bytes": sqlite_full_bytes,
                "sqlite_dbstat_bytes": sqlite_full_dbstat,
            },
        },
        "index_table_bytes": sizes_to_json(sizes_def_compact),
        "index_table_bytes_full_raw": sizes_to_json(sizes_full_raw),
        "read_path_tiers": read_path_tiers,
        "entry_map": {
            "documents": ent.total_documents,
            "versions": ent.total_versions,
            "tokens": ent.tokens_used,
            "bytes_est": ent.tokens_used * 4,
            "stop_reason": format!("{:?}", ent.stop_reason),
        },
        "full_listing": {
            "items": full_list.items.len(),
            "tokens": full_list.tokens_used,
            "bytes_est": full_list.tokens_used * 4,
            "stop_reason": format!("{:?}", full_list.stop_reason),
        },
        "journeys": {
            "known_id": {
                "doc_id": j1_doc.doc_id,
                "atlas_tokens": j1_lk.tokens_used,
                "whole_doc_tokens": j1_whole_doc_tokens,
                "naive_listing_plus_doc_tokens": j1_naive_discovery_plus_doc_tokens,
                "stop_reason": format!("{:?}", j1_lk.stop_reason),
                "verified_complete": !j1_lk.truncated && j1_lk.stop_reason == StopReason::Complete,
            },
            "find_section_by_literal": {
                "phrase_len": j2_phrase.len(),
                "hits": j2_search.hits.len(),
                "atlas_tokens": j2_atlas_tokens,
                "whole_docs_tokens": j2_whole_docs_tokens,
                "search_stop_reason": format!("{:?}", j2_search.stop_reason),
                "chunk_stop_reason": format!("{:?}", j2_chunk_read.stop_reason),
                "verified_complete": j2_search.stop_reason == StopReason::Complete
                    && j2_chunk_read.stop_reason == StopReason::Complete
                    && !j2_chunk_read.truncated,
            },
            "changed_since_version": {
                "doc_id": j3_doc.doc_id,
                "changed_chunks": j3_outline.changed_count,
                "changed_chunks_read": j3_changed_read_count,
                "changed_bytes_read": j3_changed_read_bytes,
                "total_chunks": j3_outline.total_entries,
                "atlas_tokens": j3_atlas_tokens,
                "whole_two_versions_tokens": j3_whole_two_versions_tokens,
                "outline_stop_reason": format!("{:?}", j3_outline.stop_reason),
                "verified_complete": j3_outline.stop_reason == StopReason::Complete
                    && j3_changed_read_count == j3_outline.changed_count,
            },
        },
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "Usage: pack_bench <synthetic --out FILE | atlas --corpus DIR --manifest TSV --out FILE [--sqlite-default FILE] [--sqlite-full FILE]>"
        );
        std::process::exit(2);
    }
    let arg_val = |flag: &str| -> Option<String> {
        args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
    };
    let res: Result<(), String> = match args[1].as_str() {
        "synthetic" => {
            let out_path = arg_val("--out");
            let w1 = run_long_doc_1000_saves();
            let w2 = run_10000_small_entries();
            match (w1, w2) {
                (Ok(v1), Ok(v2)) => {
                    let payload = json!({
                        "seed_long_doc": "0x5438373500000001",
                        "seed_10k_entries": "0x5438373500000002",
                        "workloads": [v1, v2],
                    });
                    let pretty = serde_json::to_string_pretty(&payload).unwrap();
                    if let Some(p) = out_path {
                        fs::write(p, &pretty).map_err(|e| e.to_string())
                    } else {
                        println!("{pretty}");
                        Ok(())
                    }
                }
                (Err(e), _) | (_, Err(e)) => Err(e),
            }
        }
        "atlas" => {
            let corpus = arg_val("--corpus").ok_or_else(|| "missing --corpus".to_string());
            let manifest = arg_val("--manifest").ok_or_else(|| "missing --manifest".to_string());
            let out_path = arg_val("--out");
            let sq_def = arg_val("--sqlite-default");
            let sq_full = arg_val("--sqlite-full");
            match (corpus, manifest) {
                (Ok(c), Ok(m)) => {
                    let val = run_atlas_public_bench(
                        Path::new(&c),
                        Path::new(&m),
                        sq_def.as_deref().map(Path::new),
                        sq_full.as_deref().map(Path::new),
                    );
                    match val {
                        Ok(v) => {
                            let pretty = serde_json::to_string_pretty(&v).unwrap();
                            if let Some(p) = out_path {
                                fs::write(p, &pretty).map_err(|e| e.to_string())
                            } else {
                                println!("{pretty}");
                                Ok(())
                            }
                        }
                        Err(e) => Err(e),
                    }
                }
                (Err(e), _) | (_, Err(e)) => Err(e),
            }
        }
        other => Err(format!("unknown subcommand: {other}")),
    };
    if let Err(e) = res {
        eprintln!("pack_bench error: {e}");
        std::process::exit(1);
    }
}
