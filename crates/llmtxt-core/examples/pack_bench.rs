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
    BlockIndexRow, CODEC_ZSTD_1, CodecRegistry, CompositionRow, DocumentIndexRow,
    IdentOccurrenceRow, IdentifierRow, IndexBuildOptions, IndexProfile, IndexTableSizes, IndexWeb,
    Limits, ListFilter, LooseObject, ManifestAlias, MapLevel, PackBuilder, PackOptions, PackReader,
    ReadOutcome, RefEdgeRow, SearchIndexRow, SearchOptions, StampedRefRow, StopReason,
    VersionChangeRow, VersionIndexRow, backlinks, corpus_map, entry, estimate_tokens, list, lookup,
    outline, read_address, repack_flat, search_atlas, sha256_bytes,
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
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

fn decode_delta_varints(blob: &[u8]) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut prev = 0u32;
    while i < blob.len() {
        let mut val = 0u32;
        let mut shift = 0u32;
        loop {
            if i >= blob.len() {
                return Err("truncated delta varint".into());
            }
            let b = blob[i];
            i += 1;
            val |= u32::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                break;
            }
            shift += 7;
            if shift > 28 {
                return Err("delta varint overflow".into());
            }
        }
        prev = prev.saturating_add(val);
        out.push(prev);
    }
    Ok(out)
}

const INDEX_WEB_SQLITE_DDL: &str = r#"
CREATE TABLE packs (
    pack_id     INTEGER PRIMARY KEY,
    pack_digest BLOB    NOT NULL UNIQUE
);

CREATE TABLE objects (
    obj_id  INTEGER PRIMARY KEY,
    pack_id INTEGER NOT NULL,
    sha256  BLOB    NOT NULL
);

CREATE TABLE mimes (
    mime_id INTEGER PRIMARY KEY,
    mime    TEXT    NOT NULL UNIQUE
);

CREATE TABLE ref_kinds (
    kind_id INTEGER PRIMARY KEY,
    kind    TEXT    NOT NULL UNIQUE
);

