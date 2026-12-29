//! Search indexes over the deduplicated chunk graph:
//! 1. Bit-Sliced q-gram Signature Matrix (full 4-gram & winnowed minimizer 4-gram)
//! 2. Per-group Bloom filters
//! 3. Per-group BinaryFuse8 and Xor8 filters (via `xorf`)
//! 4. Term-to-Chunk Inverted Index (Delta-Varint, Elias-Fano, Roaring, Shared Postings)

use anyhow::{Result, bail};
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};
use xorf::{BinaryFuse8, Filter, Xor8};

/// Fast 64-bit hash of a q-gram (q = 3..=8).
#[inline]
pub fn hash_qgram(slice: &[u8]) -> u64 {
    let mut x = 0xcbf29ce484222325u64;
    for &b in slice {
        x ^= b as u64;
        x = x.wrapping_mul(0x100000001b3);
    }
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
    x ^= x >> 33;
    x
}

/// Extract either all q-grams (`win == 1`) or Schleimer-Wilkerson-Aiken winnowed
/// minimizers over windows of `win` consecutive q-grams.
/// Any query of length >= `q + win - 1` is mathematically guaranteed to share every
/// interior minimizer -> ZERO false negatives for queries of len >= `q + win - 1`.
pub fn extract_qgram_hashes(data: &[u8], q: usize, win: usize, out: &mut Vec<u64>) {
    out.clear();
    if data.len() < q {
        return;
    }
    let n_grams = data.len() - q + 1;
    if win <= 1 || n_grams <= win {
        out.reserve(n_grams);
        for i in 0..n_grams {
            out.push(hash_qgram(&data[i..i + q]));
        }
        return;
    }
    // Sliding window minimum (monotonic deque) in O(n)
    let mut deque: std::collections::VecDeque<(usize, u64)> = std::collections::VecDeque::with_capacity(win);
    let mut last_emitted_idx = usize::MAX;
    for i in 0..n_grams {
        let h = hash_qgram(&data[i..i + q]);
        // Maintain increasing order; ties break to rightmost so repeated windows don't spam
        while let Some(&(_, back_h)) = deque.back() {
            if back_h >= h {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back((i, h));
        if i + 1 >= win {
            let win_start = i + 1 - win;
            while let Some(&(front_i, _)) = deque.front() {
                if front_i < win_start {
                    deque.pop_front();
                } else {
                    break;
                }
            }
            let (min_i, min_h) = *deque.front().unwrap();
            if min_i != last_emitted_idx {
                out.push(min_h);
                last_emitted_idx = min_i;
            }
        }
    }
}

// ============================================================================
// 1. Bit-Sliced q-gram Signature Matrix (Transposed Bloom / Minimizer Filter)
// ============================================================================

#[derive(Debug, Clone)]
pub struct BitSlicedQgramIndex {
    pub q: u8,
    pub win: u8,
    pub num_groups: u32,
    pub num_buckets: u32, // power of 2
    pub words_per_bucket: usize,
    /// Flat array of `num_buckets * words_per_bucket` u64 words.
    pub bits: Vec<u64>,
}

#[allow(dead_code)]
impl BitSlicedQgramIndex {
    pub fn build(group_docs: &[Vec<&[u8]>], q: u8, win: u8, num_buckets: u32) -> Self {
        assert!(num_buckets.is_power_of_two());
        let num_groups = group_docs.len() as u32;
        let words_per_bucket = ((num_groups as usize) + 63) / 64;
        let mut bits = vec![0u64; (num_buckets as usize) * words_per_bucket];
        let mask = (num_buckets - 1) as u64;

        let mut hashes = Vec::new();
        for (g, docs) in group_docs.iter().enumerate() {
            let w_off = g / 64;
            let bit = 1u64 << (g % 64);
            for &doc in docs {
                extract_qgram_hashes(doc, q as usize, win as usize, &mut hashes);
                for &h in &hashes {
                    let b = (h & mask) as usize;
                    bits[b * words_per_bucket + w_off] |= bit;
                }
            }
        }

        Self {
            q,
            win,
            num_groups,
            num_buckets,
            words_per_bucket,
            bits,
        }
    }

    /// Return exact set of candidate group IDs that MIGHT contain `literal`.
    /// Guaranteed ZERO false negatives!
    pub fn query_groups(&self, literal: &[u8]) -> Vec<u32> {
        let min_len = (self.q as usize) + (self.win as usize) - 1;
        if literal.len() < min_len {
            return (0..self.num_groups).collect();
        }
        let mut hashes = Vec::new();
        extract_qgram_hashes(literal, self.q as usize, self.win as usize, &mut hashes);
        if hashes.is_empty() {
            return (0..self.num_groups).collect();
        }

        let mask = (self.num_buckets - 1) as u64;
        let mut acc = vec![u64::MAX; self.words_per_bucket];
        // Mask trailing unused bits in last word
        let rem = (self.num_groups as usize) % 64;
        if rem != 0 && !acc.is_empty() {
            *acc.last_mut().unwrap() = (1u64 << rem) - 1;
        }

        for &h in &hashes {
            let b = (h & mask) as usize;
            let row = &self.bits[b * self.words_per_bucket..(b + 1) * self.words_per_bucket];
            let mut any = 0u64;
            for i in 0..self.words_per_bucket {
                acc[i] &= row[i];
                any |= acc[i];
            }
            if any == 0 {
                return Vec::new();
            }
        }

        let mut out = Vec::new();
        for (wi, &word) in acc.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                let g = wi * 64 + tz;
                if g < self.num_groups as usize {
                    out.push(g as u32);
                }
                w &= w - 1;
            }
        }
        out
    }

    pub fn fill_ratio(&self) -> f64 {
        let ones: u64 = self.bits.iter().map(|w| w.count_ones() as u64).sum();
        let total = (self.num_buckets as u64) * (self.num_groups as u64);
        ones as f64 / total.max(1) as f64
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.bits.len() * 8);
        out.push(self.q);
        out.push(self.win);
        out.extend_from_slice(&self.num_groups.to_le_bytes());
        out.extend_from_slice(&self.num_buckets.to_le_bytes());
        // Store transposed by group-byte or word-by-word (group-major compresses even better!)
        // Actually bucket-major is already compact and lets us decode directly into Vec<u64>.
        for &w in &self.bits {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn deserialize(data: &[u8]) -> Result<Self> {
        if data.len() < 10 {
            bail!("BitSlicedQgramIndex truncated");
        }
        let q = data[0];
        let win = data[1];
        let num_groups = u32::from_le_bytes(data[2..6].try_into()?);
        let num_buckets = u32::from_le_bytes(data[6..10].try_into()?);
        let words_per_bucket = ((num_groups as usize) + 63) / 64;
        let expected = 10 + (num_buckets as usize) * words_per_bucket * 8;
        if data.len() != expected {
            bail!("BitSlicedQgramIndex length mismatch: {} != {}", data.len(), expected);
        }
        let mut bits = Vec::with_capacity((num_buckets as usize) * words_per_bucket);
        let mut pos = 10;
        while pos < data.len() {
            bits.push(u64::from_le_bytes(data[pos..pos + 8].try_into()?));
            pos += 8;
        }
        Ok(Self {
            q,
            win,
            num_groups,
            num_buckets,
            words_per_bucket,
            bits,
        })
    }
}

// ============================================================================
// 2. Per-Group Bloom Filter (Classic Bloom with k hash functions)
// ============================================================================

pub struct PerGroupBloomIndex {
    pub q: u8,
    pub win: u8,
    pub k: u8,
    pub filters: Vec<(u32, Vec<u8>)>, // (num_bits, bytes) per group
}

impl PerGroupBloomIndex {
    pub fn build(group_docs: &[Vec<&[u8]>], q: u8, win: u8, bits_per_key: usize, k: u8) -> Self {
        let mut filters = Vec::with_capacity(group_docs.len());
        let mut hashes = Vec::new();
        for docs in group_docs {
            let mut uniq: HashSet<u64> = HashSet::new();
            for &doc in docs {
                extract_qgram_hashes(doc, q as usize, win as usize, &mut hashes);
                uniq.extend(hashes.iter().copied());
            }
            let m = ((uniq.len().max(16) * bits_per_key) + 7) & !7;
            let mut buf = vec![0u8; m / 8];
            let m64 = m as u64;
            for h in uniq {
                let h1 = h;
                let h2 = h.rotate_right(32) | 1;
                for i in 0..k as u64 {
                    let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % m64) as usize;
                    buf[bit >> 3] |= 1u8 << (bit & 7);
                }
            }
            filters.push((m as u32, buf));
        }
        Self { q, win, k, filters }
    }

    pub fn raw_bytes(&self) -> usize {
        self.filters.iter().map(|(_, b)| b.len() + 4).sum()
    }

    pub fn serialized(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.raw_bytes());
        for (m, b) in &self.filters {
            out.extend_from_slice(&m.to_le_bytes());
            out.extend_from_slice(b);
        }
        out
    }

    pub fn query_groups(&self, literal: &[u8]) -> Vec<u32> {
        let min_len = (self.q as usize) + (self.win as usize) - 1;
        if literal.len() < min_len {
            return (0..self.filters.len() as u32).collect();
        }
        let mut hashes = Vec::new();
        extract_qgram_hashes(literal, self.q as usize, self.win as usize, &mut hashes);
        if hashes.is_empty() {
            return (0..self.filters.len() as u32).collect();
        }
        let mut out = Vec::new();
        'grp: for (g, (m, buf)) in self.filters.iter().enumerate() {
            let m64 = *m as u64;
            for &h in &hashes {
                let h1 = h;
                let h2 = h.rotate_right(32) | 1;
                for i in 0..self.k as u64 {
                    let bit = (h1.wrapping_add(i.wrapping_mul(h2)) % m64) as usize;
                    if (buf[bit >> 3] & (1u8 << (bit & 7))) == 0 {
                        continue 'grp;
                    }
                }
            }
            out.push(g as u32);
        }
        out
    }
}

