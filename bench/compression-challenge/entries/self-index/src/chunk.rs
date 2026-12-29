//! Content-aware structural chunking, exact deduplication, and
//! similarity-chain ordering for the deduplicated chunk graph.

use blake2::{Blake2b, Digest};
use blake2::digest::consts::U16;
use std::collections::HashMap;

type Blake2b128 = Blake2b<U16>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum DocKind {
    Json = 0,
    Md = 1,
    MdFm = 2,
    Html = 3,
    Other = 4,
}

impl DocKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DocKind::Json => "json",
            DocKind::Md => "md",
            DocKind::MdFm => "md_fm",
            DocKind::Html => "html",
            DocKind::Other => "other",
        }
    }
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => DocKind::Json,
            1 => DocKind::Md,
            2 => DocKind::MdFm,
            3 => DocKind::Html,
            _ => DocKind::Other,
        }
    }
}

pub fn classify_bytes(data: &[u8]) -> DocKind {
    let trimmed = trim_leading_ws(data);
    if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
        // Quick structural check: ends with } or ] after trailing ws
        let t_end = trim_trailing_ws(trimmed);
        if (trimmed[0] == b'{' && t_end.ends_with(b"}"))
            || (trimmed[0] == b'[' && t_end.ends_with(b"]"))
        {
            return DocKind::Json;
        }
    }
    if data.starts_with(b"---\n") || data.starts_with(b"---\r\n") {
        return DocKind::MdFm;
    }
    if trimmed.starts_with(b"<!DOCTYPE")
        || trimmed.starts_with(b"<!doctype")
        || trimmed.starts_with(b"<html")
        || trimmed.starts_with(b"<HTML")
    {
        return DocKind::Html;
    }
    if data.starts_with(b"#") || memchr::memmem::find(data, b"\n#").is_some() {
        return DocKind::Md;
    }
    DocKind::Other
}

fn trim_leading_ws(b: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    &b[i..]
}

fn trim_trailing_ws(b: &[u8]) -> &[u8] {
    let mut i = b.len();
    while i > 0 && b[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    &b[..i]
}

/// Split raw bytes into contiguous slices whose concatenation equals `data` bit-for-bit.
pub fn split_structural<'a>(data: &'a [u8], kind: DocKind) -> Vec<&'a [u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    let fine = std::env::var_os("SELF_INDEX_FINE_CHUNK").is_some();
    if data.len() <= if fine { 256 } else { 1024 } {
        return vec![data];
    }
    match kind {
        DocKind::Json => split_json_bytes(data, 4096),
        DocKind::Md | DocKind::MdFm => {
            if fine {
                split_markdown_bytes(data, 512)
            } else {
                split_markdown_bytes(data, 4096)
            }
        }
        DocKind::Html | DocKind::Other => split_lines_bytes(data, if fine { 1024 } else { 4096 }),
    }
}

/// Exact byte-range JSON splitter: splits after commas at depth 1 (and depth 2 for
/// large entries > `max_chunk`). Never parses or re-serializes -> 100% bit-exact.
fn split_json_bytes<'a>(data: &'a [u8], max_chunk: usize) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;

    for (i, &b) in data.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b',' => {
                let split_here = depth == 1 || (depth == 2 && (i + 1 - start) >= max_chunk);
                if split_here && (i + 1 - start) >= 128 {
                    out.push(&data[start..i + 1]);
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    // Further split any oversized slice (> 32 KiB) at depth-3 or fixed boundaries
    let mut final_out = Vec::with_capacity(out.len());
    for slice in out {
        if slice.len() > 32768 {
            split_oversized_json_or_lines(slice, 8192, &mut final_out);
        } else {
            final_out.push(slice);
        }
    }
    final_out
}

fn split_oversized_json_or_lines<'a>(data: &'a [u8], target: usize, out: &mut Vec<&'a [u8]>) {
    let mut start = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in data.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        if b == b'"' {
            in_str = true;
        } else if (b == b',' || b == b'\n') && (i + 1 - start) >= target {
            out.push(&data[start..i + 1]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
}

/// Split Markdown at heading boundaries (`\n#{1,6} `), then subdivide large sections
/// on blank lines (`\n\n`) and newlines (`\n`) so small edits stay localized.
fn split_markdown_bytes<'a>(data: &'a [u8], max_chunk: usize) -> Vec<&'a [u8]> {
    let mut sections = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        if let Some(rel) = memchr::memchr(b'\n', &data[i..]) {
            let nl = i + rel;
            let next = nl + 1;
            if next < data.len() && is_heading_start(&data[next..]) && next > start {
                sections.push(&data[start..next]);
                start = next;
            }
            i = next;
        } else {
            break;
        }
    }
    if start < data.len() {
        sections.push(&data[start..]);
    }

    let mut out = Vec::with_capacity(sections.len());
    for sec in sections {
        if sec.len() <= max_chunk {
            out.push(sec);
        } else {
            split_paragraphs_and_lines(sec, max_chunk, &mut out);
        }
    }
    out
}

#[inline]
fn is_heading_start(s: &[u8]) -> bool {
    let mut hashes = 0usize;
    while hashes < s.len() && hashes < 6 && s[hashes] == b'#' {
        hashes += 1;
    }
    hashes >= 1 && hashes < s.len() && (s[hashes] == b' ' || s[hashes] == b'\t')
}

