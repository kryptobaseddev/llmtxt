//! Deterministic synthetic benchmark & public-corpus IndexWeb / Atlas evaluator (T875 / T876).
//!
//! Subcommands:
//! - `pack_bench synthetic --out <json>`: runs seeded 1,000-edit long-doc chain and 10,000-entry
//!   independent workloads comparing raw, zstd-3 per object, and ltxp (with all indexes, peak RSS,
//!   append cost, cold/warm latest & old reads, literal search, truncation recovery, and byte-exact
//!   verification of every historical version).
//! - `pack_bench atlas --corpus <dir> --manifest <tsv> --out <json>`: builds an LTXP v2 pack and
//!   IndexWeb over a public history corpus and reports bytes per index table, entry map & full
//!   listing sizes, and token usage for three scripted agent journeys vs whole-document fetches.

use llmtxt_core::pack::{
    CODEC_ZSTD_1, CodecRegistry, IndexWeb, Limits, ListFilter, LooseObject, ManifestAlias,
    PackBuilder, PackOptions, PackReader, ReadOutcome, RefEdgeRow, SearchOptions, entry,
    estimate_tokens, list, lookup, outline, read_address, repack_flat, search_atlas, sha256_bytes,
};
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

    // Truncation recovery check (every truncated prefix MUST fail cleanly!)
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
    let web =
        IndexWeb::rebuild(&tables1000, &[], None, &Limits::default()).map_err(|e| e.to_string())?;
    let idx_sizes = web.table_byte_sizes();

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

    // Cold latest read
    reader.reset_decode_cache();
    let t0 = Instant::now();
    let r_head = reader.read(&head_sha, None, &Limits::default());
    let cold_latest_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_latest_blocks = reader.blocks_decoded();
    if !matches!(r_head, ReadOutcome::Found(ref b) if *b == versions[999].2) {
        return Err("cold latest read mismatch".into());
    }

    // Warm latest read (20x avg)
    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&head_sha, None, &Limits::default());
    }
    let warm_latest_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    // Cold old read (v0001)
    reader.reset_decode_cache();
    let t0 = Instant::now();
    let r_old = reader.read(&old_sha, None, &Limits::default());
    let cold_old_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cold_old_blocks = reader.blocks_decoded();
    if !matches!(r_old, ReadOutcome::Found(ref b) if *b == versions[0].2) {
        return Err("cold old read mismatch".into());
    }

    // Warm old read (20x avg)
    let t0 = Instant::now();
    for _ in 0..20 {
        let _ = reader.read(&old_sha, None, &Limits::default());
    }
    let warm_old_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;

    // Exact literal search check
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

    Ok(json!({
        "workload": "long_doc_1000_saves",
        "versions": 1000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": (raw_total as f64 / zstd_per_obj_total as f64 * 100.0).round() / 100.0,
        "ltxp_pack_bytes": flat1000.len(),
        "ltxp_ratio": (raw_total as f64 / flat1000.len() as f64 * 100.0).round() / 100.0,
        "index_web_bytes": idx_sizes.total_bytes,
        "ltxp_plus_index_web_bytes": flat1000.len() + idx_sizes.total_bytes,
        "num_blocks": stats.num_blocks,
        "append_bytes_per_save": (append_bytes_per_save * 10.0).round() / 10.0,
        "repack_10_loose_ms": (append_ms * 10.0).round() / 10.0,
        "cold_read_latest_ms": (cold_latest_ms * 1000.0).round() / 1000.0,
        "cold_read_latest_blocks": cold_latest_blocks,
        "warm_read_latest_ms": (warm_latest_ms * 1000.0).round() / 1000.0,
        "cold_read_old_ms": (cold_old_ms * 1000.0).round() / 1000.0,
        "cold_read_old_blocks": cold_old_blocks,
        "warm_read_old_ms": (warm_old_ms * 1000.0).round() / 1000.0,
        "literal_search_ms": (search_ms * 1000.0).round() / 1000.0,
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
    let web =
        IndexWeb::rebuild(&tables10k, &[], None, &Limits::default()).map_err(|e| e.to_string())?;
    let idx_sizes = web.table_byte_sizes();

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

    Ok(json!({
        "workload": "ten_thousand_small_entries",
        "entries": 10_000,
        "raw_bytes": raw_total,
        "zstd3_per_object_bytes": zstd_per_obj_total,
        "zstd3_ratio": (raw_total as f64 / zstd_per_obj_total as f64 * 100.0).round() / 100.0,
        "ltxp_pack_bytes": flat10k.len(),
        "ltxp_ratio": (raw_total as f64 / flat10k.len() as f64 * 100.0).round() / 100.0,
        "index_web_bytes": idx_sizes.total_bytes,
        "ltxp_plus_index_web_bytes": flat10k.len() + idx_sizes.total_bytes,
        "num_blocks": stats.num_blocks,
        "append_bytes_per_entry": (append_bytes_per_entry * 10.0).round() / 10.0,
        "repack_100_loose_ms": (append_ms * 10.0).round() / 10.0,
        "cold_read_latest_ms": (cold_latest_ms * 1000.0).round() / 1000.0,
        "cold_read_latest_blocks": cold_latest_blocks,
        "warm_read_latest_ms": (warm_latest_ms * 1000.0).round() / 1000.0,
        "cold_read_old_ms": (cold_old_ms * 1000.0).round() / 1000.0,
        "cold_read_old_blocks": cold_old_blocks,
        "warm_read_old_ms": (warm_old_ms * 1000.0).round() / 1000.0,
        "literal_search_ms": (search_ms * 1000.0).round() / 1000.0,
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

    // Group each path into a deterministic version chain (sorted by size ASC, sha ASC)
    for (path, mut revs) in by_path {
        revs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut prev_ver: Option<String> = None;
        for (idx, (sha_hex, _sz)) in revs.iter().enumerate() {
            let body = fs::read(corpus_dir.join(sha_hex)).map_err(|e| e.to_string())?;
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

    // Supply synthetic host directory-sibling ref edges (host scanner responsibility, zero MD parsing!)
    let mut host_refs: Vec<RefEdgeRow> = Vec::new();
    let mut prev_by_dir: BTreeMap<String, String> = BTreeMap::new();
    let mut unique_slugs: Vec<String> = tables.manifest.iter().map(|m| m.slug.clone()).collect();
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
                kind: "sibling".to_string(),
            });
        }
        prev_by_dir.insert(dir, doc_id);
    }

    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default())
        .map_err(|e| e.to_string())?;
    let sizes = web.table_byte_sizes();
    let mut reader = PackReader::from_tables(tables).map_err(|e| e.to_string())?;

    // Measure entry map size and full listing size
    let ent = entry(&web, 1_000_000, false, None);
    let full_list = list(&web, &ListFilter::default(), None, 10_000_000, None);

    // Journey 1: Known ID lookup (largest non-changelog multi-save document, budget 512 tokens)
    let j1_doc = web
        .documents
        .iter()
        .filter(|d| d.slug != "CHANGELOG.md" && d.version_count >= 5 && d.head_size >= 4000)
        .max_by_key(|d| d.head_size)
        .or_else(|| web.documents.first())
        .ok_or("no documents in public corpus")?;
    let j1_lk = lookup(
        &web,
        &mut reader,
        &j1_doc.doc_id,
        512,
        None,
        None,
        &Limits::default(),
    );
    let j1_whole_doc_tokens = estimate_tokens(j1_doc.head_size as usize);

    // Journey 2: Find a section by literal phrase then read ONLY that chunk vs whole matching docs
    let j2_body = match reader.read(&j1_doc.head_sha256, None, &Limits::default()) {
        ReadOutcome::Found(b) => b,
        other => return Err(format!("read j1_doc failed: {other:?}")),
    };
    let j2_phrase: String = j2_body
        .split(|&b| b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .find(|l| l.len() >= 24 && l.len() <= 56 && l.is_ascii())
        .unwrap_or("README")
        .to_string();
    let j2_search = search_atlas(
        &web,
        &mut reader,
        j2_phrase.as_bytes(),
        &SearchOptions {
            budget_tokens: 512,
            snippet_bytes: 120,
            ..Default::default()
        },
        None,
        None,
        &Limits::default(),
    );
    let j2_read_tokens = if let Some(first_hit) = j2_search.hits.first() {
        read_address(
            &web,
            &mut reader,
            &first_hit.address,
            512,
            None,
            None,
            &Limits::default(),
        )
        .tokens_used
    } else {
        0
    };
    let j2_atlas_tokens = j2_search.tokens_used + j2_read_tokens;
    let j2_whole_docs_tokens: usize = j2_search
        .hits
        .iter()
        .filter_map(|h| web.documents.iter().find(|d| d.doc_id == h.doc_id))
        .map(|d| estimate_tokens(d.head_size as usize))
        .sum::<usize>()
        .max(j1_whole_doc_tokens);

    // Journey 3: What changed since previous version (outline + read ONLY changed chunks vs 2 whole docs!)
    let j3_doc = web
        .documents
        .iter()
        .filter(|d| d.version_count >= 5 && d.head_size >= 8000)
        .max_by_key(|d| d.version_count)
        .unwrap_or(j1_doc);
    let j3_vers: Vec<_> = web
        .versions
        .iter()
        .filter(|v| v.doc_id == j3_doc.doc_id)
        .collect();
    let prev_ver = if j3_vers.len() >= 2 {
        Some(j3_vers[j3_vers.len() - 2])
    } else {
        None
    };
    let j3_outline = outline(
        &web,
        &j3_doc.doc_id,
        prev_ver.map(|v| v.version_uid.as_str()),
        None,
        2048,
        None,
    );
    let mut j3_changed_read_tokens = 0usize;
    for e in j3_outline
        .entries
        .iter()
        .filter(|e| e.changed_since)
        .take(5)
    {
        let r = read_address(
            &web,
            &mut reader,
            &e.address,
            512,
            None,
            None,
            &Limits::default(),
        );
        j3_changed_read_tokens += r.tokens_used;
    }
    let j3_atlas_tokens = j3_outline.tokens_used + j3_changed_read_tokens;
    let j3_whole_two_versions_tokens =
        estimate_tokens(j3_doc.head_size as usize + prev_ver.map_or(0, |v| v.byte_size as usize));

    Ok(json!({
        "corpus_objects": stats.total_objects,
        "corpus_raw_bytes": stats.raw_bytes,
        "ltxp_zstd_pack_bytes": flat.len(),
        "documents": web.documents.len(),
        "versions": web.versions.len(),
        "index_table_bytes": {
            "documents": sizes.documents_bytes,
            "versions": sizes.versions_bytes,
            "composition": sizes.composition_bytes,
            "blocks": sizes.blocks_bytes,
            "refs": sizes.refs_bytes,
            "identifiers": sizes.identifiers_bytes,
            "ident_refs": sizes.ident_refs_bytes,
            "search_index": sizes.search_index_bytes,
            "total": sizes.total_bytes,
        },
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
                "stop_reason": format!("{:?}", j1_lk.stop_reason),
            },
            "find_section_by_literal": {
                "phrase_len": j2_phrase.len(),
                "hits": j2_search.hits.len(),
                "atlas_tokens": j2_atlas_tokens,
                "whole_docs_tokens": j2_whole_docs_tokens,
            },
            "changed_since_version": {
                "doc_id": j3_doc.doc_id,
                "changed_chunks": j3_outline.changed_count,
                "total_chunks": j3_outline.total_entries,
                "atlas_tokens": j3_atlas_tokens,
                "whole_two_versions_tokens": j3_whole_two_versions_tokens,
                "outline_stop_reason": format!("{:?}", j3_outline.stop_reason),
            },
        },
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "Usage: pack_bench <synthetic --out FILE | atlas --corpus DIR --manifest TSV --out FILE>"
        );
        std::process::exit(2);
    }
    let res: Result<(), String> = match args[1].as_str() {
        "synthetic" => {
            let out_path = args
                .windows(2)
                .find(|w| w[0] == "--out")
                .map(|w| w[1].as_str());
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
            let corpus = args
                .windows(2)
                .find(|w| w[0] == "--corpus")
                .map(|w| w[1].as_str())
                .ok_or_else(|| "missing --corpus".to_string());
            let manifest = args
                .windows(2)
                .find(|w| w[0] == "--manifest")
                .map(|w| w[1].as_str())
                .ok_or_else(|| "missing --manifest".to_string());
            let out_path = args
                .windows(2)
                .find(|w| w[0] == "--out")
                .map(|w| w[1].as_str());
            match (corpus, manifest) {
                (Ok(c), Ok(m)) => {
                    let val = run_atlas_public_bench(Path::new(c), Path::new(m));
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