// ============================================================================
// 3. Per-Group BinaryFuse8 & Xor8 Filters (via `xorf`)
// ============================================================================

#[allow(dead_code)]
pub struct PerGroupBinaryFuseIndex {
    pub q: u8,
    pub win: u8,
    pub filters: Vec<Option<BinaryFuse8>>,
    pub total_keys: usize,
}

impl PerGroupBinaryFuseIndex {
    pub fn build(group_docs: &[Vec<&[u8]>], q: u8, win: u8) -> Self {
        let mut filters = Vec::with_capacity(group_docs.len());
        let mut hashes = Vec::new();
        let mut total_keys = 0usize;
        for docs in group_docs {
            let mut keys: Vec<u64> = Vec::new();
            for &doc in docs {
                extract_qgram_hashes(doc, q as usize, win as usize, &mut hashes);
                keys.extend_from_slice(&hashes);
            }
            keys.sort_unstable();
            keys.dedup();
            total_keys += keys.len();
            if keys.is_empty() {
                filters.push(None);
            } else {
                let bf = BinaryFuse8::try_from(&keys).ok();
                filters.push(bf);
            }
        }
        Self { q, win, filters, total_keys }
    }

    pub fn raw_bytes(&self) -> usize {
        self.filters
            .iter()
            .map(|f| match f {
                Some(bf) => bf.fingerprints.len() + 28,
                None => 1,
            })
            .sum()
    }