fn split_paragraphs_and_lines<'a>(data: &'a [u8], max_chunk: usize, out: &mut Vec<&'a [u8]>) {
    let mut start = 0usize;
    let mut i = 0usize;
    let finder = memchr::memmem::Finder::new(b"\n\n");
    while i < data.len() {
        if let Some(rel) = finder.find(&data[i..]) {
            let split_at = i + rel + 2;
            if split_at - start >= 512 {
                let part = &data[start..split_at];
                if part.len() > max_chunk {
                    split_lines_into(part, max_chunk, out);
                } else {
                    out.push(part);
                }
                start = split_at;
            }
            i = split_at;
        } else {
            break;
        }
    }
    if start < data.len() {
        let part = &data[start..];
        if part.len() > max_chunk {
            split_lines_into(part, max_chunk, out);
        } else {
            out.push(part);
        }
    }
}

fn split_lines_bytes<'a>(data: &'a [u8], max_chunk: usize) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    split_paragraphs_and_lines(data, max_chunk, &mut out);
    out
}

fn split_lines_into<'a>(data: &'a [u8], max_chunk: usize, out: &mut Vec<&'a [u8]>) {
    let mut start = 0usize;
    let mut i = 0usize;
    let min_split = max_chunk / 2;
    while i < data.len() {
        if let Some(rel) = memchr::memchr(b'\n', &data[i..]) {
            let split_at = i + rel + 1;
            if split_at - start >= min_split {
                out.push(&data[start..split_at]);
                start = split_at;
            }
            i = split_at;
        } else {
            break;
        }
    }
    if start < data.len() {
        // Guard against single giant line > 16 KiB
        let rem = &data[start..];
        if rem.len() > 16384 {
            for c in rem.chunks(8192) {
                out.push(c);
            }
        } else {
            out.push(rem);
        }
    }
}

/// Hash a slice to 128-bit BLAKE2b digest.
#[inline]
pub fn hash128(data: &[u8]) -> [u8; 16] {
    let mut h = Blake2b128::new();
    h.update(data);
    let res = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&res);
    out
}

/// Compute a 64-bit SimHash signature over 4-byte shingles (sampled for speed on large docs).
pub fn simhash64(data: &[u8]) -> u64 {
    let mut acc = [0i32; 64];
    if data.len() < 4 {
        let mut h = 0xcbf29ce484222325u64;
        for &b in data {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        return h;
    }
    // Sample stride so huge files stay fast while keeping structural fingerprint
    let stride = (data.len() / 8192).max(1);
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as u64;
        let mut h = w.wrapping_mul(0x9e3779b97f4a7c15);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58476d1ce4e5b9);
        h ^= h >> 27;
        for bit in 0..64 {
            if (h >> bit) & 1 == 1 {
                acc[bit] += 1;
            } else {
                acc[bit] -= 1;
            }
        }
        i += stride;
    }
    let mut sig = 0u64;
    for bit in 0..64 {
        if acc[bit] >= 0 {
            sig |= 1u64 << bit;
        }
    }
    sig
}

/// Greedy nearest-neighbor TSP ordering within each `DocKind` using SimHash Hamming distance
/// + size affinity, so versions and sibling documents are placed strictly adjacent.
pub fn order_documents_by_similarity(
    kinds: &[DocKind],
    sizes: &[usize],
    simhashes: &[u64],
) -> Vec<usize> {
    let n = kinds.len();
    let mut by_kind: HashMap<DocKind, Vec<usize>> = HashMap::new();
    for i in 0..n {
        by_kind.entry(kinds[i]).or_default().push(i);
    }

    let mut order = Vec::with_capacity(n);
    for kind in [
        DocKind::Json,
        DocKind::Md,
        DocKind::MdFm,
        DocKind::Html,
        DocKind::Other,
    ] {
        let Some(mut group) = by_kind.remove(&kind) else {
            continue;
        };
        if group.len() <= 2 {
            order.extend(group);
            continue;
        }
        // Sort by descending size to pick largest anchor first
        group.sort_by(|&a, &b| sizes[b].cmp(&sizes[a]));
        let m = group.len();
        let mut used = vec![false; m];
        let mut cur = 0usize;
        used[cur] = true;
        order.push(group[cur]);

        for _ in 1..m {
            let cur_doc = group[cur];
            let cur_sh = simhashes[cur_doc];
            let cur_sz = sizes[cur_doc] as i64;
            let mut best_j = usize::MAX;
            let mut best_score = u32::MAX;
            for j in 0..m {
                if used[j] {
                    continue;
                }
                let dj = group[j];
                let hd = (cur_sh ^ simhashes[dj]).count_ones();
                // Tie-break by relative size similarity (0..7 penalty)
                let sz_diff = (cur_sz - sizes[dj] as i64).unsigned_abs();
                let sz_max = (cur_sz.max(sizes[dj] as i64) as u64).max(1);
                let sz_pen = ((sz_diff * 8) / sz_max).min(7) as u32;
                let score = (hd << 3) | sz_pen;
                if score < best_score {
                    best_score = score;
                    best_j = j;
                    if score == 0 {
                        break;
                    }
                }
            }
            used[best_j] = true;
            cur = best_j;
            order.push(group[cur]);
        }
    }
    order
}

/// Deduplication table mapping unique byte slices -> sequential chunk IDs.
pub struct ChunkDedup {
    pub chunks: Vec<Vec<u8>>,
    map: HashMap<[u8; 16], Vec<u32>>,
}

impl ChunkDedup {
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            map: HashMap::new(),
        }
    }

    pub fn intern(&mut self, slice: &[u8]) -> u32 {
        let h = hash128(slice);
        if let Some(ids) = self.map.get(&h) {
            for &id in ids {
                if self.chunks[id as usize].as_slice() == slice {
                    return id;
                }
            }
        }
        let id = self.chunks.len() as u32;
        self.chunks.push(slice.to_vec());
        self.map.entry(h).or_default().push(id);
        id
    }

    pub fn total_unique_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.len()).sum()
    }
}
