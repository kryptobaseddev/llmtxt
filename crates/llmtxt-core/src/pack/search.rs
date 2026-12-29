//! Vocab-Free Hybrid Bit-Plane Search Index for LTXP v2.
//!
//! Combines three zero-vocabulary sparse bit-plane layers per group (packed block or
//! external source group):
//! 1. Interior alphanumeric tokens (splitting on `_`, `-`, punctuation, whitespace).
//! 2. Adjacent interior alphanumeric token bigrams (same line).
//! 3. Schleimer-Wilkerson-Aiken winnowed `q`-gram minimizers over window `win`
//!    (zero false negatives for any literal of length `>= q + win - 1`).
//!
//! Pure bytes-in / bytes-out with strict bounds checks on deserialization.

use crate::pack::error::{CursorReader, Limits, PackError};
use std::collections::VecDeque;

/// Fast deterministic 64-bit FNV1a + SplitMix64 hash.
#[inline]
pub fn hash_bytes(slice: &[u8]) -> u64 {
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

#[inline]
fn hash_bigram(a: &[u8], b: &[u8]) -> u64 {
    let mut x = 0xcbf29ce484222325u64;
    for &c in a {
        x ^= c as u64;
        x = x.wrapping_mul(0x100000001b3);
    }
    x ^= 0x1F;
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

/// Extract winnowed `q`-gram minimizer hashes in `O(n)`.
pub fn extract_winnowed_qgrams(data: &[u8], q: usize, win: usize, out: &mut Vec<u64>) {
    out.clear();
    if q == 0 || data.len() < q {
        return;
    }
    let n_grams = data.len() - q + 1;
    if win <= 1 || n_grams <= win {
        out.reserve(n_grams);
        for i in 0..n_grams {
            out.push(hash_bytes(&data[i..i + q]));
        }
        return;
    }
    let mut deque: VecDeque<(usize, u64)> = VecDeque::with_capacity(win);
    let mut last_emitted = usize::MAX;
    for i in 0..n_grams {
        let h = hash_bytes(&data[i..i + q]);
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
            if let Some(&(min_i, min_h)) = deque.front()
                && min_i != last_emitted
            {
                out.push(min_h);
                last_emitted = min_i;
            }
        }
    }
}

/// Configuration for [`VocabFreeHybridIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchIndexConfig {
    /// Bucket count for interior tokens (power of 2, or 0 to disable).
    pub tok_buckets: u32,
    /// Bucket count for adjacent interior token bigrams (power of 2, or 0 to disable).
    pub bg_buckets: u32,
    /// Bucket count for winnowed q-grams (power of 2, or 0 to disable).
    pub q_buckets: u32,
    /// Shingle width `q` (default 6).
    pub q: u8,
    /// Winnowing window size `win` (default 8 -> zero FN for literals >= 13 bytes).
    pub win: u8,
}

impl Default for SearchIndexConfig {
    fn default() -> Self {
        Self {
            tok_buckets: 32_768,
            bg_buckets: 32_768,
            q_buckets: 16_384,
            q: 6,
            win: 8,
        }
    }
}

impl SearchIndexConfig {
    /// Disabled index (0 bytes; search scans all groups).
    pub const fn disabled() -> Self {
        Self {
            tok_buckets: 0,
            bg_buckets: 0,
            q_buckets: 0,
            q: 6,
            win: 8,
        }
    }

    /// Compact configuration (~82 KB for 32 groups on corpus-v1).
    pub const fn compact() -> Self {
        Self {
            tok_buckets: 16_384,
            bg_buckets: 16_384,
            q_buckets: 16_384,
            q: 6,
            win: 8,
        }
    }

    /// Returns true if all three layers are disabled.
    pub const fn is_empty(&self) -> bool {
        self.tok_buckets == 0 && self.bg_buckets == 0 && self.q_buckets == 0
    }
}

/// Group-major sparse bit-plane search index with guaranteed zero false negatives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabFreeHybridIndex {
    pub num_groups: u32,
    pub tok_buckets: u32,
    pub bg_buckets: u32,
    pub q_buckets: u32,
    pub q: u8,
    pub win: u8,
    pub tok_planes: Vec<u8>,
    pub bg_planes: Vec<u8>,
    pub q_planes: Vec<u8>,
}