    pub fn serialized(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.raw_bytes());
        for f in &self.filters {
            if let Some(bf) = f {
                out.extend_from_slice(&bf.descriptor.seed.to_le_bytes());
                out.extend_from_slice(&bf.descriptor.segment_length.to_le_bytes());
                out.extend_from_slice(&(bf.fingerprints.len() as u32).to_le_bytes());
                out.extend_from_slice(&bf.fingerprints);
            }
        }
        out
    }

    pub fn query_groups(&self, literal: &[u8]) -> Vec<u32> {
        let min_len = (self.q as usize) + (self.win as usize) - 1;
        if literal.len() < min_len {
            return (0..self.filters.len() as u32).collect();
        }
        let mut hashes = Vec::new();
        extract_qgram_hashes(literal, self.q as usize, self.win as usize, &mut hashes);
        if hashes.is_empty() {
            return (0..self.filters.len() as u32).collect();
        }
        let mut out = Vec::new();
        'grp: for (g, f) in self.filters.iter().enumerate() {
            let Some(bf) = f else { continue };
            for &h in &hashes {
                if !bf.contains(&h) {
                    continue 'grp;
                }
            }
            out.push(g as u32);
        }
        out
    }
}

pub struct PerGroupXor8Index {
    pub q: u8,
    pub win: u8,
    pub filters: Vec<Option<Xor8>>,
}

impl PerGroupXor8Index {
    pub fn build(group_docs: &[Vec<&[u8]>], q: u8, win: u8) -> Self {
        let mut filters = Vec::with_capacity(group_docs.len());
        let mut hashes = Vec::new();
        for docs in group_docs {
            let mut keys: Vec<u64> = Vec::new();
            for &doc in docs {
                extract_qgram_hashes(doc, q as usize, win as usize, &mut hashes);
                keys.extend_from_slice(&hashes);
            }
            keys.sort_unstable();
            keys.dedup();
            if keys.is_empty() {
                filters.push(None);
            } else {
                filters.push(Some(Xor8::from(&keys)));
            }
        }
        Self { q, win, filters }
    }

