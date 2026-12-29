//! Corpus Map: one compact navigation line per document and per section,
//! giving an agent address, title, size, hash prefix, and link counts
//! without expanding any stored text blocks.
//!
//! Provides BOTH:
//! - Flat TSV rendering (`render_tsv`): exact 1-line-per-doc and 1-line-per-section view.
//! - Compact Deduplicated Graph Encoding (`CompactCorpusMap`): deduplicates repeated
//!   titles/headings across document versions and stores doc/section metadata columnarly
//!   in similarity order so the entire Corpus Map fits in ~150-250 KB compressed while
//!   reconstructing the exact 99K-line TSV in milliseconds without touching text blocks!

use crate::bwt_rindex::{decode_varint, encode_varint};
use crate::chunk::DocKind;
use anyhow::Result;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct SectionMeta {
    pub level: u8,
    pub offset: u32,
    pub len: u32,
    pub out_links: u32,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct DocMapEntry {
    pub doc_id: u32,
    pub sha256_prefix: [u8; 6], // 12 hex chars = 6 raw bytes!
    pub kind: DocKind,
    pub raw_size: u32,
    pub first_block: u32,
    pub block_count: u16,
    pub out_links: u32,
    pub in_links: u32,
    pub title: String,
    pub sections: Vec<SectionMeta>,
}

/// Extract document title (frontmatter title, first Markdown heading, JSON root summary, or first line).
fn extract_title(data: &[u8], kind: DocKind) -> String {
    let text = String::from_utf8_lossy(data);
    match kind {
        DocKind::MdFm => {
            let mut in_fm = false;
            for (idx, line) in text.lines().enumerate() {
                if idx == 0 && line.trim() == "---" {
                    in_fm = true;
                    continue;
                }
                if in_fm {
                    if line.trim() == "---" {
                        break;
                    }
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix("title:") {
                        let t = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                        if !t.is_empty() {
                            return sanitize_title(t);
                        }
                    }
                }
            }
            for line in text.lines() {
                let t = line.trim_start();
                if t.starts_with('#') {
                    let h = t.trim_start_matches('#').trim();
                    if !h.is_empty() {
                        return sanitize_title(h);
                    }
                }
            }
            "(frontmatter)".to_string()
        }
        DocKind::Md => {
            for line in text.lines().take(40) {
                let t = line.trim_start();
                if t.starts_with('#') {
                    let h = t.trim_start_matches('#').trim();
                    if !h.is_empty() {
                        return sanitize_title(h);
                    }
                }
            }
            first_nonempty_line(&text)
        }
        DocKind::Json => {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(data) {
                if let Some(obj) = val.as_object() {
                    let keys: Vec<&str> = obj.keys().take(4).map(|s| s.as_str()).collect();
                    return sanitize_title(&format!("json:dict({})[{}]", obj.len(), keys.join(",")));
                } else if let Some(arr) = val.as_array() {
                    return format!("json:list({})", arr.len());
                }
            }
            "json".to_string()
        }
        DocKind::Html | DocKind::Other => first_nonempty_line(&text),
    }
}

fn first_nonempty_line(text: &str) -> String {
    for line in text.lines().take(20) {
        let t = line.trim();
        if !t.is_empty() {
            return sanitize_title(t);
        }
    }
    "(empty)".to_string()
}

fn sanitize_title(s: &str) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c == '\t' || c == '\n' || c == '\r' { ' ' } else { c })
        .take(80)
        .collect();
    clean.trim().to_string()
}