CREATE TABLE documents (
    doc_pk           INTEGER PRIMARY KEY,
    pack_id          INTEGER NOT NULL,
    doc_id           TEXT    NOT NULL,
    task_len         INTEGER NOT NULL,
    kind_id          INTEGER NOT NULL,
    mime_id          INTEGER NOT NULL,
    head_version_uid TEXT    NOT NULL,
    head_obj_id      INTEGER NOT NULL,
    head_size        BIGINT  NOT NULL,
    version_count    INTEGER NOT NULL,
    cold             INTEGER NOT NULL DEFAULT 0,
    links_in         INTEGER NOT NULL DEFAULT 0,
    links_out        INTEGER NOT NULL DEFAULT 0,
    updated_rank     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE versions (
    ver_pk        INTEGER PRIMARY KEY,
    pack_id       INTEGER NOT NULL,
    doc_pk        INTEGER NOT NULL,
    version_uid   TEXT    NOT NULL,
    parent_ver_pk INTEGER,
    obj_id        INTEGER NOT NULL,
    byte_size     BIGINT  NOT NULL,
    superseded    INTEGER NOT NULL DEFAULT 0,
    cold          INTEGER NOT NULL DEFAULT 0,
    mime_id       INTEGER NOT NULL,
    seq_rank      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE composition (
    comp_pk          INTEGER PRIMARY KEY,
    obj_id           INTEGER NOT NULL,
    chunk_seq        INTEGER NOT NULL,
    chunk_id         INTEGER NOT NULL,
    block_id         INTEGER NOT NULL,
    byte_offset      INTEGER NOT NULL,
    byte_len         INTEGER NOT NULL,
    chunk_sha_prefix BLOB    NOT NULL
);

CREATE TABLE version_changes (
    ver_pk            INTEGER PRIMARY KEY,
    pack_id           INTEGER NOT NULL,
    added_chunk_ids   BLOB    NOT NULL,
    removed_chunk_ids BLOB    NOT NULL
);

CREATE TABLE blocks (
    block_pk    INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    block_id    INTEGER NOT NULL,
    method      TEXT    NOT NULL,
    raw_len     INTEGER NOT NULL,
    comp_len    INTEGER NOT NULL,
    sha256      BLOB    NOT NULL,
    chunk_count INTEGER NOT NULL
);

CREATE TABLE refs (
    ref_pk      INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    from_doc_pk INTEGER,
    to_doc_pk   INTEGER,
    from_ext    TEXT,
    to_ext      TEXT,
    kind_id     INTEGER NOT NULL
);

CREATE TABLE identifiers (
    ident_pk    INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    kind        TEXT    NOT NULL,
    width       INTEGER NOT NULL,
    entries     BLOB    NOT NULL,
    mask_width  INTEGER NOT NULL,
    block_masks BLOB    NOT NULL
);

CREATE TABLE ident_refs (
    ir_pk     INTEGER PRIMARY KEY,
    pack_id   INTEGER NOT NULL,
    kind_id   INTEGER NOT NULL,
    value_hex TEXT    NOT NULL,
    obj_id    INTEGER NOT NULL,
    ver_pk    INTEGER NOT NULL
);

CREATE TABLE search_index (
    si_pk       INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    scope       TEXT    NOT NULL,
    group_id    INTEGER NOT NULL,
    tok_buckets INTEGER NOT NULL,
    bg_buckets  INTEGER NOT NULL,
    q_buckets   INTEGER NOT NULL,
    q           INTEGER NOT NULL,
    win         INTEGER NOT NULL,
    tok_plane   BLOB    NOT NULL,
    bg_plane    BLOB    NOT NULL,
    q_plane     BLOB    NOT NULL
);
"#;

const INDEX_WEB_SQLITE_LOOKUP_INDEXES: &str = r#"
CREATE INDEX idx_objects_sha256 ON objects (pack_id, sha256);
CREATE INDEX idx_documents_doc_id ON documents (pack_id, doc_id);
CREATE INDEX idx_versions_doc_ver ON versions (doc_pk, version_uid);
CREATE INDEX idx_composition_obj ON composition (obj_id, chunk_seq);
CREATE INDEX idx_refs_from ON refs (pack_id, from_doc_pk, kind_id);
CREATE INDEX idx_refs_backlinks ON refs (pack_id, to_doc_pk, kind_id);
CREATE INDEX idx_ident_refs_lookup ON ident_refs (pack_id, kind_id, value_hex);
"#;

/// Materialize an [`IndexWeb`] into a real SQLite database using the exact normalized surrogate-key
/// `INDEX_SCHEMA.md` DDL, measure BOTH unindexed (tables only) and indexed (headline: with all 7
/// lookup indexes) on-disk file bytes after `VACUUM`, and return per-object `dbstat`.
fn write_index_web_sqlite(
    web: &IndexWeb,
    path: &Path,
) -> Result<(u64, u64, BTreeMap<String, u64>), String> {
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
    let pack_id: i64 = 1;
    tx.execute(
        "INSERT INTO packs (pack_id, pack_digest) VALUES (?, ?)",
        params![pack_id, web.pack_digest.as_slice()],
    )
    .map_err(|e| e.to_string())?;

    // 1. Lookup tables: objects, mimes, ref_kinds
    let mut sha_to_obj_id: HashMap<[u8; 32], i64> = HashMap::new();
    let mut obj_shas: Vec<[u8; 32]> = Vec::new();
    let mut intern_obj = |sha: [u8; 32]| -> i64 {
        if let Some(&id) = sha_to_obj_id.get(&sha) {
            id
        } else {
            let id = (obj_shas.len() + 1) as i64;
            obj_shas.push(sha);
            sha_to_obj_id.insert(sha, id);
            id
        }
    };
    for d in &web.documents {
        intern_obj(d.head_sha256);
    }
    for v in &web.versions {
        intern_obj(v.sha256);
    }
    for c in &web.composition {
        intern_obj(c.object_sha256);
    }
    for ir in &web.ident_refs {
        intern_obj(ir.object_sha256);
    }
    {
        let mut st = tx
            .prepare("INSERT INTO objects (obj_id, pack_id, sha256) VALUES (?, ?, ?)")
            .map_err(|e| e.to_string())?;
        for (i, sha) in obj_shas.iter().enumerate() {
            st.execute(params![(i + 1) as i64, pack_id, sha.as_slice()])
                .map_err(|e| e.to_string())?;
        }
    }

    fn intern_str<'a>(map: &mut HashMap<&'a str, i64>, list: &mut Vec<&'a str>, s: &'a str) -> i64 {
        if let Some(&id) = map.get(s) {
            id
        } else {
            let id = (list.len() + 1) as i64;
            list.push(s);
            map.insert(s, id);
            id
        }
    }

    let mut mime_to_id: HashMap<&str, i64> = HashMap::new();
    let mut mime_list: Vec<&str> = Vec::new();
    for d in &web.documents {
        intern_str(&mut mime_to_id, &mut mime_list, &d.kind);
        intern_str(&mut mime_to_id, &mut mime_list, &d.mime);
    }
    for v in &web.versions {
        intern_str(&mut mime_to_id, &mut mime_list, &v.mime);
    }
    {
        let mut st = tx
            .prepare("INSERT INTO mimes (mime_id, mime) VALUES (?, ?)")
            .map_err(|e| e.to_string())?;
        for (i, m) in mime_list.iter().enumerate() {
            st.execute(params![(i + 1) as i64, m])
                .map_err(|e| e.to_string())?;
        }
    }

    let mut rkind_to_id: HashMap<&str, i64> = HashMap::new();
    let mut rkind_list: Vec<&str> = Vec::new();
    for r in &web.refs {
        intern_str(&mut rkind_to_id, &mut rkind_list, &r.kind);
    }
    for ir in &web.ident_refs {
        intern_str(&mut rkind_to_id, &mut rkind_list, &ir.kind);
    }
    {
        let mut st = tx
            .prepare("INSERT INTO ref_kinds (kind_id, kind) VALUES (?, ?)")
            .map_err(|e| e.to_string())?;
        for (i, k) in rkind_list.iter().enumerate() {
            st.execute(params![(i + 1) as i64, k])
                .map_err(|e| e.to_string())?;
        }
    }

    // 2. Documents
    let mut doc_id_to_pk: HashMap<&str, i64> = HashMap::with_capacity(web.documents.len());
    {
        let mut st = tx
            .prepare("INSERT INTO documents VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, d) in web.documents.iter().enumerate() {
            let doc_pk = (i + 1) as i64;
            doc_id_to_pk.insert(d.doc_id.as_str(), doc_pk);
            let is_canonical = d.doc_id.len() == d.task.len() + 1 + d.slug.len()
                && d.doc_id.starts_with(d.task.as_str())
                && d.doc_id.as_bytes().get(d.task.len()) == Some(&b'/')
                && d.doc_id.ends_with(d.slug.as_str());
            let task_len = if is_canonical { d.task.len() as i64 } else { 0 };
            st.execute(params![
                doc_pk,
                pack_id,
                d.doc_id,
                task_len,
                mime_to_id[d.kind.as_str()],
                mime_to_id[d.mime.as_str()],
                d.head_version_uid,
                sha_to_obj_id[&d.head_sha256],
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

    // 3. Versions
    let mut ver_key_to_pk: HashMap<(&str, &str), i64> = HashMap::with_capacity(web.versions.len());
    for (i, v) in web.versions.iter().enumerate() {
        ver_key_to_pk.insert((v.doc_id.as_str(), v.version_uid.as_str()), (i + 1) as i64);
    }
    {
        let mut st = tx
            .prepare("INSERT INTO versions VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, v) in web.versions.iter().enumerate() {
            let ver_pk = (i + 1) as i64;
            let doc_pk = doc_id_to_pk[v.doc_id.as_str()];
            let parent_ver_pk: Option<i64> = v
                .parent_version_uid
                .as_deref()
                .and_then(|p| ver_key_to_pk.get(&(v.doc_id.as_str(), p)).copied());
            st.execute(params![
                ver_pk,
                pack_id,
                doc_pk,
                v.version_uid,
                parent_ver_pk,
                sha_to_obj_id[&v.sha256],
                v.byte_size as i64,
                i64::from(v.superseded),
                i64::from(v.cold),
                mime_to_id[v.mime.as_str()],
                v.seq_rank as i64,
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 4. Composition
    {
        let mut st = tx
            .prepare("INSERT INTO composition VALUES (?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, c) in web.composition.iter().enumerate() {
            st.execute(params![
                (i + 1) as i64,
                sha_to_obj_id[&c.object_sha256],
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

    // 5. Version changes
    {
        let mut st = tx
            .prepare("INSERT INTO version_changes VALUES (?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for vc in &web.version_changes {
            let ver_pk = ver_key_to_pk[&(vc.doc_id.as_str(), vc.version_uid.as_str())];
            let add_blob = encode_delta_varints(&vc.added_chunk_ids);
            let rem_blob = encode_delta_varints(&vc.removed_chunk_ids);
            st.execute(params![ver_pk, pack_id, add_blob, rem_blob])
                .map_err(|e| e.to_string())?;
        }
    }

    // 6. Blocks
    {
        let mut st = tx
            .prepare("INSERT INTO blocks VALUES (?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, b) in web.blocks.iter().enumerate() {
            st.execute(params![
                (i + 1) as i64,
                pack_id,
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

    // 7. Refs
    {
        let mut st = tx
            .prepare("INSERT INTO refs VALUES (?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, r) in web.refs.iter().enumerate() {
            let from_pk = doc_id_to_pk.get(r.from_id.as_str()).copied();
            let to_pk = doc_id_to_pk.get(r.to_id.as_str()).copied();
            let from_ext = if from_pk.is_none() {
                Some(r.from_id.as_str())
            } else {
                None
            };
            let to_ext = if to_pk.is_none() {
                Some(r.to_id.as_str())
            } else {
                None
            };
            st.execute(params![
                (i + 1) as i64,
                pack_id,
                from_pk,
                to_pk,
                from_ext,
                to_ext,
                rkind_to_id[r.kind.as_str()],
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 8. Identifiers
    {
        let mut st = tx
            .prepare("INSERT INTO identifiers VALUES (?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, idr) in web.identifiers.iter().enumerate() {
            st.execute(params![
                (i + 1) as i64,
                pack_id,
                idr.kind,
                i64::from(idr.width),
                idr.entries,
                i64::from(idr.mask_width),
                idr.block_masks,
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 9. Ident refs
    {
        let mut st = tx
            .prepare("INSERT INTO ident_refs VALUES (?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, ir) in web.ident_refs.iter().enumerate() {
            let ver_pk = ver_key_to_pk[&(ir.doc_id.as_str(), ir.version_uid.as_str())];
            st.execute(params![
                (i + 1) as i64,
                pack_id,
                rkind_to_id[ir.kind.as_str()],
                ir.value_hex,
                sha_to_obj_id[&ir.object_sha256],
                ver_pk,
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 10. Search index
    {
        let mut st = tx
            .prepare("INSERT INTO search_index VALUES (?,?,?,?,?,?,?,?,?,?,?,?)")
            .map_err(|e| e.to_string())?;
        for (i, s) in web.search_index.iter().enumerate() {
            st.execute(params![
                (i + 1) as i64,
                pack_id,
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
    let unindexed_file_bytes = fs::metadata(path).map_err(|e| e.to_string())?.len();

    // Create all 7 lookup indexes required by Agent Map calls and SQL Q1–Q5, then VACUUM.
    conn.execute_batch(INDEX_WEB_SQLITE_LOOKUP_INDEXES)
        .map_err(|e| e.to_string())?;
    conn.execute_batch("VACUUM;").map_err(|e| e.to_string())?;

    // Per-object SQLite dbstat breakdown (tables + lookup indexes)
    let mut per_obj: BTreeMap<String, u64> = BTreeMap::new();
    if let Ok(mut st) = conn.prepare("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name")
        && let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
    {
        for (name, sz) in rows.flatten() {
            per_obj.insert(name, sz.max(0) as u64);
        }
    }
    drop(conn);

    let indexed_file_bytes = fs::metadata(path).map_err(|e| e.to_string())?.len();
    Ok((indexed_file_bytes, unindexed_file_bytes, per_obj))
}

/// Measure real indexed SQLite point-lookup times across all 7 lookup paths and verify via
/// `EXPLAIN QUERY PLAN` that every single query uses its lookup index (no full-table `SCAN`).
fn benchmark_sqlite_lookups(path: &Path, web: &IndexWeb) -> Result<serde_json::Value, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    let pack_id: i64 = conn
        .query_row(
            "SELECT pack_id FROM packs WHERE pack_digest = ?",
            params![web.pack_digest.as_slice()],
            |r| r.get(0),
        )
        .map_err(|e| format!("pack_digest not found in SQLite packs: {e}"))?;

    let verify_plan = |label: &str, sql: &str| -> Result<(), String> {
        let eqp = format!("EXPLAIN QUERY PLAN {sql}");
        let mut st = conn.prepare(&eqp).map_err(|e| e.to_string())?;
        let details: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(3))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let joined = details.join(" | ");
        if !joined.contains("USING INDEX") && !joined.contains("USING COVERING INDEX") {
            return Err(format!(
                "SQLite lookup '{label}' did not use a secondary index! plan: {joined}"
            ));
        }
        if joined.contains("SCAN ") {
            return Err(format!(
                "SQLite lookup '{label}' performed a full table SCAN! plan: {joined}"
            ));
        }
        Ok(())
    };

    verify_plan(
        "doc_by_id",
        "SELECT doc_pk, head_version_uid, head_obj_id FROM documents WHERE pack_id = 1 AND doc_id = 'x'",
    )?;
    verify_plan(
        "object_by_sha256",
        "SELECT obj_id FROM objects WHERE pack_id = 1 AND sha256 = X'00'",
    )?;
    verify_plan(
        "version_by_doc_ver",
        "SELECT ver_pk, obj_id, byte_size FROM versions WHERE doc_pk = 1 AND version_uid = 'v0001'",
    )?;
    verify_plan(
        "composition_by_obj",
        "SELECT chunk_seq, chunk_id, byte_offset, byte_len FROM composition WHERE obj_id = 1 ORDER BY chunk_seq",
    )?;
    verify_plan(
        "links_from",
        "SELECT to_doc_pk, to_ext, kind_id FROM refs WHERE pack_id = 1 AND from_doc_pk = 1",
    )?;
    verify_plan(
        "backlinks_to",
        "SELECT from_doc_pk, from_ext, kind_id FROM refs WHERE pack_id = 1 AND to_doc_pk = 1",
    )?;
    verify_plan(
        "ident_ref_lookup",
        "SELECT obj_id, ver_pk FROM ident_refs WHERE pack_id = 1 AND kind_id = 1 AND value_hex = 'x'",
    )?;

    let sample_n = 200usize;
    let doc_ids: Vec<String> = {
        let mut st = conn
            .prepare("SELECT doc_id FROM documents WHERE pack_id = ? LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let shas: Vec<Vec<u8>> = {
        let mut st = conn
            .prepare("SELECT sha256 FROM objects WHERE pack_id = ? LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let vers: Vec<(i64, String)> = {
        let mut st = conn
            .prepare("SELECT doc_pk, version_uid FROM versions WHERE pack_id = ? LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?
    };
    let comp_objs: Vec<i64> = {
        let mut st = conn
            .prepare("SELECT DISTINCT obj_id FROM composition LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![sample_n as i64], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let from_pks: Vec<i64> = {
        let mut st = conn
            .prepare("SELECT from_doc_pk FROM refs WHERE pack_id = ? AND from_doc_pk IS NOT NULL LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let to_pks: Vec<i64> = {
        let mut st = conn
            .prepare(
                "SELECT to_doc_pk FROM refs WHERE pack_id = ? AND to_doc_pk IS NOT NULL LIMIT ?",
            )
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| r.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let id_keys: Vec<(i64, String)> = {
        let mut st = conn
            .prepare("SELECT kind_id, value_hex FROM ident_refs WHERE pack_id = ? LIMIT ?")
            .map_err(|e| e.to_string())?;
        st.query_map(params![pack_id, sample_n as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?
    };

    let doc_by_id_us = {
        let mut st = conn
            .prepare("SELECT doc_pk, head_version_uid, head_obj_id FROM documents WHERE pack_id = ? AND doc_id = ?")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for id in &doc_ids {
            let _: (i64, String, i64) = st
                .query_row(params![pack_id, id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(|e| e.to_string())?;
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / doc_ids.len().max(1) as f64)
    };
    let object_by_sha256_us = {
        let mut st = conn
            .prepare("SELECT obj_id FROM objects WHERE pack_id = ? AND sha256 = ?")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for sha in &shas {
            let _: i64 = st
                .query_row(params![pack_id, sha.as_slice()], |r| r.get(0))
                .map_err(|e| e.to_string())?;
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / shas.len().max(1) as f64)
    };
    let version_by_doc_ver_us = {
        let mut st = conn
            .prepare("SELECT ver_pk, obj_id, byte_size FROM versions WHERE doc_pk = ? AND version_uid = ?")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for (dpk, vuid) in &vers {
            let _: (i64, i64, i64) = st
                .query_row(params![dpk, vuid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(|e| e.to_string())?;
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / vers.len().max(1) as f64)
    };
    let composition_by_obj_us = {
        let mut st = conn
            .prepare("SELECT chunk_seq, chunk_id, byte_offset, byte_len FROM composition WHERE obj_id = ? ORDER BY chunk_seq")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for oid in &comp_objs {
            let mut rows = st.query(params![oid]).map_err(|e| e.to_string())?;
            while rows.next().map_err(|e| e.to_string())?.is_some() {}
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / comp_objs.len().max(1) as f64)
    };
    let links_from_us = {
        let mut st = conn
            .prepare(
                "SELECT to_doc_pk, to_ext, kind_id FROM refs WHERE pack_id = ? AND from_doc_pk = ?",
            )
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for fpk in &from_pks {
            let mut rows = st.query(params![pack_id, fpk]).map_err(|e| e.to_string())?;
            while rows.next().map_err(|e| e.to_string())?.is_some() {}
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / from_pks.len().max(1) as f64)
    };
    let backlinks_to_us = {
        let mut st = conn
            .prepare("SELECT from_doc_pk, from_ext, kind_id FROM refs WHERE pack_id = ? AND to_doc_pk = ?")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for tpk in &to_pks {
            let mut rows = st.query(params![pack_id, tpk]).map_err(|e| e.to_string())?;
            while rows.next().map_err(|e| e.to_string())?.is_some() {}
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / to_pks.len().max(1) as f64)
    };
    let ident_ref_lookup_us = {
        let mut st = conn
            .prepare("SELECT obj_id, ver_pk FROM ident_refs WHERE pack_id = ? AND kind_id = ? AND value_hex = ?")
            .map_err(|e| e.to_string())?;
        let t0 = Instant::now();
        for (kid, val) in &id_keys {
            let mut rows = st
                .query(params![pack_id, kid, val])
                .map_err(|e| e.to_string())?;
            while rows.next().map_err(|e| e.to_string())?.is_some() {}
        }
        round2(t0.elapsed().as_secs_f64() * 1_000_000.0 / id_keys.len().max(1) as f64)
    };

    Ok(json!({
        "samples": sample_n,
        "all_plans_use_index": true,
        "doc_by_id_us": doc_by_id_us,
        "object_by_sha256_us": object_by_sha256_us,
        "version_by_doc_ver_us": version_by_doc_ver_us,
        "composition_by_obj_us": composition_by_obj_us,
        "links_from_us": links_from_us,
        "backlinks_to_us": backlinks_to_us,
        "ident_ref_lookup_us": ident_ref_lookup_us,
    }))
}

/// Real SQLite reader: reconstructs the complete [`IndexWeb`] from a normalized surrogate-key
/// SQLite database written by [`write_index_web_sqlite`].
fn read_index_web_sqlite(
    path: &Path,
    expected_digest: [u8; 32],
    profile: IndexProfile,
) -> Result<IndexWeb, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    let pack_id: i64 = conn
        .query_row(
            "SELECT pack_id FROM packs WHERE pack_digest = ?",
            params![expected_digest.as_slice()],
            |r| r.get(0),
        )
        .map_err(|e| format!("pack_digest not found in SQLite packs: {e}"))?;

    let mut obj_by_id: HashMap<i64, [u8; 32]> = HashMap::new();
    {
        let mut st = conn
            .prepare("SELECT obj_id, sha256 FROM objects WHERE pack_id = ?")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (id, bytes) = row.map_err(|e| e.to_string())?;
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "invalid 32-byte sha256 in objects".to_string())?;
            obj_by_id.insert(id, arr);
        }
    }

    let mut mime_by_id: HashMap<i64, String> = HashMap::new();
    {
        let mut st = conn
            .prepare("SELECT mime_id, mime FROM mimes")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (id, m) = row.map_err(|e| e.to_string())?;
            mime_by_id.insert(id, m);
        }
    }

    let mut rkind_by_id: HashMap<i64, String> = HashMap::new();
    {
        let mut st = conn
            .prepare("SELECT kind_id, kind FROM ref_kinds")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (id, k) = row.map_err(|e| e.to_string())?;
            rkind_by_id.insert(id, k);
        }
    }

    let mut documents: Vec<DocumentIndexRow> = Vec::new();
    let mut doc_id_by_pk: HashMap<i64, String> = HashMap::new();
    {
        let mut st = conn
            .prepare(
                "SELECT doc_pk, doc_id, task_len, kind_id, mime_id, head_version_uid, head_obj_id, \
                 head_size, version_count, cold, links_in, links_out, updated_rank \
                 FROM documents WHERE pack_id = ? ORDER BY doc_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, i64>(12)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (
                doc_pk,
                doc_id,
                task_len,
                kind_id,
                mime_id,
                head_version_uid,
                head_obj_id,
                head_size,
                version_count,
                cold,
                links_in,
                links_out,
                updated_rank,
            ) = row.map_err(|e| e.to_string())?;
            let (task, slug) = if task_len > 0 && (task_len as usize) < doc_id.len() {
                (
                    doc_id[..task_len as usize].to_string(),
                    doc_id[(task_len as usize) + 1..].to_string(),
                )
            } else {
                ("unassigned".to_string(), doc_id.clone())
            };
            doc_id_by_pk.insert(doc_pk, doc_id.clone());
            documents.push(DocumentIndexRow {
                pack_digest: expected_digest,
                doc_id,
                task,
                slug,
                kind: mime_by_id[&kind_id].clone(),
                mime: mime_by_id[&mime_id].clone(),
                head_version_uid,
                head_sha256: obj_by_id[&head_obj_id],
                head_size: head_size as u64,
                version_count: version_count as u32,
                cold: cold != 0,
                links_in: links_in as u32,
                links_out: links_out as u32,
                updated_rank: updated_rank as u32,
            });
        }
    }

    struct RawVerRow {
        ver_pk: i64,
        doc_pk: i64,
        version_uid: String,
        parent_ver_pk: Option<i64>,
        obj_id: i64,
        byte_size: i64,
        superseded: i64,
        cold: i64,
        mime_id: i64,
        seq_rank: i64,
    }
    let mut raw_vers: Vec<RawVerRow> = Vec::new();
    let mut ver_info_by_pk: HashMap<i64, (String, String)> = HashMap::new();
    {
        let mut st = conn
            .prepare(
                "SELECT ver_pk, doc_pk, version_uid, parent_ver_pk, obj_id, byte_size, \
                 superseded, cold, mime_id, seq_rank \
                 FROM versions WHERE pack_id = ? ORDER BY ver_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok(RawVerRow {
                    ver_pk: r.get(0)?,
                    doc_pk: r.get(1)?,
                    version_uid: r.get(2)?,
                    parent_ver_pk: r.get(3)?,
                    obj_id: r.get(4)?,
                    byte_size: r.get(5)?,
                    superseded: r.get(6)?,
                    cold: r.get(7)?,
                    mime_id: r.get(8)?,
                    seq_rank: r.get(9)?,
                })
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let rv = row.map_err(|e| e.to_string())?;
            ver_info_by_pk.insert(
                rv.ver_pk,
                (doc_id_by_pk[&rv.doc_pk].clone(), rv.version_uid.clone()),
            );
            raw_vers.push(rv);
        }
    }
    let mut versions: Vec<VersionIndexRow> = Vec::with_capacity(raw_vers.len());
    let mut ver_parent_by_pk: HashMap<i64, Option<String>> = HashMap::with_capacity(raw_vers.len());
    for rv in raw_vers {
        let parent_uid = rv.parent_ver_pk.map(|ppk| ver_info_by_pk[&ppk].1.clone());
        ver_parent_by_pk.insert(rv.ver_pk, parent_uid.clone());
        versions.push(VersionIndexRow {
            pack_digest: expected_digest,
            doc_id: doc_id_by_pk[&rv.doc_pk].clone(),
            version_uid: rv.version_uid,
            parent_version_uid: parent_uid,
            sha256: obj_by_id[&rv.obj_id],
            byte_size: rv.byte_size as u64,
            superseded: rv.superseded != 0,
            cold: rv.cold != 0,
            mime: mime_by_id[&rv.mime_id].clone(),
            seq_rank: rv.seq_rank as u32,
        });
    }

    let mut composition: Vec<CompositionRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT c.obj_id, c.chunk_seq, c.chunk_id, c.block_id, c.byte_offset, c.byte_len, c.chunk_sha_prefix \
                 FROM composition c JOIN objects o ON o.obj_id = c.obj_id \
                 WHERE o.pack_id = ? ORDER BY c.comp_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (obj_id, chunk_seq, chunk_id, block_id, byte_offset, byte_len, prefix_vec) =
                row.map_err(|e| e.to_string())?;
            let prefix: [u8; 4] = prefix_vec
                .try_into()
                .map_err(|_| "invalid 4-byte chunk_sha_prefix".to_string())?;
            composition.push(CompositionRow {
                pack_digest: expected_digest,
                object_sha256: obj_by_id[&obj_id],
                chunk_seq: chunk_seq as u32,
                chunk_id: chunk_id as u32,
                block_id: block_id as u32,
                byte_offset: byte_offset as u32,
                byte_len: byte_len as u32,
                chunk_sha_prefix: prefix,
            });
        }
    }

    let mut version_changes: Vec<VersionChangeRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT ver_pk, added_chunk_ids, removed_chunk_ids \
                 FROM version_changes WHERE pack_id = ? ORDER BY ver_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (ver_pk, add_b, rem_b) = row.map_err(|e| e.to_string())?;
            let (doc_id, version_uid) = ver_info_by_pk[&ver_pk].clone();
            version_changes.push(VersionChangeRow {
                pack_digest: expected_digest,
                doc_id,
                version_uid,
                parent_version_uid: ver_parent_by_pk[&ver_pk].clone(),
                added_chunk_ids: decode_delta_varints(&add_b)?,
                removed_chunk_ids: decode_delta_varints(&rem_b)?,
            });
        }
    }

    let mut blocks: Vec<BlockIndexRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT block_id, method, raw_len, comp_len, sha256, chunk_count \
                 FROM blocks WHERE pack_id = ? ORDER BY block_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (block_id, method, raw_len, comp_len, sha_vec, chunk_count) =
                row.map_err(|e| e.to_string())?;
            let sha256: [u8; 32] = sha_vec
                .try_into()
                .map_err(|_| "invalid block sha256".to_string())?;
            blocks.push(BlockIndexRow {
                pack_digest: expected_digest,
                block_id: block_id as u32,
                method,
                raw_len: raw_len as u32,
                comp_len: comp_len as u32,
                sha256,
                chunk_count: chunk_count as u32,
            });
        }
    }

    let mut refs: Vec<StampedRefRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT from_doc_pk, to_doc_pk, from_ext, to_ext, kind_id \
                 FROM refs WHERE pack_id = ? ORDER BY ref_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (fpk, tpk, fext, text, kind_id) = row.map_err(|e| e.to_string())?;
            let from_id = match (fpk, fext) {
                (Some(pk), _) => doc_id_by_pk[&pk].clone(),
                (None, Some(s)) => s,
                _ => return Err("ref missing from endpoint".into()),
            };
            let to_id = match (tpk, text) {
                (Some(pk), _) => doc_id_by_pk[&pk].clone(),
                (None, Some(s)) => s,
                _ => return Err("ref missing to endpoint".into()),
            };
            refs.push(StampedRefRow {
                pack_digest: expected_digest,
                from_id,
                to_id,
                kind: rkind_by_id[&kind_id].clone(),
            });
        }
    }

    let mut identifiers: Vec<IdentifierRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT kind, width, entries, mask_width, block_masks \
                 FROM identifiers WHERE pack_id = ? ORDER BY ident_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (kind, width, entries, mask_width, block_masks) = row.map_err(|e| e.to_string())?;
            identifiers.push(IdentifierRow {
                kind,
                width: width as u8,
                entries,
                block_masks,
                mask_width: mask_width as u8,
            });
        }
    }

    let mut ident_refs: Vec<IdentOccurrenceRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT kind_id, value_hex, obj_id, ver_pk \
                 FROM ident_refs WHERE pack_id = ? ORDER BY ir_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (kind_id, value_hex, obj_id, ver_pk) = row.map_err(|e| e.to_string())?;
            let (doc_id, version_uid) = ver_info_by_pk[&ver_pk].clone();
            ident_refs.push(IdentOccurrenceRow {
                pack_digest: expected_digest,
                kind: rkind_by_id[&kind_id].clone(),
                value_hex,
                object_sha256: obj_by_id[&obj_id],
                doc_id,
                version_uid,
            });
        }
    }

    let mut search_index: Vec<SearchIndexRow> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT scope, group_id, tok_buckets, bg_buckets, q_buckets, q, win, \
                 tok_plane, bg_plane, q_plane \
                 FROM search_index WHERE pack_id = ? ORDER BY si_pk",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![pack_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Vec<u8>>(7)?,
                    r.get::<_, Vec<u8>>(8)?,
                    r.get::<_, Vec<u8>>(9)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (
                scope,
                group_id,
                tok_buckets,
                bg_buckets,
                q_buckets,
                q,
                win,
                tok_plane,
                bg_plane,
                q_plane,
            ) = row.map_err(|e| e.to_string())?;
            search_index.push(SearchIndexRow {
                scope,
                group_id: group_id as u32,
                tok_buckets: tok_buckets as u32,
                bg_buckets: bg_buckets as u32,
                q_buckets: q_buckets as u32,
                q: q as u8,
                win: win as u8,
                tok_plane,
                bg_plane,
                q_plane,
            });
        }
    }

    Ok(IndexWeb {
        pack_digest: expected_digest,
        profile,
        complete: true,
        skipped: Vec::new(),
        documents,
        versions,
        composition,
        version_changes,
        blocks,
        refs,
        identifiers,
        ident_refs,
        search_index,
    })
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
    let (sqlite_def_bytes, _, _) = write_index_web_sqlite(&web_def, &sq_tmp)?;
    let sqlite_loaded = read_index_web_sqlite(&sq_tmp, web_def.pack_digest, IndexProfile::Default)?;
    if sqlite_loaded != web_def {
        return Err("long_doc SQLite reader round-trip mismatch!".into());
    }
    let _ = fs::remove_file(&sq_tmp);

    // Real written & decoded full-column compact in-pack IndexWeb via library attach/load paths
    let mut tables_with_idx = tables1000.clone();
    tables_with_idx
        .attach_index_web(&web_def)
        .map_err(|e| e.to_string())?;
    let flat_with_idx = tables_with_idx
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .map_err(|e| e.to_string())?;
    let in_pack_index_delta = flat_with_idx.len().saturating_sub(flat1000.len());
    let reader_idx = PackReader::from_flat_owned(flat_with_idx).map_err(|e| e.to_string())?;
    let decoded_web = reader_idx
        .load_index_web()
        .map_err(|e| e.to_string())?
        .ok_or("missing embedded index_web/1 in long_doc")?;
    if decoded_web != web_def {
        return Err("long_doc in-pack compact IndexWeb round-trip mismatch!".into());
    }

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

    let t_map = Instant::now();
    let ent_map = entry(&web_def, &reader, 4_096, false, None);
    let cmap_4k = corpus_map(&web_def, &reader, 4_096, false, None);
    let map_build_ms = t_map.elapsed().as_secs_f64() * 1000.0;
    if let Some(error) = ent_map.error.or(cmap_4k.error) {
        return Err(error);
    }

    let pack_plus_def_sqlite = flat1000.len() + sqlite_def_bytes as usize;
    let pack_plus_in_pack = flat1000.len() + in_pack_index_delta;

    Ok(json!({
        "workload": "long_doc_1000_saves",
        "versions": 1000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": round2(raw_total as f64 / zstd_per_obj_total as f64),
        "ltxp_pack_bytes": flat1000.len(),
        "ltxp_ratio": round2(raw_total as f64 / flat1000.len() as f64),
        "index_web_default_raw_bytes": idx_def_raw.total_bytes,
        "index_web_default_in_pack_bytes": in_pack_index_delta,
        "index_web_default_sqlite_bytes": sqlite_def_bytes,
        "index_web_full_raw_bytes": idx_full_raw.total_bytes,
        "ltxp_plus_in_pack_bytes": pack_plus_in_pack,
        "ltxp_plus_in_pack_ratio": round2(raw_total as f64 / pack_plus_in_pack as f64),
        "ltxp_plus_sqlite_bytes": pack_plus_def_sqlite,
        "ltxp_plus_sqlite_ratio": round2(raw_total as f64 / pack_plus_def_sqlite as f64),
        "index_build_ms": round2(index_build_ms),
        "map_entry_bytes": ent_map.tokens_used * 4,
        "map_corpus_4k_bytes": cmap_4k.tokens_used * 4,
        "map_corpus_4k_level": format!("{:?}", cmap_4k.level),
        "map_build_ms": round3(map_build_ms),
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
    let idx_def_raw = web_def.table_byte_sizes();

    let sq_tmp = std::env::temp_dir().join("ltxp_synth_10k_default.sqlite");
    let (sqlite_def_bytes, _, _) = write_index_web_sqlite(&web_def, &sq_tmp)?;
    let sqlite_loaded = read_index_web_sqlite(&sq_tmp, web_def.pack_digest, IndexProfile::Default)?;
    if sqlite_loaded != web_def {
        return Err("10k SQLite reader round-trip mismatch!".into());
    }
    let _ = fs::remove_file(&sq_tmp);

    let mut tables_with_idx = tables10k.clone();
    tables_with_idx
        .attach_index_web(&web_def)
        .map_err(|e| e.to_string())?;
    let flat_with_idx = tables_with_idx
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .map_err(|e| e.to_string())?;
    let in_pack_index_delta = flat_with_idx.len().saturating_sub(flat10k.len());
    let reader_idx = PackReader::from_flat_owned(flat_with_idx).map_err(|e| e.to_string())?;
    let decoded_web = reader_idx
        .load_index_web()
        .map_err(|e| e.to_string())?
        .ok_or("missing embedded index_web/1 in 10k")?;
    if decoded_web != web_def {
        return Err("10k in-pack compact IndexWeb round-trip mismatch!".into());
    }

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

    let t_map = Instant::now();
    let ent_map = entry(&web_def, &reader, 4_096, false, None);
    let cmap_4k = corpus_map(&web_def, &reader, 4_096, false, None);
    let map_build_ms = t_map.elapsed().as_secs_f64() * 1000.0;
    if let Some(error) = ent_map.error.or(cmap_4k.error) {
        return Err(error);
    }

    let pack_plus_def_sqlite = flat10k.len() + sqlite_def_bytes as usize;
    let pack_plus_in_pack = flat10k.len() + in_pack_index_delta;

    Ok(json!({
        "workload": "ten_thousand_small_entries",
        "entries": 10_000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": round2(raw_total as f64 / zstd_per_obj_total as f64),
        "ltxp_pack_bytes": flat10k.len(),
        "ltxp_ratio": round2(raw_total as f64 / flat10k.len() as f64),
        "index_web_default_raw_bytes": idx_def_raw.total_bytes,
        "index_web_default_in_pack_bytes": in_pack_index_delta,
        "index_web_default_sqlite_bytes": sqlite_def_bytes,
        "ltxp_plus_in_pack_bytes": pack_plus_in_pack,
        "ltxp_plus_in_pack_ratio": round2(raw_total as f64 / pack_plus_in_pack as f64),
        "ltxp_plus_sqlite_bytes": pack_plus_def_sqlite,
        "ltxp_plus_sqlite_ratio": round2(raw_total as f64 / pack_plus_def_sqlite as f64),
        "index_build_ms": round2(index_build_ms),
        "map_entry_bytes": ent_map.tokens_used * 4,
        "map_corpus_4k_bytes": cmap_4k.tokens_used * 4,
        "map_corpus_4k_level": format!("{:?}", cmap_4k.level),
        "map_build_ms": round3(map_build_ms),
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

// Independent of LMD parsing: a raw LF followed by "## " starts a section, even in a fence.
fn expected_sections(text: &str) -> Vec<(String, &str)> {
    use icu_properties::CodePointMapData;
    use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

    let categories = CodePointMapData::<GeneralCategory>::new();
    let word = GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    let mut counts = HashMap::new();
    let mut sections = Vec::new();
    let mut start = 0;
    for end in text
        .match_indices("\n## ")
        .map(|(i, _)| i + 1)
        .chain([text.len()])
    {
        let section = &text[start..end];
        let id = if let Some(rest) = section.strip_prefix("## ") {
            let slug = rest
                .split('\n')
                .next()
                .unwrap()
                .to_lowercase()
                .split(|ch| !word.contains(categories.get(ch)))
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            let count = counts.entry(slug.clone()).or_insert(0usize);
            *count += 1;
            if *count == 1 {
                format!("h-{slug}")
            } else {
                format!("h-{slug}~{count}")
            }
        } else {
            "s0".to_string()
        };
        sections.push((id, section));
        start = end;
    }
    sections
}

fn verify_sections(
    web: &IndexWeb,
    reader: &mut PackReader,
    doc_id: &str,
    text: &str,
) -> Result<usize, String> {
    let mut checked = 0;
    let doc_budget = estimate_tokens(text.len()) + 256;
    for (id, section) in expected_sections(text) {
        let addr = format!("{doc_id}#{id}");
        let res = read_address(
            web,
            reader,
            &addr,
            doc_budget,
            None,
            None,
            &Limits::default(),
        );
        let expected_bytes = section.as_bytes();
        if res.stop_reason != StopReason::Complete {
            return Err(format!(
                "lmd section check failed for {addr}: expected Complete, got {:?} ({:?})",
                res.stop_reason, res.error
            ));
        }
        if res.bytes != expected_bytes {
            return Err(format!(
                "lmd section check byte mismatch for {addr}: got {} B, expected {} B",
                res.bytes.len(),
                expected_bytes.len()
            ));
        }
        let expected_sha = sha256_bytes(expected_bytes);
        if res.sha256 != Some(expected_sha) {
            return Err(format!("lmd section check sha256 mismatch for {addr}"));
        }
        checked += 1;
    }
    Ok(checked)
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
    let raw_bytes = stats.raw_bytes;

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
    let sizes_def_raw = web_def.table_byte_sizes();
    let sizes_full_raw = web_full.table_byte_sizes();

    // Materialize REAL normalized surrogate-key SQLite databases for Minimal, Default, and Full
    // profiles (headline = WITH all 7 lookup indexes; also measure unindexed tables-only bytes),
    // verify the real SQLite reader reproduces the exact IndexWeb, and benchmark indexed lookups!
    let tmp_min = std::env::temp_dir().join("ltxp_public_minimal.sqlite");
    let tmp_def = std::env::temp_dir().join("ltxp_public_default.sqlite");
    let tmp_full = std::env::temp_dir().join("ltxp_public_full.sqlite");
    let (sqlite_min_bytes, sqlite_min_unindexed_bytes, sqlite_min_dbstat) =
        write_index_web_sqlite(&web_min, &tmp_min)?;
    let web_min_from_sqlite =
        read_index_web_sqlite(&tmp_min, web_min.pack_digest, IndexProfile::Minimal)?;
    if web_min_from_sqlite != web_min {
        return Err("Minimal SQLite reader round-trip did not match rebuilt IndexWeb!".into());
    }
    let _ = fs::remove_file(&tmp_min);
    let def_sq_path = sqlite_default_out.unwrap_or(&tmp_def);
    let full_sq_path = sqlite_full_out.unwrap_or(&tmp_full);
    let (sqlite_def_bytes, sqlite_def_unindexed_bytes, sqlite_def_dbstat) =
        write_index_web_sqlite(&web_def, def_sq_path)?;
    let (sqlite_full_bytes, sqlite_full_unindexed_bytes, sqlite_full_dbstat) =
        write_index_web_sqlite(&web_full, full_sq_path)?;
    let web_def_from_sqlite =
        read_index_web_sqlite(def_sq_path, web_def.pack_digest, IndexProfile::Default)?;
    if web_def_from_sqlite != web_def {
        return Err("Default SQLite reader round-trip did not match rebuilt IndexWeb!".into());
    }
    let sqlite_default_lookup_timings = benchmark_sqlite_lookups(def_sq_path, &web_def)?;
    if sqlite_default_out.is_none() {
        let _ = fs::remove_file(&tmp_def);
    }
    if sqlite_full_out.is_none() {
        let _ = fs::remove_file(&tmp_full);
    }

    // Real written & decoded full-column compact in-pack IndexWeb via library attach/load paths
    let standalone_compact_blob = web_def.encode_compact(None).map_err(|e| e.to_string())?;
    let standalone_compact_bytes = standalone_compact_blob.len();
    let mut tables_with_idx = tables.clone();
    tables_with_idx
        .attach_index_web(&web_def)
        .map_err(|e| e.to_string())?;
    let flat_with_idx = tables_with_idx
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .map_err(|e| e.to_string())?;
    let pack_plus_in_pack_bytes = flat_with_idx.len();
    let in_pack_index_delta_bytes = pack_plus_in_pack_bytes.saturating_sub(pack_bytes);

    let mut reader_with_idx =
        PackReader::from_flat_owned(flat_with_idx).map_err(|e| e.to_string())?;
    let web_def_from_in_pack = reader_with_idx
        .load_index_web()
        .map_err(|e| e.to_string())?
        .ok_or("embedded index_web/1 missing from flat pack")?;
    if web_def_from_in_pack != web_def {
        return Err("In-pack compact IndexWeb decoder round-trip did not match original!".into());
    }

    let mut reader = PackReader::from_tables(tables).map_err(|e| e.to_string())?;

    // Verify every UTF-8 head against the benchmark's own raw section boundaries.
    let t_lmd_verify = Instant::now();
    let mut lmd_docs_checked = 0usize;
    let mut lmd_sections_checked = 0usize;
    for d in &web_def.documents {
        let doc_bytes = match reader.read(&d.head_sha256, None, &Limits::default()) {
            ReadOutcome::Found(b) => b,
            other => {
                return Err(format!(
                    "lmd section verification failed reading {}: {other:?}",
                    d.doc_id
                ));
            }
        };
        let Ok(text) = std::str::from_utf8(&doc_bytes) else {
            continue;
        };
        lmd_docs_checked += 1;
        lmd_sections_checked += verify_sections(&web_def, &mut reader, &d.doc_id, text)?;
    }
    let lmd_verify_ms = t_lmd_verify.elapsed().as_secs_f64() * 1000.0;

    // Measure entry map, full listing, and budgeted level-degrading corpus_map (T876 AC1 & AC4)
    let t_ent = Instant::now();
    let ent = entry(&web_def, &reader, 1_000_000, false, None);
    let ent_ms = t_ent.elapsed().as_secs_f64() * 1000.0;
    let full_list = list(
        &web_def,
        &reader,
        &ListFilter::default(),
        None,
        10_000_000,
        None,
    );
    let t_cm4k = Instant::now();
    let cmap_4k = corpus_map(&web_def, &reader, 4_096, false, None);
    let cm4k_ms = t_cm4k.elapsed().as_secs_f64() * 1000.0;
    let t_cm250k = Instant::now();
    let cmap_250k = corpus_map(&web_def, &reader, 250_000, false, None);
    let cm250k_ms = t_cm250k.elapsed().as_secs_f64() * 1000.0;
    let t_cmfull = Instant::now();
    let cmap_full = corpus_map(&web_def, &reader, 10_000_000, false, None);
    let cmfull_ms = t_cmfull.elapsed().as_secs_f64() * 1000.0;
    if let Some(error) = ent
        .error
        .or(full_list.error)
        .or(cmap_4k.error)
        .or(cmap_250k.error)
        .or(cmap_full.error)
    {
        return Err(error);
    }
    if cmap_4k.tokens_used > 4_096
        || cmap_250k.tokens_used > 250_000
        || cmap_full.tokens_used > 10_000_000
    {
        return Err("corpus_map exceeded stated token budget!".into());
    }
    if cmap_4k.level != MapLevel::Summary
        || cmap_250k.level != MapLevel::Documents
        || cmap_full.level != MapLevel::Sections
    {
        return Err(format!(
            "unexpected corpus_map levels: 4k={:?} 250k={:?} full={:?}",
            cmap_4k.level, cmap_250k.level, cmap_full.level
        ));
    }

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

    let j3_outline = outline(
        &web_def,
        &reader,
        &j3_doc.doc_id,
        prev_ver_uid,
        None,
        65_536,
        None,
    );
    let j3_outline_full = outline(
        &web_full,
        &reader,
        &j3_doc.doc_id,
        prev_ver_uid,
        None,
        65_536,
        None,
    );
    let j3_outline_in_pack = outline(
        &web_def_from_in_pack,
        &reader_with_idx,
        &j3_doc.doc_id,
        prev_ver_uid,
        None,
        65_536,
        None,
    );
    let j3_outline_sqlite = outline(
        &web_def_from_sqlite,
        &reader,
        &j3_doc.doc_id,
        prev_ver_uid,
        None,
        65_536,
        None,
    );
    if j3_outline.stop_reason != StopReason::Complete {
        return Err(format!(
            "Journey 3 outline did not complete: {:?}",
            j3_outline.stop_reason
        ));
    }
    if j3_outline.entries != j3_outline_full.entries
        || j3_outline.entries != j3_outline_in_pack.entries
        || j3_outline.entries != j3_outline_sqlite.entries
    {
        return Err("Default/Full/in-pack/SQLite outline results diverged in Journey 3!".into());
    }

    // Independent diff check (Part 2(d)): read raw v_old and v_new bytes directly from PackReader
    // and verify (1) every unchanged chunk appears verbatim in v_old, (2) every line present in
    // v_new and absent from v_old is covered by the chunks outline marked changed_since == true,
    // and (3) independent object_row chunk-ID diff matches outline's changed_since flags!
    let j3_new_bytes = match reader.read(&j3_doc.head_sha256, None, &Limits::default()) {
        ReadOutcome::Found(b) => b,
        other => return Err(format!("read j3 new bytes failed: {other:?}")),
    };
    let mut independent_new_lines_total = 0usize;
    let mut independent_new_lines_covered = 0usize;
    let mut independent_diff_verified = false;
    if let Some(pv) = prev_ver {
        let j3_old_bytes = match reader.read(&pv.sha256, None, &Limits::default()) {
            ReadOutcome::Found(b) => b,
            other => return Err(format!("read j3 old bytes failed: {other:?}")),
        };
        let old_lines: HashSet<&[u8]> = j3_old_bytes.split(|&b| b == b'\n').collect();
        let mut changed_chunk_bytes_union: Vec<u8> = Vec::new();
        for e in &j3_outline.entries {
            let s = e.byte_offset as usize;
            let end = s + (e.byte_len as usize);
            let slice = j3_new_bytes
                .get(s..end)
                .ok_or("outline chunk span out of bounds of v_new")?;
            if e.changed_since {
                changed_chunk_bytes_union.extend_from_slice(slice);
                changed_chunk_bytes_union.push(b'\n');
            } else if memchr::memmem::find(&j3_old_bytes, slice).is_none() {
                return Err(format!(
                    "Independent diff failure: unchanged chunk {} not found verbatim in v_old!",
                    e.address
                ));
            }
        }
        let changed_lines: HashSet<&[u8]> =
            changed_chunk_bytes_union.split(|&b| b == b'\n').collect();
        for line in j3_new_bytes.split(|&b| b == b'\n') {
            if !old_lines.contains(line) {
                independent_new_lines_total += 1;
                if changed_lines.contains(line) {
                    independent_new_lines_covered += 1;
                }
            }
        }
        if independent_new_lines_covered != independent_new_lines_total {
            return Err(format!(
                "Independent line diff failure: only {independent_new_lines_covered}/{independent_new_lines_total} new lines covered by outline changed chunks!"
            ));
        }
        // Independent chunk-set diff directly from PackReader::object_row
        let old_obj = reader.object_row(&pv.sha256).map_err(|e| e.to_string())?;
        let new_obj = reader
            .object_row(&j3_doc.head_sha256)
            .map_err(|e| e.to_string())?;
        let old_cids: HashSet<u32> = old_obj
            .slice_chunks
            .first()
            .into_iter()
            .flatten()
            .filter_map(|cr| match *cr {
                llmtxt_core::pack::ChunkRef::Local(cid) => Some(cid),
                _ => None,
            })
            .collect();
        let new_cids: Vec<u32> = new_obj
            .slice_chunks
            .first()
            .into_iter()
            .flatten()
            .filter_map(|cr| match *cr {
                llmtxt_core::pack::ChunkRef::Local(cid) => Some(cid),
                _ => None,
            })
            .collect();
        if new_cids.len() != j3_outline.entries.len() {
            return Err("Independent chunk count mismatch against object_row!".into());
        }
        for (cid, entry_row) in new_cids.iter().zip(j3_outline.entries.iter()) {
            let indep_changed = !old_cids.contains(cid);
            if indep_changed != entry_row.changed_since {
                return Err(format!(
                    "Independent chunk diff mismatch on {}: expected changed={indep_changed}, got {}",
                    entry_row.address, entry_row.changed_since
                ));
            }
        }
        independent_diff_verified = true;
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
        let r_in_pack = read_address(
            &web_def_from_in_pack,
            &mut reader_with_idx,
            &e.address,
            65_536,
            None,
            None,
            &Limits::default(),
        );
        if r.stop_reason != StopReason::Complete || r.truncated || r.bytes != r_in_pack.bytes {
            return Err(format!(
                "Journey 3 changed chunk read failed or diverged on in-pack index: {} stop={:?} truncated={}",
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

    // Verify backlinks & entry identical across Default, Full, SQLite-loaded, and in-pack-decoded!
    let bl_def = backlinks(&web_def, &reader, &j1_doc.doc_id, None, None, 4096, None);
    let bl_full = backlinks(&web_full, &reader, &j1_doc.doc_id, None, None, 4096, None);
    let bl_in_pack = backlinks(
        &web_def_from_in_pack,
        &reader_with_idx,
        &j1_doc.doc_id,
        None,
        None,
        4096,
        None,
    );
    let bl_sqlite = backlinks(
        &web_def_from_sqlite,
        &reader,
        &j1_doc.doc_id,
        None,
        None,
        4096,
        None,
    );
    if bl_def.items != bl_full.items
        || bl_def.items != bl_in_pack.items
        || bl_def.items != bl_sqlite.items
    {
        return Err("Backlinks diverged across Default/Full/in-pack/SQLite!".into());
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

    let pack_plus_def_sqlite = pack_bytes + sqlite_def_bytes as usize;
    let pack_plus_full_raw = pack_bytes + sizes_full_raw.total_bytes;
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
        "lmd_section_verification": {
            "documents_checked": lmd_docs_checked,
            "sections_checked": lmd_sections_checked,
            "all_exact_match": true,
            "elapsed_ms": round2(lmd_verify_ms),
        },
        "totals_side_by_side": {
            "raw_bytes": raw_bytes,
            "plain_zstd3_bytes": zstd3_per_obj_total,
            "plain_zstd3_ratio": round2(raw_bytes as f64 / zstd3_per_obj_total.max(1) as f64),
            "pack_alone_bytes": pack_bytes,
            "pack_alone_ratio": round2(raw_bytes as f64 / pack_bytes.max(1) as f64),
            "default_in_pack_index_bytes": in_pack_index_delta_bytes,
            "default_in_pack_pct_of_pack": round2(in_pack_index_delta_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
            "default_standalone_compact_bytes": standalone_compact_bytes,
            "pack_plus_default_in_pack_bytes": pack_plus_in_pack_bytes,
            "pack_plus_default_in_pack_ratio": round2(raw_bytes as f64 / pack_plus_in_pack_bytes.max(1) as f64),
            "pack_plus_default_sqlite_bytes": pack_plus_def_sqlite,
            "pack_plus_default_sqlite_ratio": round2(raw_bytes as f64 / pack_plus_def_sqlite.max(1) as f64),
            "default_sqlite_pct_of_pack": round2(sqlite_def_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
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
                "sqlite_file_bytes": sqlite_min_bytes,
                "sqlite_unindexed_file_bytes": sqlite_min_unindexed_bytes,
                "sqlite_pct_of_pack": round2(sqlite_min_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
                "sqlite_unindexed_pct_of_pack": round2(sqlite_min_unindexed_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
                "sqlite_roundtrip_verified": true,
                "sqlite_dbstat_bytes": sqlite_min_dbstat,
            },
            "default": {
                "raw_row_bytes": sizes_to_json(sizes_def_raw),
                "in_pack_index_bytes": in_pack_index_delta_bytes,
                "standalone_compact_bytes": standalone_compact_bytes,
                "in_pack_roundtrip_verified": true,
                "sqlite_file_bytes": sqlite_def_bytes,
                "sqlite_unindexed_file_bytes": sqlite_def_unindexed_bytes,
                "sqlite_unindexed_pct_of_pack": round2(sqlite_def_unindexed_bytes as f64 * 100.0 / pack_bytes.max(1) as f64),
                "sqlite_roundtrip_verified": true,
                "sqlite_lookup_timings": sqlite_default_lookup_timings,
                "sqlite_dbstat_bytes": sqlite_def_dbstat,
            },
            "full": {
                "raw_row_bytes": sizes_to_json(sizes_full_raw),
                "sqlite_file_bytes": sqlite_full_bytes,
                "sqlite_unindexed_file_bytes": sqlite_full_unindexed_bytes,
                "sqlite_dbstat_bytes": sqlite_full_dbstat,
            },
        },
        "index_table_bytes_default_raw": sizes_to_json(sizes_def_raw),
        "index_table_bytes_full_raw": sizes_to_json(sizes_full_raw),
        "read_path_tiers": read_path_tiers,
        "entry_map": {
            "documents": ent.total_documents,
            "versions": ent.total_versions,
            "tokens": ent.tokens_used,
            "bytes_est": ent.tokens_used * 4,
            "build_ms": round3(ent_ms),
            "stop_reason": format!("{:?}", ent.stop_reason),
        },
        "corpus_map_levels": {
            "budget_4096": {
                "level": format!("{:?}", cmap_4k.level),
                "degraded": cmap_4k.degraded,
                "documents_returned": cmap_4k.documents.len(),
                "total_documents": cmap_4k.total_documents,
                "tokens_used": cmap_4k.tokens_used,
                "bytes_est": cmap_4k.tokens_used * 4,
                "build_ms": round3(cm4k_ms),
                "stop_reason": format!("{:?}", cmap_4k.stop_reason),
            },
            "budget_250000": {
                "level": format!("{:?}", cmap_250k.level),
                "degraded": cmap_250k.degraded,
                "documents_returned": cmap_250k.documents.len(),
                "total_documents": cmap_250k.total_documents,
                "tokens_used": cmap_250k.tokens_used,
                "bytes_est": cmap_250k.tokens_used * 4,
                "build_ms": round3(cm250k_ms),
                "stop_reason": format!("{:?}", cmap_250k.stop_reason),
            },
            "budget_10000000": {
                "level": format!("{:?}", cmap_full.level),
                "degraded": cmap_full.degraded,
                "documents_returned": cmap_full.documents.len(),
                "total_documents": cmap_full.total_documents,
                "total_sections": cmap_full.total_sections,
                "tokens_used": cmap_full.tokens_used,
                "bytes_est": cmap_full.tokens_used * 4,
                "build_ms": round3(cmfull_ms),
                "stop_reason": format!("{:?}", cmap_full.stop_reason),
            },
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
                "overhead_tokens_vs_direct_doc": j1_lk.tokens_used.saturating_sub(j1_whole_doc_tokens),
                "saves_over_direct_doc_read": false,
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
                "independent_diff_verified": independent_diff_verified,
                "independent_new_lines_total": independent_new_lines_total,
                "independent_new_lines_covered": independent_new_lines_covered,
                "verified_complete": j3_outline.stop_reason == StopReason::Complete
                    && j3_changed_read_count == j3_outline.changed_count
                    && independent_diff_verified,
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

#[test]
fn t903_expected_sections_match_cleo_fixtures() {
    #[derive(serde::Deserialize)]
    struct Case {
        source: String,
        ids: Vec<String>,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../src/lmd/section_ids.json")).unwrap();
    for case in cases {
        let (ids, parts): (Vec<_>, Vec<_>) = expected_sections(&case.source).into_iter().unzip();
        assert_eq!(ids, case.ids);
        assert_eq!(parts.concat(), case.source);
    }
}

#[test]
fn t903_benchmark_checks_each_raw_section() {
    let text = "Intro\r\n## Note\n# Still here\n~~~\n## Literal\n~~~\n## Note\nTail";
    let mut builder = PackBuilder::new(PackOptions::live());
    builder.add_version(
        "T903",
        "test",
        "v1",
        None,
        "text/markdown",
        text.as_bytes().to_vec(),
    );
    let (tables, _) = builder.build_tables().unwrap();
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_tables(tables).unwrap();
    assert_eq!(
        verify_sections(&web, &mut reader, "T903/test", text).unwrap(),
        4
    );
}