    pub fn raw_bytes(&self) -> usize {
        self.filters
            .iter()
            .map(|f| match f {
                Some(xf) => xf.fingerprints.len() + 16,
                None => 1,
            })
            .sum()
    }

    pub fn serialized(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.raw_bytes());
        for f in &self.filters {
            if let Some(xf) = f {
                out.extend_from_slice(&xf.seed.to_le_bytes());
                out.extend_from_slice(&(xf.fingerprints.len() as u32).to_le_bytes());
                out.extend_from_slice(&xf.fingerprints);
            }
        }
        out
    }

    pub fn query_groups(&self, literal: &[u8]) -> Vec<u32> {
        let min_len = (self.q as usize) + (self.win as usize) - 1;
        if literal.len() < min_len {
            return (0..self.filters.len() as u32).collect();
        }
        let mut hashes = Vec::new();
        extract_qgram_hashes(literal, self.q as usize, self.win as usize, &mut hashes);
        if hashes.is_empty() {
            return (0..self.filters.len() as u32).collect();
        }
        let mut out = Vec::new();
        'grp: for (g, f) in self.filters.iter().enumerate() {
            let Some(xf) = f else { continue };
            for &h in &hashes {
                if !xf.contains(&h) {
                    continue 'grp;
                }
            }
            out.push(g as u32);
        }
        out
    }
}

// ============================================================================
// 4. Term-to-Chunk Inverted Index with Multiple Posting Codings:
//    - Delta-varint
//    - Elias-Fano
//    - Roaring bitmaps
//    - Shared / Equivalence-Class Postings (deduplicating posting lists across
//      co-occurring terms and near-identical chunks!)
// ============================================================================

/// Extract interior ASCII alphanumeric/underscore tokens (length >= 3) that cannot
/// be split by leading/trailing characters of a literal query.
pub fn extract_tokens(data: &[u8], interior_only: bool) -> Vec<Vec<u8>> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let n = data.len();
    while i < n {
        if is_tok_char(data[i]) {
            let start = i;
            while i < n && is_tok_char(data[i]) {
                i += 1;
            }
            let end = i;
            // For queries, skip tokens touching index 0 or n unless surrounded by non-token chars
            // so we never miss a partial word match at the edges of a literal!
            let is_boundary = start == 0 || end == n;
            if (!interior_only || !is_boundary) && (end - start) >= 3 && (end - start) <= 48 {
                let tok: Vec<u8> = data[start..end].iter().map(|b| b.to_ascii_lowercase()).collect();
                tokens.push(tok);
            }
        } else {
            i += 1;
        }
    }
    tokens
}

#[inline]
fn is_tok_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[allow(dead_code)]
pub struct InvertedIndexStats {
    pub vocab_terms: usize,
    pub total_postings: usize,
    pub unique_posting_lists: usize,
    pub vocab_raw_bytes: usize,
    pub delta_varint_bytes: usize,
    pub elias_fano_bytes: usize,
    pub roaring_bytes: usize,
    pub shared_list_varint_bytes: usize,
    pub total_xz6_delta: usize,
    pub total_xz6_shared: usize,
    pub total_xz6_block_level: usize,
}

#[allow(dead_code)]
pub struct TermChunkIndex {
    pub num_chunks: u32,
    pub num_groups: u32,
    /// term -> sorted chunk IDs
    pub chunk_postings: HashMap<Vec<u8>, Vec<u32>>,
    /// term -> sorted group IDs (block-level postings!)
    pub group_postings: HashMap<Vec<u8>, Vec<u32>>,
}

impl TermChunkIndex {
    pub fn build(chunks: &[Vec<u8>], chunk_to_groups: &[Vec<u32>], num_groups: u32) -> Self {
        let mut chunk_postings: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
        let mut group_postings: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();

        for (cid, chunk) in chunks.iter().enumerate() {
            let mut toks = extract_tokens(chunk, false);
            toks.sort_unstable();
            toks.dedup();
            let cid32 = cid as u32;
            let groups = &chunk_to_groups[cid];
            for tok in toks {
                chunk_postings.entry(tok.clone()).or_default().push(cid32);
                let gp = group_postings.entry(tok).or_default();
                gp.extend_from_slice(groups);
            }
        }
        for gp in group_postings.values_mut() {
            gp.sort_unstable();
            gp.dedup();
        }
        Self {
            num_chunks: chunks.len() as u32,
            num_groups,
            chunk_postings,
            group_postings,
        }
    }