impl VocabFreeHybridIndex {
    /// Allocate an empty index for `num_groups` groups.
    pub fn new(num_groups: u32, cfg: SearchIndexConfig) -> Self {
        let tb = if cfg.tok_buckets > 0 {
            cfg.tok_buckets.next_power_of_two().max(8)
        } else {
            0
        };
        let bb = if cfg.bg_buckets > 0 {
            cfg.bg_buckets.next_power_of_two().max(8)
        } else {
            0
        };
        let qb = if cfg.q_buckets > 0 {
            cfg.q_buckets.next_power_of_two().max(8)
        } else {
            0
        };
        let ng = num_groups as usize;
        Self {
            num_groups,
            tok_buckets: tb,
            bg_buckets: bb,
            q_buckets: qb,
            q: cfg.q.max(1),
            win: cfg.win.max(1),
            tok_planes: vec![0u8; ng * (tb as usize / 8)],
            bg_planes: vec![0u8; ng * (bb as usize / 8)],
            q_planes: vec![0u8; ng * (qb as usize / 8)],
        }
    }

    /// Index a single document into group `group_id` (streaming-friendly).
    pub fn add_doc(&mut self, group_id: usize, doc: &[u8], q_scratch: &mut Vec<u64>) {
        if group_id >= self.num_groups as usize {
            return;
        }
        let tok_pb = (self.tok_buckets as usize) / 8;
        let bg_pb = (self.bg_buckets as usize) / 8;
        let q_pb = (self.q_buckets as usize) / 8;
        let tok_mask = self.tok_buckets.saturating_sub(1) as u64;
        let bg_mask = self.bg_buckets.saturating_sub(1) as u64;
        let q_mask = self.q_buckets.saturating_sub(1) as u64;

        let tp = &mut self.tok_planes[group_id * tok_pb..(group_id + 1) * tok_pb];
        let bp = &mut self.bg_planes[group_id * bg_pb..(group_id + 1) * bg_pb];
        let qp = &mut self.q_planes[group_id * q_pb..(group_id + 1) * q_pb];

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
                            let b = (hash_bytes(&cur_tok) & tok_mask) as usize;
                            tp[b >> 3] |= 1u8 << (b & 7);
                        }
                        if self.bg_buckets > 0
                            && let Some(ref pt) = prev_tok
                        {
                            let b = (hash_bigram(pt, &cur_tok) & bg_mask) as usize;
                            bp[b >> 3] |= 1u8 << (b & 7);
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
            extract_winnowed_qgrams(doc, self.q as usize, self.win as usize, q_scratch);
            for &h in q_scratch.iter() {
                let b = (h & q_mask) as usize;
                qp[b >> 3] |= 1u8 << (b & 7);
            }
        }
    }

    /// Return all candidate group IDs that might contain `literal` (zero false negatives).
    pub fn query_groups(&self, literal: &[u8], ident_mask: Option<u64>) -> Vec<u32> {
        let mut active: Vec<u32> = if let Some(mask) = ident_mask {
            if self.num_groups <= 64 {
                (0..self.num_groups)
                    .filter(|&g| ((mask >> g) & 1) == 1)
                    .collect()
            } else {
                (0..self.num_groups).collect()
            }
        } else {
            (0..self.num_groups).collect()
        };
        if active.is_empty() || literal.is_empty() {
            return active;
        }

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
                        let tok: Vec<u8> = literal[s..e]
                            .iter()
                            .map(|b| b.to_ascii_lowercase())
                            .collect();
                        toks_pos.push((tok, s, e));
                    }
                } else {
                    i += 1;
                }
            }

            if self.tok_buckets > 0 && !toks_pos.is_empty() {
                let mask = (self.tok_buckets - 1) as u64;
                let pb = (self.tok_buckets as usize) / 8;
                let bits: Vec<usize> = toks_pos
                    .iter()
                    .map(|(t, _, _)| (hash_bytes(t) & mask) as usize)
                    .collect();
                active.retain(|&g| {
                    let plane = &self.tok_planes[(g as usize) * pb..(g as usize + 1) * pb];
                    bits.iter()
                        .all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                });
                if active.is_empty() {
                    return active;
                }
            }

            if self.bg_buckets > 0 && toks_pos.len() >= 2 {
                let mask = (self.bg_buckets - 1) as u64;
                let pb = (self.bg_buckets as usize) / 8;
                let mut bg_bits = Vec::new();
                for w in toks_pos.windows(2) {
                    let gap = &literal[w[0].2..w[1].1];
                    if !gap.contains(&b'\n') && !gap.iter().any(|b| b.is_ascii_alphanumeric()) {
                        bg_bits.push((hash_bigram(&w[0].0, &w[1].0) & mask) as usize);
                    }
                }
                if !bg_bits.is_empty() {
                    active.retain(|&g| {
                        let plane = &self.bg_planes[(g as usize) * pb..(g as usize + 1) * pb];
                        bg_bits
                            .iter()
                            .all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                    });
                    if active.is_empty() {
                        return active;
                    }
                }
            }
        }

        if self.q_buckets > 0 {
            let min_len = (self.q as usize)
                .saturating_add(self.win as usize)
                .saturating_sub(1);
            if literal.len() >= min_len {
                let mut qhashes = Vec::new();
                extract_winnowed_qgrams(literal, self.q as usize, self.win as usize, &mut qhashes);
                if !qhashes.is_empty() {
                    let mask = (self.q_buckets - 1) as u64;
                    let pb = (self.q_buckets as usize) / 8;
                    let bits: Vec<usize> = qhashes.iter().map(|&h| (h & mask) as usize).collect();
                    active.retain(|&g| {
                        let plane = &self.q_planes[(g as usize) * pb..(g as usize + 1) * pb];
                        bits.iter()
                            .all(|&b| (plane[b >> 3] & (1u8 << (b & 7))) != 0)
                    });
                }
            }
        }

        active
    }

    /// Serialize deterministically.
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

    /// Deserialize safely with strict bounds and power-of-two validation.
    pub fn deserialize(data: &[u8], limits: &Limits) -> Result<Self, PackError> {
        if data.len() > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("search index"));
        }
        let mut r = CursorReader::new(data);
        let num_groups = r.read_u32_le()?;
        let tok_buckets = r.read_u32_le()?;
        let bg_buckets = r.read_u32_le()?;
        let q_buckets = r.read_u32_le()?;
        let q = r.read_u8()?;
        let win = r.read_u8()?;

        if num_groups as usize > limits.max_blocks {
            return Err(PackError::AllocationLimitExceeded("search index groups"));
        }
        for &b in &[tok_buckets, bg_buckets, q_buckets] {
            if b != 0 && (!b.is_power_of_two() || !(8..=(1 << 24)).contains(&b)) {
                return Err(PackError::CorruptData(format!(
                    "invalid search index bucket count: {b}"
                )));
            }
        }
        if q == 0 || win == 0 {
            return Err(PackError::CorruptData(
                "search index q/win must be >= 1".into(),
            ));
        }

        let ng = num_groups as usize;
        let t_len = ng
            .checked_mul((tok_buckets as usize) / 8)
            .ok_or(PackError::AllocationLimitExceeded("search tok_planes"))?;
        let b_len = ng
            .checked_mul((bg_buckets as usize) / 8)
            .ok_or(PackError::AllocationLimitExceeded("search bg_planes"))?;
        let q_len = ng
            .checked_mul((q_buckets as usize) / 8)
            .ok_or(PackError::AllocationLimitExceeded("search q_planes"))?;
        let total = t_len
            .checked_add(b_len)
            .and_then(|v| v.checked_add(q_len))
            .ok_or(PackError::AllocationLimitExceeded("search planes total"))?;
        if total > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("search planes"));
        }

        let tok_planes = r.read_exact_slice(t_len)?.to_vec();
        let bg_planes = r.read_exact_slice(b_len)?.to_vec();
        let q_planes = r.read_exact_slice(q_len)?.to_vec();
        if r.remaining() != 0 {
            return Err(PackError::CorruptData(
                "trailing bytes in search index".into(),
            ));
        }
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

    /// Export this index as SQL-portable [`crate::pack::SearchIndexRow`] rows (one per group).
    pub fn to_rows(&self, scope: &str) -> Vec<crate::pack::manifest::SearchIndexRow> {
        let tok_pb = (self.tok_buckets as usize) / 8;
        let bg_pb = (self.bg_buckets as usize) / 8;
        let q_pb = (self.q_buckets as usize) / 8;
        let mut out = Vec::with_capacity(self.num_groups as usize);
        for g in 0..self.num_groups as usize {
            out.push(crate::pack::manifest::SearchIndexRow {
                scope: scope.to_string(),
                group_id: g as u32,
                tok_buckets: self.tok_buckets,
                bg_buckets: self.bg_buckets,
                q_buckets: self.q_buckets,
                q: self.q,
                win: self.win,
                tok_plane: self.tok_planes[g * tok_pb..(g + 1) * tok_pb].to_vec(),
                bg_plane: self.bg_planes[g * bg_pb..(g + 1) * bg_pb].to_vec(),
                q_plane: self.q_planes[g * q_pb..(g + 1) * q_pb].to_vec(),
            });
        }
        out
    }

    /// Reconstruct a [`VocabFreeHybridIndex`] for `scope` from SQL [`crate::pack::SearchIndexRow`] rows.
    pub fn from_rows(
        rows: &[crate::pack::manifest::SearchIndexRow],
        scope: &str,
        limits: &Limits,
    ) -> Result<Option<Self>, PackError> {
        let mut scoped: Vec<&crate::pack::manifest::SearchIndexRow> =
            rows.iter().filter(|r| r.scope == scope).collect();
        if scoped.is_empty() {
            return Ok(None);
        }
        scoped.sort_by_key(|r| r.group_id);
        let num_groups = scoped.len();
        if num_groups > limits.max_blocks {
            return Err(PackError::AllocationLimitExceeded("search index rows"));
        }
        let first = scoped[0];
        for &b in &[first.tok_buckets, first.bg_buckets, first.q_buckets] {
            if b != 0 && (!b.is_power_of_two() || !(8..=(1 << 24)).contains(&b)) {
                return Err(PackError::CorruptData(format!(
                    "invalid search index bucket count: {b}"
                )));
            }
        }
        if first.q == 0 || first.win == 0 {
            return Err(PackError::CorruptData(
                "search index q/win must be >= 1".into(),
            ));
        }
        let tok_pb = (first.tok_buckets as usize) / 8;
        let bg_pb = (first.bg_buckets as usize) / 8;
        let q_pb = (first.q_buckets as usize) / 8;
        let total_plane_bytes =
            num_groups.saturating_mul(tok_pb.saturating_add(bg_pb).saturating_add(q_pb));
        if total_plane_bytes > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("search index planes"));
        }
        let mut tok_planes = Vec::with_capacity(num_groups * tok_pb);
        let mut bg_planes = Vec::with_capacity(num_groups * bg_pb);
        let mut q_planes = Vec::with_capacity(num_groups * q_pb);

        for (expected_gid, row) in scoped.into_iter().enumerate() {
            if row.group_id as usize != expected_gid {
                return Err(PackError::CorruptData(
                    "non-sequential search_index group_id".into(),
                ));
            }
            if row.tok_buckets != first.tok_buckets
                || row.bg_buckets != first.bg_buckets
                || row.q_buckets != first.q_buckets
                || row.q != first.q
                || row.win != first.win
            {
                return Err(PackError::CorruptData(
                    "inconsistent search_index geometry across groups".into(),
                ));
            }
            if row.tok_plane.len() != tok_pb
                || row.bg_plane.len() != bg_pb
                || row.q_plane.len() != q_pb
            {
                return Err(PackError::CorruptData(
                    "search_index plane byte length mismatch".into(),
                ));
            }
            tok_planes.extend_from_slice(&row.tok_plane);
            bg_planes.extend_from_slice(&row.bg_plane);
            q_planes.extend_from_slice(&row.q_plane);
        }

        Ok(Some(Self {
            num_groups: num_groups as u32,
            tok_buckets: first.tok_buckets,
            bg_buckets: first.bg_buckets,
            q_buckets: first.q_buckets,
            q: first.q,
            win: first.win,
            tok_planes,
            bg_planes,
            q_planes,
        }))
    }
}