/// Count markdown links `[...](...)`, bare URLs `http://`/`https://`, wikilinks `[[...]]`,
/// and collect any 64-hex SHA-256 references pointing to other corpus objects.
pub fn scan_links_and_sha_refs(
    data: &[u8],
    corpus_hashes: &HashSet<String>,
    self_hash: &str,
) -> (u32, Vec<String>) {
    let mut links = 0u32;
    let mut i = 0usize;
    let len = data.len();
    let mut sha_refs = Vec::new();

    while i < len {
        match data[i] {
            b']' if i + 1 < len && data[i + 1] == b'(' => {
                links += 1;
                i += 2;
                continue;
            }
            b'[' if i + 1 < len && data[i + 1] == b'[' => {
                links += 1;
                i += 2;
                continue;
            }
            b'h' if i + 7 < len
                && (&data[i..i + 7] == b"http://"
                    || (i + 8 <= len && &data[i..i + 8] == b"https://")) =>
            {
                links += 1;
                i += 7;
                continue;
            }
            b if is_lower_hex(b) => {
                let prev_ok = i == 0 || !data[i - 1].is_ascii_alphanumeric();
                if prev_ok && i + 64 <= len {
                    let mut k = 0usize;
                    while k < 64 && is_lower_hex(data[i + k]) {
                        k += 1;
                    }
                    let next_ok = i + 64 == len || !data[i + 64].is_ascii_alphanumeric();
                    if k == 64 && next_ok {
                        if let Ok(s) = std::str::from_utf8(&data[i..i + 64]) {
                            if s != self_hash && corpus_hashes.contains(s) {
                                sha_refs.push(s.to_string());
                                links += 1;
                            }
                        }
                        i += 64;
                        continue;
                    } else if k > 4 {
                        i += k;
                        continue;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    (links, sha_refs)
}

#[inline]
fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn extract_sections(data: &[u8], kind: DocKind) -> Vec<SectionMeta> {
    if kind != DocKind::Md && kind != DocKind::MdFm {
        return Vec::new();
    }
    let mut heading_starts: Vec<(usize, u8, String)> = Vec::new();
    let mut pos = 0usize;
    let mut in_fence = false;
    while pos < data.len() {
        let line_end = memchr::memchr(b'\n', &data[pos..])
            .map(|r| pos + r)
            .unwrap_or(data.len());
        let line = &data[pos..line_end];
        if line.starts_with(b"```") || line.starts_with(b"~~~") {
            in_fence = !in_fence;
        } else if !in_fence && line.starts_with(b"#") {
            let mut lvl = 0usize;
            while lvl < line.len() && lvl < 6 && line[lvl] == b'#' {
                lvl += 1;
            }
            if lvl >= 1 && lvl < line.len() && (line[lvl] == b' ' || line[lvl] == b'\t') {
                let title_raw = String::from_utf8_lossy(&line[lvl + 1..]);
                let title = sanitize_title(&title_raw);
                if !title.is_empty() {
                    heading_starts.push((pos, lvl as u8, title));
                }
            }
        }
        pos = if line_end < data.len() {
            line_end + 1
        } else {
            data.len()
        };
    }

    let mut sections = Vec::with_capacity(heading_starts.len());
    let empty_set: HashSet<String> = HashSet::new();
    for idx in 0..heading_starts.len() {
        let (start, level, ref title) = heading_starts[idx];
        let end = if idx + 1 < heading_starts.len() {
            heading_starts[idx + 1].0
        } else {
            data.len()
        };
        let (out_links, _) = scan_links_and_sha_refs(&data[start..end], &empty_set, "");
        sections.push(SectionMeta {
            level,
            offset: start as u32,
            len: (end - start) as u32,
            out_links,
            title: title.clone(),
        });
    }
    sections
}

fn hex12_to_bytes6(hex: &str) -> [u8; 6] {
    let mut out = [0u8; 6];
    let b = hex.as_bytes();
    for i in 0..6 {
        let hi = nib(b[2 * i]);
        let lo = nib(b[2 * i + 1]);
        out[i] = (hi << 4) | lo;
    }
    out
}

fn nib(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => 0,
    }
}

fn bytes6_to_hex12(b: &[u8; 6]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(12);
    for &x in b {
        s.push(HEX[(x >> 4) as usize] as char);
        s.push(HEX[(x & 0xf) as usize] as char);
    }
    s
}

/// Build Corpus Map entries in `doc_order` by streaming files from `corpus_dir`
/// one at a time (constant RAM, safe for 766 MB+ corpora like corpus-v2!).
pub fn build_corpus_map_entries_streaming(
    corpus_dir: &std::path::Path,
    hashes: &[String],
    kinds: &[DocKind],
    doc_blocks: &[(u32, u16)],
    doc_order: &[usize],
) -> anyhow::Result<Vec<DocMapEntry>> {
    let hash_set: HashSet<String> = hashes.iter().cloned().collect();
    let mut in_counts: HashMap<String, u32> = HashMap::new();
    let mut out_counts = vec![0u32; hashes.len()];
    let mut titles = vec![String::new(); hashes.len()];
    let mut sizes = vec![0u32; hashes.len()];
    let mut all_sections: Vec<Vec<SectionMeta>> = vec![Vec::new(); hashes.len()];

    for i in 0..hashes.len() {
        let data = std::fs::read(corpus_dir.join(&hashes[i]))?;
        sizes[i] = data.len() as u32;
        let (out_l, refs) = scan_links_and_sha_refs(&data, &hash_set, &hashes[i]);
        out_counts[i] = out_l;
        for r in refs {
            *in_counts.entry(r).or_insert(0) += 1;
        }
        titles[i] = extract_title(&data, kinds[i]);
        all_sections[i] = extract_sections(&data, kinds[i]);
    }

    let mut entries = Vec::with_capacity(hashes.len());
    for &i in doc_order {
        let (first_blk, blk_cnt) = doc_blocks[i];
        let in_l = *in_counts.get(&hashes[i]).unwrap_or(&0);
        entries.push(DocMapEntry {
            doc_id: i as u32,
            sha256_prefix: hex12_to_bytes6(&hashes[i]),
            kind: kinds[i],
            raw_size: sizes[i],
            first_block: first_blk,
            block_count: blk_cnt,
            out_links: out_counts[i],
            in_links: in_l,
            title: std::mem::take(&mut titles[i]),
            sections: std::mem::take(&mut all_sections[i]),
        });
    }
    Ok(entries)
}

/// Build Corpus Map entries in `doc_order` (similarity-chain order!).
pub fn build_corpus_map_entries(
    hashes: &[String],
    raw_docs: &[Vec<u8>],
    kinds: &[DocKind],
    doc_blocks: &[(u32, u16)],
    doc_order: &[usize],
) -> Vec<DocMapEntry> {
    let hash_set: HashSet<String> = hashes.iter().cloned().collect();
    let mut in_counts: HashMap<String, u32> = HashMap::new();
    let mut out_counts = vec![0u32; hashes.len()];

    for i in 0..hashes.len() {
        let (out_l, refs) = scan_links_and_sha_refs(&raw_docs[i], &hash_set, &hashes[i]);
        out_counts[i] = out_l;
        for r in refs {
            *in_counts.entry(r).or_insert(0) += 1;
        }
    }

    let mut entries = Vec::with_capacity(hashes.len());
    for &i in doc_order {
        let (first_blk, blk_cnt) = doc_blocks[i];
        let title = extract_title(&raw_docs[i], kinds[i]);
        let in_l = *in_counts.get(&hashes[i]).unwrap_or(&0);
        let sections = extract_sections(&raw_docs[i], kinds[i]);
        entries.push(DocMapEntry {
            doc_id: i as u32,
            sha256_prefix: hex12_to_bytes6(&hashes[i]),
            kind: kinds[i],
            raw_size: raw_docs[i].len() as u32,
            first_block: first_blk,
            block_count: blk_cnt,
            out_links: out_counts[i],
            in_links: in_l,
            title,
            sections,
        });
    }
    entries
}

/// Render exact 1-line-per-doc and 1-line-per-section TSV view.
pub fn render_corpus_map_tsv(entries: &[DocMapEntry]) -> Vec<u8> {
    let mut text_buf = String::with_capacity(entries.len() * 1400);
    text_buf.push_str("# kind\taddr\thash12\ttype_or_lvl\tsize\tlinks_out\tlinks_in\ttitle\n");
    for d in entries {
        let hash12 = bytes6_to_hex12(&d.sha256_prefix);
        text_buf.push_str(&format!(
            "D\t{}:b{}+{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            d.doc_id,
            d.first_block,
            d.block_count,
            hash12,
            d.kind.as_str(),
            d.raw_size,
            d.out_links,
            d.in_links,
            d.title
        ));
        for (si, sec) in d.sections.iter().enumerate() {
            text_buf.push_str(&format!(
                "S\t{}.{}:@{}\t{}\th{}\t{}\t{}\t0\t{}\n",
                d.doc_id, si, sec.offset, hash12, sec.level, sec.len, sec.out_links, sec.title
            ));
        }
    }
    text_buf.into_bytes()
}

/// Compact deduplicated columnar serialization of the Corpus Map:
/// - Deduplicates ALL document titles and section headings into a single string pool
///   (across versions, 94K section headings collapse to ~20K unique strings!).
/// - Stores doc/section metadata columnarly in similarity order (and reuses 6-byte binary
///   hash prefixes once per doc instead of repeating 12 ASCII hex chars 94,111 times!).
/// - Reconstructs the EXACT `render_corpus_map_tsv` output without touching any text blocks!
pub fn serialize_compact_corpus_map<'a>(entries: &'a [DocMapEntry]) -> Vec<u8> {
    let mut str_pool: Vec<&'a str> = Vec::new();
    let mut str_map: HashMap<&'a str, u32> = HashMap::new();
    let mut intern = |s: &'a str| -> u32 {
        if let Some(&id) = str_map.get(s) {
            return id;
        }
        let id = str_pool.len() as u32;
        str_pool.push(s);
        str_map.insert(s, id);
        id
    };

    let mut doc_title_ids = Vec::with_capacity(entries.len());
    let mut sec_title_ids = Vec::new();
    let mut sec_levels = Vec::new();
    let mut sec_lens = Vec::new();
    let mut sec_delta_offs = Vec::new();
    let mut sec_links = Vec::new();

    for d in entries {
        doc_title_ids.push(intern(&d.title));
        let mut prev_end = 0u32;
        for s in &d.sections {
            sec_title_ids.push(intern(&s.title));
            sec_levels.push(s.level);
            // Delta from previous section end (almost always 0!)
            sec_delta_offs.push(s.offset.saturating_sub(prev_end));
            sec_lens.push(s.len);
            sec_links.push(s.out_links);
            prev_end = s.offset + s.len;
        }
    }

    let mut out = Vec::with_capacity(entries.len() * 64 + str_pool.len() * 32);
    encode_varint(entries.len() as u32, &mut out);
    encode_varint(str_pool.len() as u32, &mut out);

    // String pool (newline-separated UTF-8 — titles have \n stripped)
    let mut pool_bytes = Vec::new();
    for s in &str_pool {
        pool_bytes.extend_from_slice(s.as_bytes());
        pool_bytes.push(b'\n');
    }
    encode_varint(pool_bytes.len() as u32, &mut out);
    out.extend_from_slice(&pool_bytes);

    // Columnar doc fields
    for d in entries {
        encode_varint(d.doc_id, &mut out);
    }
    for d in entries {
        out.extend_from_slice(&d.sha256_prefix);
    }
    for d in entries {
        out.push(d.kind as u8);
    }
    for d in entries {
        encode_varint(d.raw_size, &mut out);
    }
    for d in entries {
        encode_varint(d.first_block, &mut out);
    }
    for d in entries {
        encode_varint(d.block_count as u32, &mut out);
    }
    for d in entries {
        encode_varint(d.out_links, &mut out);
    }
    for d in entries {
        encode_varint(d.in_links, &mut out);
    }
    for &tid in &doc_title_ids {
        encode_varint(tid, &mut out);
    }
    for d in entries {
        encode_varint(d.sections.len() as u32, &mut out);
    }

    // Columnar section fields (zigzag delta on title IDs since consecutive versions share exact section sequences!)
    let mut prev_tid = 0i64;
    for &tid in &sec_title_ids {
        let delta = (tid as i64) - prev_tid;
        let zz = ((delta << 1) ^ (delta >> 63)) as u32;
        encode_varint(zz, &mut out);
        prev_tid = tid as i64;
    }
    out.extend_from_slice(&sec_levels);
    for &v in &sec_delta_offs {
        encode_varint(v, &mut out);
    }
    for &v in &sec_lens {
        encode_varint(v, &mut out);
    }
    for &v in &sec_links {
        encode_varint(v, &mut out);
    }
    out
}

pub fn deserialize_compact_corpus_map(data: &[u8]) -> Result<Vec<DocMapEntry>> {
    let mut pos = 0usize;
    let n_docs = decode_varint(data, &mut pos) as usize;
    let n_strs = decode_varint(data, &mut pos) as usize;
    let pool_len = decode_varint(data, &mut pos) as usize;
    let pool_str = std::str::from_utf8(&data[pos..pos + pool_len])?;
    pos += pool_len;
    let mut str_pool: Vec<&str> = Vec::with_capacity(n_strs);
    for line in pool_str.split('\n').take(n_strs) {
        str_pool.push(line);
    }

    let mut doc_ids = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        doc_ids.push(decode_varint(data, &mut pos));
    }
    let mut prefixes = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        let mut p = [0u8; 6];
        p.copy_from_slice(&data[pos..pos + 6]);
        pos += 6;
        prefixes.push(p);
    }
    let mut kinds = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        kinds.push(DocKind::from_u8(data[pos]));
        pos += 1;
    }
    let mut raw_sizes = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        raw_sizes.push(decode_varint(data, &mut pos));
    }
    let mut first_blocks = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        first_blocks.push(decode_varint(data, &mut pos));
    }
    let mut block_counts = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        block_counts.push(decode_varint(data, &mut pos) as u16);
    }
    let mut out_links = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        out_links.push(decode_varint(data, &mut pos));
    }
    let mut in_links = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        in_links.push(decode_varint(data, &mut pos));
    }
    let mut doc_tids = Vec::with_capacity(n_docs);
    for _ in 0..n_docs {
        doc_tids.push(decode_varint(data, &mut pos) as usize);
    }
    let mut sec_counts = Vec::with_capacity(n_docs);
    let mut total_secs = 0usize;
    for _ in 0..n_docs {
        let c = decode_varint(data, &mut pos) as usize;
        total_secs += c;
        sec_counts.push(c);
    }

    let mut sec_tids = Vec::with_capacity(total_secs);
    let mut prev_tid = 0i64;
    for _ in 0..total_secs {
        let zz = decode_varint(data, &mut pos);
        let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
        prev_tid += delta;
        sec_tids.push(prev_tid as usize);
    }
    let sec_levels = &data[pos..pos + total_secs];
    pos += total_secs;
    let mut sec_doffs = Vec::with_capacity(total_secs);
    for _ in 0..total_secs {
        sec_doffs.push(decode_varint(data, &mut pos));
    }
    let mut sec_lens = Vec::with_capacity(total_secs);
    for _ in 0..total_secs {
        sec_lens.push(decode_varint(data, &mut pos));
    }
    let mut sec_links = Vec::with_capacity(total_secs);
    for _ in 0..total_secs {
        sec_links.push(decode_varint(data, &mut pos));
    }

    let mut entries = Vec::with_capacity(n_docs);
    let mut si = 0usize;
    for i in 0..n_docs {
        let cnt = sec_counts[i];
        let mut secs = Vec::with_capacity(cnt);
        let mut prev_end = 0u32;
        for _ in 0..cnt {
            let off = prev_end + sec_doffs[si];
            let len = sec_lens[si];
            secs.push(SectionMeta {
                level: sec_levels[si],
                offset: off,
                len,
                out_links: sec_links[si],
                title: str_pool[sec_tids[si]].to_string(),
            });
            prev_end = off + len;
            si += 1;
        }
        entries.push(DocMapEntry {
            doc_id: doc_ids[i],
            sha256_prefix: prefixes[i],
            kind: kinds[i],
            raw_size: raw_sizes[i],
            first_block: first_blocks[i],
            block_count: block_counts[i],
            out_links: out_links[i],
            in_links: in_links[i],
            title: str_pool[doc_tids[i]].to_string(),
            sections: secs,
        });
    }
    Ok(entries)
}