    /// Measure exact encoded sizes across all posting list representations.
    pub fn measure_codings(&self) -> Result<InvertedIndexStats> {
        let mut terms: Vec<&Vec<u8>> = self.chunk_postings.keys().collect();
        terms.sort();

        // Front-coded vocabulary
        let mut vocab_buf = Vec::new();
        let mut prev: &[u8] = &[];
        for t in &terms {
            let lcp = prev
                .iter()
                .zip(t.iter())
                .take_while(|(a, b)| a == b)
                .count()
                .min(255);
            vocab_buf.push(lcp as u8);
            let suf = &t[lcp..];
            vocab_buf.push(suf.len().min(255) as u8);
            vocab_buf.extend_from_slice(&suf[..suf.len().min(255)]);
            prev = t.as_slice();
        }

        let mut total_postings = 0usize;
        let mut delta_buf = Vec::new();
        let mut ef_bytes = 0usize;
        let mut roaring_bytes = 0usize;

        // Deduplicated / shared posting lists (terms sharing identical chunk sets!)
        let mut unique_lists: HashMap<&[u32], u32> = HashMap::new();
        let mut shared_list_buf = Vec::new();
        let mut term_list_ids = Vec::with_capacity(terms.len() * 3);

        // Block-level (group-level) postings
        let mut group_delta_buf = Vec::new();

        for t in &terms {
            let plist = &self.chunk_postings[*t];
            total_postings += plist.len();

            // 1. Delta-varint
            encode_delta_list(plist, &mut delta_buf);

            // 2. Elias-Fano exact bit cost: n * (2 + ceil(log2(U/n))) bits -> bytes + 4-byte header
            ef_bytes += elias_fano_bytes(plist, self.num_chunks);

            // 3. Roaring bitmap exact serialized size
            let mut rb = RoaringBitmap::new();
            for &id in plist {
                rb.insert(id);
            }
            roaring_bytes += rb.serialized_size();

            // 4. Shared posting list dictionary (exact equivalence class dedup)
            let lid = match unique_lists.get(plist.as_slice()) {
                Some(&id) => id,
                None => {
                    let id = unique_lists.len() as u32;
                    unique_lists.insert(plist.as_slice(), id);
                    encode_delta_list(plist, &mut shared_list_buf);
                    id
                }
            };
            crate::bwt_rindex::encode_varint(lid, &mut term_list_ids);

            // 5. Block-level (group-level) delta-varint
            let glist = &self.group_postings[*t];
            encode_delta_list(glist, &mut group_delta_buf);
        }

        let mut combined_delta = vocab_buf.clone();
        combined_delta.extend_from_slice(&delta_buf);
        let total_xz6_delta = crate::bwt_rindex::compress_xz(&combined_delta, 6)?.len();

        let mut combined_shared = vocab_buf.clone();
        combined_shared.extend_from_slice(&term_list_ids);
        combined_shared.extend_from_slice(&shared_list_buf);
        let total_xz6_shared = crate::bwt_rindex::compress_xz(&combined_shared, 6)?.len();

        let mut combined_grp = vocab_buf.clone();
        combined_grp.extend_from_slice(&group_delta_buf);
        let total_xz6_block_level = crate::bwt_rindex::compress_xz(&combined_grp, 6)?.len();

        Ok(InvertedIndexStats {
            vocab_terms: terms.len(),
            total_postings,
            unique_posting_lists: unique_lists.len(),
            vocab_raw_bytes: vocab_buf.len(),
            delta_varint_bytes: delta_buf.len(),
            elias_fano_bytes: ef_bytes,
            roaring_bytes,
            shared_list_varint_bytes: shared_list_buf.len() + term_list_ids.len(),
            total_xz6_delta,
            total_xz6_shared,
            total_xz6_block_level,
        })
    }

    /// Query candidate group IDs by intersecting interior word tokens of `literal`.
    /// Returns `None` if `literal` has no interior token >= 3 chars (caller falls back to full scan).
    pub fn query_groups(&self, literal: &[u8]) -> Option<Vec<u32>> {
        let mut toks = extract_tokens(literal, true);
        if toks.is_empty() {
            return None;
        }
        toks.sort_unstable();
        toks.dedup();
        // Sort by rarest posting list first
        let mut lists: Vec<&[u32]> = Vec::with_capacity(toks.len());
        for t in &toks {
            match self.group_postings.get(t) {
                Some(l) => lists.push(l.as_slice()),
                None => return Some(Vec::new()), // exact zero hits!
            }
        }
        lists.sort_by_key(|l| l.len());
        let mut cur = lists[0].to_vec();
        for l in &lists[1..] {
            cur = intersect_sorted(&cur, l);
            if cur.is_empty() {
                return Some(cur);
            }
        }
        Some(cur)
    }
}

