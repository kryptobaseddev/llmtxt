//! Pluggable stage `chunk/1`: structural chunking, global exact deduplication,
//! deterministic SimHash-TSP similarity ordering, and external chunk borrowing.

use blake2::digest::consts::U16;
use blake2::{Blake2b, Digest};
use std::collections::{BTreeMap, HashMap};

type Blake2b128 = Blake2b<U16>;

/// Coarse document kind used for structural splitting and block-order grouping.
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
    /// Classify raw bytes into a structural kind (pure, deterministic).
    pub fn classify(data: &[u8]) -> Self {
        let trimmed = trim_leading_ws(data);
        if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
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

/// Split `data` into contiguous slices whose concatenation reproduces `data` bit-for-bit.
pub fn split_structural(data: &[u8], kind: DocKind) -> Vec<&[u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    if data.len() <= 1024 {
        return vec![data];
    }
    match kind {
        DocKind::Json => split_json_bytes(data, 4096),
        DocKind::Md | DocKind::MdFm => split_markdown_bytes(data, 4096),
        DocKind::Html | DocKind::Other => split_lines_bytes(data, 4096),
    }
}

fn split_json_bytes(data: &[u8], max_chunk: usize) -> Vec<&[u8]> {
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
    let mut final_out = Vec::with_capacity(out.len());
    for slice in out {
        if slice.len() > 32_768 {
            split_oversized_json(slice, 8192, &mut final_out);
        } else {
            final_out.push(slice);
        }
    }
    final_out
}

fn split_oversized_json<'a>(data: &'a [u8], target: usize, out: &mut Vec<&'a [u8]>) {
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

fn split_markdown_bytes(data: &[u8], max_chunk: usize) -> Vec<&[u8]> {
    let mut sections = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        if let Some(rel) = memchr::memchr(b'\n', &data[i..]) {
            let next = i + rel + 1;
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

fn split_lines_bytes(data: &[u8], max_chunk: usize) -> Vec<&[u8]> {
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
        let rem = &data[start..];
        if rem.len() > 16_384 {
            for c in rem.chunks(8192) {
                out.push(c);
            }
        } else {
            out.push(rem);
        }
    }
}

/// 128-bit BLAKE2b hash for chunk interning (always paired with exact byte equality).
#[inline]
pub fn hash128(data: &[u8]) -> [u8; 16] {
    let mut h = Blake2b128::new();
    h.update(data);
    let res = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&res);
    out
}

/// Deterministic 64-bit 4-gram SimHash fingerprint for similarity-chain document ordering.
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
    let stride = (data.len() / 8192).max(1);
    let mut i = 0usize;
    while i + 4 <= data.len() {
        let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as u64;
        let mut h = w.wrapping_mul(0x9e3779b97f4a7c15);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58476d1ce4e5b9);
        h ^= h >> 27;
        for (bit, slot) in acc.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *slot += 1;
            } else {
                *slot -= 1;
            }
        }
        i += stride;
    }
    let mut sig = 0u64;
    for (bit, &val) in acc.iter().enumerate() {
        if val >= 0 {
            sig |= 1u64 << bit;
        }
    }
    sig
}

/// Deterministic greedy nearest-neighbor ordering within each [`DocKind`] using SimHash
/// Hamming distance, size affinity, and SHA-256 tie-breaking.
pub fn order_by_similarity(
    kinds: &[DocKind],
    sizes: &[usize],
    simhashes: &[u64],
    shas: &[[u8; 32]],
) -> Vec<usize> {
    let n = kinds.len();
    let mut by_kind: BTreeMap<DocKind, Vec<usize>> = BTreeMap::new();
    for (i, &kind) in kinds.iter().enumerate() {
        by_kind.entry(kind).or_default().push(i);
    }

    let mut order = Vec::with_capacity(n);
    for (_kind, mut group) in by_kind {
        // Canonical initial sort: size DESC, then SHA-256 ASC (100% insertion-order independent!)
        group.sort_by(|&a, &b| sizes[b].cmp(&sizes[a]).then_with(|| shas[a].cmp(&shas[b])));
        if group.len() <= 2 {
            order.extend(group);
            continue;
        }
        let m = group.len();
        // For large groups, exact O(M^2) greedy TSP is prohibitive; sort deterministically by
        // (SimHash, size DESC, SHA-256 ASC) so ordering stays O(M log M) and insertion-order independent.
        if m > 2048 {
            group.sort_unstable_by(|&a, &b| {
                simhashes[a]
                    .cmp(&simhashes[b])
                    .then_with(|| sizes[b].cmp(&sizes[a]))
                    .then_with(|| shas[a].cmp(&shas[b]))
            });
            order.extend(group);
            continue;
        }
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

/// Exact deduplication table for local chunks.
#[derive(Debug, Default)]
pub struct ChunkDedup {
    pub chunks: Vec<Vec<u8>>,
    map: HashMap<[u8; 16], Vec<u32>>,
}

impl ChunkDedup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Intern `slice`, returning its sequential chunk ordinal (exact byte equality checked).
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
}

/// Reference to either a local stored chunk or a borrowed byte slice from an external object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkRef {
    /// Local deduplicated chunk ordinal.
    Local(u32),
    /// Zero-byte-cost slice borrowed from external object `ext_obj_idx` at `[offset..offset+len)`.
    BorrowedExternal {
        ext_obj_idx: u32,
        offset: u32,
        len: u32,
    },
}

/// Borrow index built over external objects' bytes at pack time (`chunk/1` external borrowing).
#[derive(Debug, Default)]
pub struct ExternalBorrowIndex<'a> {
    blobs: Vec<&'a [u8]>,
    map: HashMap<[u8; 16], Vec<(u32, u32, u32)>>,
}

impl<'a> ExternalBorrowIndex<'a> {
    /// Index structural and line-level slices (`>= 32` B structural, `>= 64` B line) of external objects.
    pub fn build(external_blobs: Vec<&'a [u8]>, kinds: &[DocKind]) -> Self {
        let mut map: HashMap<[u8; 16], Vec<(u32, u32, u32)>> = HashMap::new();
        for (ext_idx, (&blob, &kind)) in external_blobs.iter().zip(kinds.iter()).enumerate() {
            let mut off = 0usize;
            for s in split_structural(blob, kind) {
                if s.len() >= 32 {
                    map.entry(hash128(s)).or_default().push((
                        ext_idx as u32,
                        off as u32,
                        s.len() as u32,
                    ));
                }
                off += s.len();
            }
            let mut p_off = 0usize;
            for line in blob.split(|&b| b == b'\n') {
                let llen = line.len() + usize::from(p_off + line.len() < blob.len());
                let slice = &blob[p_off..p_off + llen];
                if slice.len() >= 64 {
                    let entry = map.entry(hash128(slice)).or_default();
                    if entry.is_empty() {
                        entry.push((ext_idx as u32, p_off as u32, slice.len() as u32));
                    }
                }
                p_off += llen;
            }
        }
        Self {
            blobs: external_blobs,
            map,
        }
    }

    /// Look up an exact byte-identical slice in an external object.
    pub fn find(&self, slice: &[u8]) -> Option<(u32, u32, u32)> {
        if slice.len() < 32 {
            return None;
        }
        let cands = self.map.get(&hash128(slice))?;
        for &(ei, off, len) in cands {
            if len as usize == slice.len()
                && &self.blobs[ei as usize][off as usize..(off + len) as usize] == slice
            {
                return Some((ei, off, len));
            }
        }
        None
    }
}