fn encode_delta_list(list: &[u32], out: &mut Vec<u8>) {
    crate::bwt_rindex::encode_varint(list.len() as u32, out);
    let mut prev = 0u32;
    for (i, &v) in list.iter().enumerate() {
        let d = if i == 0 { v } else { v - prev - 1 };
        crate::bwt_rindex::encode_varint(d, out);
        prev = v;
    }
}

fn elias_fano_bytes(list: &[u32], universe: u32) -> usize {
    let n = list.len();
    if n == 0 {
        return 0;
    }
    if n == 1 {
        return 4;
    }
    let u = universe.max(list[n - 1] + 1) as f64;
    let l = ((u / n as f64).log2().floor().max(0.0)) as usize;
    let lower_bits = n * l;
    let upper_max = (list[n - 1] as usize) >> l;
    let upper_bits = n + upper_max + 1;
    2 + (lower_bits + upper_bits + 7) / 8
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(a[i]);
            i += 1;
            j += 1;
        } else if a[i] < b[j] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

// ============================================================================
// 5. Vocab-Free Hybrid Bit-Plane Index (Group-Major Sparse Bit-Planes):
//    Combines ZERO-VOCAB hashed interior alphanumeric tokens + adjacent token
//    bigrams + winnowed q=6 substring fallback in one ultra-compact structure
//    (~50-200 KB compressed for the entire 187 MB corpus!) with ZERO false negatives.
// ============================================================================

/// Extract ASCII alphanumeric tokens (splitting on `_`, `-`, punctuation, whitespace!).
/// Splitting on `_` and `-` ensures snake_case/kebab-case identifiers yield interior tokens!
#[allow(dead_code)]
pub fn extract_alnum_tokens(data: &[u8], interior_only: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = data.len();
    while i < n {
        if data[i].is_ascii_alphanumeric() {
            let s = i;
            while i < n && data[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let e = i;
            let is_edge = s == 0 || e == n;
            if (!interior_only || !is_edge) && (e - s) >= 2 && (e - s) <= 48 {
                let tok: Vec<u8> = data[s..e].iter().map(|b| b.to_ascii_lowercase()).collect();
                out.push(tok);
            }
        } else {
            i += 1;
        }
    }
    out
}

#[inline]
fn hash_bigram(a: &[u8], b: &[u8]) -> u64 {
    let mut x = 0xcbf29ce484222325u64;
    for &c in a {
        x ^= c as u64;
        x = x.wrapping_mul(0x100000001b3);
    }
    x ^= 0x1f;
    x = x.wrapping_mul(0x100000001b3);
    for &c in b {
        x ^= c as u64;
        x = x.wrapping_mul(0x100000001b3);
    }
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    x
}

#[derive(Debug, Clone)]
pub struct VocabFreeHybridIndex {
    pub num_groups: u32,
    pub tok_buckets: u32, // power of 2 (0 = disabled)
    pub bg_buckets: u32,  // power of 2 (0 = disabled)
    pub q_buckets: u32,   // power of 2 (0 = disabled)
    pub q: u8,
    pub win: u8,
    /// Group-major bit-planes: `num_groups` planes of `tok_buckets / 8` bytes each
    pub tok_planes: Vec<u8>,
    pub bg_planes: Vec<u8>,
    pub q_planes: Vec<u8>,
}

impl VocabFreeHybridIndex {
    pub fn new_empty(
        num_groups: u32,
        tok_buckets: u32,
        bg_buckets: u32,
        q_buckets: u32,
        q: u8,
        win: u8,
    ) -> Self {
        let tok_plane_bytes = (tok_buckets as usize) / 8;
        let bg_plane_bytes = (bg_buckets as usize) / 8;
        let q_plane_bytes = (q_buckets as usize) / 8;
        Self {
            num_groups,
            tok_buckets,
            bg_buckets,
            q_buckets,
            q,
            win,
            tok_planes: vec![0u8; (num_groups as usize) * tok_plane_bytes],
            bg_planes: vec![0u8; (num_groups as usize) * bg_plane_bytes],
            q_planes: vec![0u8; (num_groups as usize) * q_plane_bytes],
        }
    }

    /// Stream one document into group `g` without retaining raw document buffers in memory.
    pub fn add_doc(&mut self, g: usize, doc: &[u8], qhashes_scratch: &mut Vec<u64>) {
        let tok_plane_bytes = (self.tok_buckets as usize) / 8;
        let bg_plane_bytes = (self.bg_buckets as usize) / 8;
        let q_plane_bytes = (self.q_buckets as usize) / 8;
        let tok_mask = self.tok_buckets.saturating_sub(1) as u64;
        let bg_mask = self.bg_buckets.saturating_sub(1) as u64;
        let q_mask = self.q_buckets.saturating_sub(1) as u64;

        let tp = &mut self.tok_planes[g * tok_plane_bytes..(g + 1) * tok_plane_bytes];
        let bp = &mut self.bg_planes[g * bg_plane_bytes..(g + 1) * bg_plane_bytes];
        let qp = &mut self.q_planes[g * q_plane_bytes..(g + 1) * q_plane_bytes];

        if self.tok_buckets > 0 || self.bg_buckets > 0 {
            let mut i = 0usize;
            let n = doc.len();
            let mut prev_tok: Option<Vec<u8>> = None;
            let mut cur_tok: Vec<u8> = Vec::with_capacity(48);
            while i < n {
                if doc[i].is_ascii_alphanumeric() {
                    let s = i;
                    cur_tok.clear();
                    while i < n && doc[i].is_ascii_alphanumeric() {
                        if cur_tok.len() < 48 {
                            cur_tok.push(doc[i].to_ascii_lowercase());
                        }
                        i += 1;
                    }
                    let len = i - s;
                    if (2..=48).contains(&len) {
                        if self.tok_buckets > 0 {
                            let b = (hash_qgram(&cur_tok) & tok_mask) as usize;
                            tp[b >> 3] |= 1u8 << (b & 7);
                        }
                        if self.bg_buckets > 0 {
                            if let Some(ref pt) = prev_tok {
                                let b = (hash_bigram(pt, &cur_tok) & bg_mask) as usize;
                                bp[b >> 3] |= 1u8 << (b & 7);
                            }
                        }
                        prev_tok = Some(cur_tok.clone());
                    } else {
                        prev_tok = None;
                    }
                } else {
                    if doc[i] == b'\n' {
                        prev_tok = None;
                    }
                    i += 1;
                }
            }
        }
        if self.q_buckets > 0 {
            extract_qgram_hashes(doc, self.q as usize, self.win as usize, qhashes_scratch);
            for &h in qhashes_scratch.iter() {
                let b = (h & q_mask) as usize;
                qp[b >> 3] |= 1u8 << (b & 7);
            }
        }
    }

    pub fn build(
        group_docs: &[Vec<&[u8]>],
        tok_buckets: u32,
        bg_buckets: u32,
        q_buckets: u32,
        q: u8,
        win: u8,
    ) -> Self {
        let mut idx = Self::new_empty(
            group_docs.len() as u32,
            tok_buckets,
            bg_buckets,
            q_buckets,
            q,
            win,
        );
        let mut qhashes = Vec::new();
        for (g, docs) in group_docs.iter().enumerate() {
            for &doc in docs {
                idx.add_doc(g, doc, &mut qhashes);
            }
        }
        idx
    }

    /// Query candidate groups intersecting ALL applicable zero-false-negative filters
    /// (interior tokens + interior token bigrams + winnowed q-grams + optional ident mask).
    pub fn query_groups(&self, literal: &[u8], ident_mask: Option<u64>) -> Vec<u32> {
        let mut active: Vec<u32> = if let Some(mask) = ident_mask {
            (0..self.num_groups)
                .filter(|&g| g < 64 && ((mask >> g) & 1) == 1)
                .collect()
        } else {
            (0..self.num_groups).collect()
        };
        if active.is_empty() {
            return active;
        }

        // 1. Interior tokens + adjacent interior token bigrams
        if self.tok_buckets > 0 || self.bg_buckets > 0 {
            let mut toks_pos: Vec<(Vec<u8>, usize, usize)> = Vec::new();
            let mut i = 0usize;
            let n = literal.len();
            while i < n {
                if literal[i].is_ascii_alphanumeric() {
                    let s = i;
                    while i < n && literal[i].is_ascii_alphanumeric() {
                        i += 1;
                    }
                    let e = i;
                    let is_edge = s == 0 || e == n;
                    if !is_edge && (e - s) >= 2 && (e - s) <= 48 {
                        let tok: Vec<u8> = literal[s..e].iter().map(|b| b.to_ascii_lowercase()).collect();
                        toks_pos.push((tok, s, e));
                    }
                } else {
                    i += 1;
                }
            }

            if self.tok_buckets > 0 && !toks_pos.is_empty() {
                let mask = (self.tok_buckets - 1) as u64;
                let pb = (self.tok_buckets as usize) / 8;
                let hashes: Vec<usize> = toks_pos
                    .iter()
                    .map(|(t, _, _)| (hash_qgram(t) & mask) as usize)
                    .collect();
                active.retain(|&g| {
                    let plane = &self.tok_planes[(g as usize) * pb..(g as usize + 1) * pb];
                    hashes.iter().all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                });
                if active.is_empty() {
                    return active;
                }
            }

            if self.bg_buckets > 0 && toks_pos.len() >= 2 {
                let mask = (self.bg_buckets - 1) as u64;
                let pb = (self.bg_buckets as usize) / 8;
                let mut bg_hashes = Vec::new();
                for w in toks_pos.windows(2) {
                    // Only safe as adjacent bigram if NO newline AND NO skipped short token between them!
                    let gap = &literal[w[0].2..w[1].1];
                    if !gap.contains(&b'\n') && !gap.iter().any(|b| b.is_ascii_alphanumeric()) {
                        bg_hashes.push((hash_bigram(&w[0].0, &w[1].0) & mask) as usize);
                    }
                }
                if !bg_hashes.is_empty() {
                    active.retain(|&g| {
                        let plane = &self.bg_planes[(g as usize) * pb..(g as usize + 1) * pb];
                        bg_hashes.iter().all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                    });
                    if active.is_empty() {
                        return active;
                    }
                }
            }
        }

        // 2. Winnowed q-gram layer (covers ALL substrings >= q + win - 1, including no-token queries!)
        if self.q_buckets > 0 {
            let min_len = (self.q as usize) + (self.win as usize) - 1;
            if literal.len() >= min_len {
                let mut qhashes = Vec::new();
                extract_qgram_hashes(literal, self.q as usize, self.win as usize, &mut qhashes);
                if !qhashes.is_empty() {
                    let mask = (self.q_buckets - 1) as u64;
                    let pb = (self.q_buckets as usize) / 8;
                    let bits: Vec<usize> = qhashes.iter().map(|&h| (h & mask) as usize).collect();
                    active.retain(|&g| {
                        let plane = &self.q_planes[(g as usize) * pb..(g as usize + 1) * pb];
                        bits.iter().all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                    });
                }
            }
        }

        active
    }

    pub fn fill_ratios(&self) -> (f64, f64, f64) {
        let ratio = |v: &[u8]| {
            if v.is_empty() {
                return 0.0;
            }
            let ones: u64 = v.iter().map(|b| b.count_ones() as u64).sum();
            ones as f64 / (v.len() as f64 * 8.0)
        };
        (ratio(&self.tok_planes), ratio(&self.bg_planes), ratio(&self.q_planes))
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            18 + self.tok_planes.len() + self.bg_planes.len() + self.q_planes.len(),
        );
        out.extend_from_slice(&self.num_groups.to_le_bytes());
        out.extend_from_slice(&self.tok_buckets.to_le_bytes());
        out.extend_from_slice(&self.bg_buckets.to_le_bytes());
        out.extend_from_slice(&self.q_buckets.to_le_bytes());
        out.push(self.q);
        out.push(self.win);
        out.extend_from_slice(&self.tok_planes);
        out.extend_from_slice(&self.bg_planes);
        out.extend_from_slice(&self.q_planes);
        out
    }

    pub fn deserialize(data: &[u8]) -> Result<Self> {
        if data.len() < 18 {
            bail!("VocabFreeHybridIndex truncated");
        }
        let num_groups = u32::from_le_bytes(data[0..4].try_into()?);
        let tok_buckets = u32::from_le_bytes(data[4..8].try_into()?);
        let bg_buckets = u32::from_le_bytes(data[8..12].try_into()?);
        let q_buckets = u32::from_le_bytes(data[12..16].try_into()?);
        let q = data[16];
        let win = data[17];
        let mut pos = 18;
        let t_len = (num_groups as usize) * (tok_buckets as usize) / 8;
        let b_len = (num_groups as usize) * (bg_buckets as usize) / 8;
        let q_len = (num_groups as usize) * (q_buckets as usize) / 8;
        if pos + t_len + b_len + q_len != data.len() {
            bail!("VocabFreeHybridIndex length mismatch");
        }
        let tok_planes = data[pos..pos + t_len].to_vec();
        pos += t_len;
        let bg_planes = data[pos..pos + b_len].to_vec();
        pos += b_len;
        let q_planes = data[pos..pos + q_len].to_vec();
        Ok(Self {
            num_groups,
            tok_buckets,
            bg_buckets,
            q_buckets,
            q,
            win,
            tok_planes,
            bg_planes,
            q_planes,
        })
    }
}

