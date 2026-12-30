//! Typed Identifier Dictionary & Reversible Binary Encoding:
//! - 64-hex lowercase SHA-256 digests (32 B binary; back-references corpus object SHAs at 0 extra bytes!)
//! - 40-hex lowercase SHA-1 digests (20 B binary)
//! - 36-char lowercase UUIDs (16 B binary)
//!
//! Serves dual duty:
//! 1. Keeps high-entropy random identifiers out of the text entropy coder (stored ONCE in binary).
//! 2. Provides a zero-extra-vocabulary exact search index for identifier queries!

use crate::bwt_rindex::{decode_varint, encode_varint};
use anyhow::{Result, bail};
use std::collections::HashMap;

pub const TAG_SHA256: u8 = 0xFB;
pub const TAG_SHA1: u8 = 0xFC;
pub const TAG_UUID: u8 = 0xFD;
pub const TAG_RAW_ESC: u8 = 0xFF;

#[derive(Debug, Clone, Default)]
pub struct IdentDict {
    /// Corpus object SHA-256s (reference only — NOT serialized again in IdentDict; reused from Catalog!)
    pub corpus_sha256: Vec<[u8; 32]>,
    /// Extra distinct SHA-256s found in text & peeled manifests (sorted for binary search)
    pub extra_sha256: Vec<[u8; 32]>,
    /// Distinct 40-hex SHA-1 digests (sorted for binary search)
    pub sha1: Vec<[u8; 20]>,
    /// Distinct UUIDs (sorted for binary search)
    pub uuids: Vec<[u8; 16]>,
    /// Fast lookup maps (pack-time / search-time)
    pub sha256_to_id: HashMap<[u8; 32], u32>,
    pub sha1_to_id: HashMap<[u8; 20], u32>,
    pub uuid_to_id: HashMap<[u8; 16], u32>,
    /// Compact block bitmasks for instant exact identifier search (one u64 per unique ident, or multi-word)
    pub sha256_blocks: Vec<u64>,
    pub sha1_blocks: Vec<u64>,
    pub uuid_blocks: Vec<u64>,
    /// Stats
    pub sha256_occ_corpus_ref: usize,
    pub sha256_occ_extra: usize,
    pub sha1_occ: usize,
    pub uuid_occ: usize,
}

#[inline]
fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

#[inline]
fn hex_nibble(b: u8) -> u8 {
    if b.is_ascii_digit() {
        b - b'0'
    } else {
        b - b'a' + 10
    }
}

#[inline]
fn is_boundary(data: &[u8], idx: usize) -> bool {
    idx >= data.len() || !is_lower_hex(data[idx])
}

/// Check if `data[i..]` starts a 36-char lowercase UUID `8-4-4-4-12` bounded by non-hex.
#[inline]
fn parse_uuid_at(data: &[u8], i: usize) -> Option<[u8; 16]> {
    if i + 36 > data.len() {
        return None;
    }
    if i > 0 && is_lower_hex(data[i - 1]) {
        return None;
    }
    if !is_boundary(data, i + 36) {
        return None;
    }
    if data[i + 8] != b'-'
        || data[i + 13] != b'-'
        || data[i + 18] != b'-'
        || data[i + 23] != b'-'
    {
        return None;
    }
    let mut out = [0u8; 16];
    let mut bi = 0usize;
    let mut p = i;
    while p < i + 36 {
        if p == i + 8 || p == i + 13 || p == i + 18 || p == i + 23 {
            p += 1;
            continue;
        }
        let h = data[p];
        let l = data[p + 1];
        if !is_lower_hex(h) || !is_lower_hex(l) {
            return None;
        }
        out[bi] = (hex_nibble(h) << 4) | hex_nibble(l);
        bi += 1;
        p += 2;
    }
    Some(out)
}

#[inline]
fn parse_hex_at<const N: usize>(data: &[u8], i: usize) -> Option<[u8; N]> {
    let hex_len = N * 2;
    if i + hex_len > data.len() {
        return None;
    }
    if i > 0 && is_lower_hex(data[i - 1]) {
        return None;
    }
    if !is_boundary(data, i + hex_len) {
        return None;
    }
    let mut out = [0u8; N];
    for j in 0..N {
        let h = data[i + 2 * j];
        let l = data[i + 2 * j + 1];
        if !is_lower_hex(h) || !is_lower_hex(l) {
            return None;
        }
        out[j] = (hex_nibble(h) << 4) | hex_nibble(l);
    }
    Some(out)
}

pub fn format_uuid(u: &[u8; 16], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (idx, &b) in u.iter().enumerate() {
        if idx == 4 || idx == 6 || idx == 8 || idx == 10 {
            out.push(b'-');
        }
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0xf) as usize]);
    }
}

pub fn format_hex(bytes: &[u8], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0xf) as usize]);
    }
}

impl IdentDict {
    /// Scan all unique chunks to build the deduplicated Typed Identifier Dictionary.
    pub fn build(corpus_sha256: &[[u8; 32]], chunks: &[Vec<u8>]) -> Self {
        let corpus_map: HashMap<[u8; 32], u32> = corpus_sha256
            .iter()
            .enumerate()
            .map(|(i, &s)| (s, i as u32))
            .collect();

        let mut extra_sha256_set: HashMap<[u8; 32], usize> = HashMap::new();
        let mut sha1_set: HashMap<[u8; 20], usize> = HashMap::new();
        let mut uuid_set: HashMap<[u8; 16], usize> = HashMap::new();

        for chunk in chunks {
            let data = chunk.as_slice();
            let mut i = 0usize;
            while i < data.len() {
                if is_lower_hex(data[i]) && (i == 0 || !is_lower_hex(data[i - 1])) {
                    if let Some(s64) = parse_hex_at::<32>(data, i) {
                        if !corpus_map.contains_key(&s64) {
                            *extra_sha256_set.entry(s64).or_insert(0) += 1;
                        }
                        i += 64;
                        continue;
                    }
                    if let Some(s40) = parse_hex_at::<20>(data, i) {
                        *sha1_set.entry(s40).or_insert(0) += 1;
                        i += 40;
                        continue;
                    }
                    if let Some(u) = parse_uuid_at(data, i) {
                        *uuid_set.entry(u).or_insert(0) += 1;
                        i += 36;
                        continue;
                    }
                    // Skip rest of hex run quickly
                    while i < data.len() && is_lower_hex(data[i]) {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }

        let mut extra_sha256: Vec<[u8; 32]> = extra_sha256_set.into_keys().collect();
        extra_sha256.sort_unstable();
        let mut sha1: Vec<[u8; 20]> = sha1_set.into_keys().collect();
        sha1.sort_unstable();
        let mut uuids: Vec<[u8; 16]> = uuid_set.into_keys().collect();
        uuids.sort_unstable();

        let mut sha256_to_id = HashMap::with_capacity(corpus_sha256.len() + extra_sha256.len());
        for (i, &s) in corpus_sha256.iter().enumerate() {
            sha256_to_id.insert(s, i as u32);
        }
        let base = corpus_sha256.len() as u32;
        for (i, &s) in extra_sha256.iter().enumerate() {
            sha256_to_id.insert(s, base + i as u32);
        }
        let sha1_to_id: HashMap<[u8; 20], u32> =
            sha1.iter().enumerate().map(|(i, &s)| (s, i as u32)).collect();
        let uuid_to_id: HashMap<[u8; 16], u32> =
            uuids.iter().enumerate().map(|(i, &u)| (u, i as u32)).collect();

        let n_s256 = corpus_sha256.len() + extra_sha256.len();
        let n_sha1 = sha1.len();
        let n_uuids = uuids.len();
        Self {
            corpus_sha256: corpus_sha256.to_vec(),
            extra_sha256,
            sha1,
            uuids,
            sha256_to_id,
            sha1_to_id,
            uuid_to_id,
            sha256_blocks: vec![0u64; n_s256],
            sha1_blocks: vec![0u64; n_sha1],
            uuid_blocks: vec![0u64; n_uuids],
            sha256_occ_corpus_ref: 0,
            sha256_occ_extra: 0,
            sha1_occ: 0,
            uuid_occ: 0,
        }
    }

    /// Encode a raw chunk by replacing typed identifiers with tag+varint codes,
    /// while escaping any literal bytes >= 0x80 with `TAG_RAW_ESC <byte>` (or leaving
    /// raw non-ASCII bytes to WRT if WRT runs next — here we keep `TAG_RAW_ESC` unified!).
    /// Actually: `encode_chunk` ONLY replaces typed identifiers and escapes bytes in `0xFB..=0xFF`
    /// (Wait: if WRT runs right after, WRT needs to distinguish typed tags from raw bytes >= 0x80!).
    /// Cleanest 1-pass contract: `encode_ident_and_escape` escapes ALL literal bytes `>= 0x80` as
    /// `0xFF <byte>`, and emits `0xFB <varint>` / `0xFC <varint>` / `0xFD <varint>` for identifiers!
    /// Then WRT only touches ASCII runs (`< 0x80`), passing `0xFB..=0xFF` sequences through untouched!
    pub fn encode_chunk_and_track(&mut self, data: &[u8], group_mask: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        let mut i = 0usize;
        let corpus_len = self.corpus_sha256.len() as u32;
        while i < data.len() {
            let b = data[i];
            if is_lower_hex(b) && (i == 0 || !is_lower_hex(data[i - 1])) {
                if let Some(s64) = parse_hex_at::<32>(data, i) {
                    if let Some(&id) = self.sha256_to_id.get(&s64) {
                        out.push(TAG_SHA256);
                        encode_varint(id, &mut out);
                        self.sha256_blocks[id as usize] |= group_mask;
                        if id < corpus_len {
                            self.sha256_occ_corpus_ref += 1;
                        } else {
                            self.sha256_occ_extra += 1;
                        }
                        i += 64;
                        continue;
                    }
                }
                if let Some(s40) = parse_hex_at::<20>(data, i) {
                    if let Some(&id) = self.sha1_to_id.get(&s40) {
                        out.push(TAG_SHA1);
                        encode_varint(id, &mut out);
                        self.sha1_blocks[id as usize] |= group_mask;
                        self.sha1_occ += 1;
                        i += 40;
                        continue;
                    }
                }
                if let Some(u) = parse_uuid_at(data, i) {
                    if let Some(&id) = self.uuid_to_id.get(&u) {
                        out.push(TAG_UUID);
                        encode_varint(id, &mut out);
                        self.uuid_blocks[id as usize] |= group_mask;
                        self.uuid_occ += 1;
                        i += 36;
                        continue;
                    }
                }
            }
            if b >= 0x80 {
                out.push(TAG_RAW_ESC);
            }
            out.push(b);
            i += 1;
        }
        out
    }

    /// Expand a decoded stream containing `TAG_SHA256`, `TAG_SHA1`, `TAG_UUID`, `TAG_RAW_ESC`
    /// back into exact original bytes.
    pub fn decode_chunk(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len() + 64);
        let mut pos = 0usize;
        let corpus_len = self.corpus_sha256.len();
        while pos < data.len() {
            let b = data[pos];
            pos += 1;
            match b {
                TAG_RAW_ESC => {
                    if pos >= data.len() {
                        bail!("truncated TAG_RAW_ESC");
                    }
                    out.push(data[pos]);
                    pos += 1;
                }
                TAG_SHA256 => {
                    let id = decode_varint(data, &mut pos) as usize;
                    if id < corpus_len {
                        format_hex(&self.corpus_sha256[id], &mut out);
                    } else {
                        let eidx = id - corpus_len;
                        format_hex(&self.extra_sha256[eidx], &mut out);
                    }
                }
                TAG_SHA1 => {
                    let id = decode_varint(data, &mut pos) as usize;
                    format_hex(&self.sha1[id], &mut out);
                }
                TAG_UUID => {
                    let id = decode_varint(data, &mut pos) as usize;
                    format_uuid(&self.uuids[id], &mut out);
                }
                other => out.push(other),
            }
        }
        Ok(out)
    }

    /// Exact search fast-path: if `literal` contains a full SHA-256, SHA-1, or UUID,
    /// returns `Some(group_bitmask)` directly from the Typed Identifier Dictionary
    /// (with ZERO false positives and instant `Some(0)` if the ID does not exist!).
    /// Returns `None` if `literal` contains no complete typed identifier.
    pub fn query_group_mask(&self, literal: &[u8]) -> Option<u64> {
        let mut combined: Option<u64> = None;
        let mut i = 0usize;
        while i < literal.len() {
            if is_lower_hex(literal[i]) && (i == 0 || !is_lower_hex(literal[i - 1])) {
                if let Some(s64) = parse_hex_at::<32>(literal, i) {
                    let mask = self
                        .sha256_to_id
                        .get(&s64)
                        .map(|&id| self.sha256_blocks[id as usize])
                        .unwrap_or(0);
                    combined = Some(combined.map_or(mask, |m| m & mask));
                    i += 64;
                    continue;
                }
                if let Some(s40) = parse_hex_at::<20>(literal, i) {
                    let mask = self
                        .sha1_to_id
                        .get(&s40)
                        .map(|&id| self.sha1_blocks[id as usize])
                        .unwrap_or(0);
                    combined = Some(combined.map_or(mask, |m| m & mask));
                    i += 40;
                    continue;
                }
                if let Some(u) = parse_uuid_at(literal, i) {
                    let mask = self
                        .uuid_to_id
                        .get(&u)
                        .map(|&id| self.uuid_blocks[id as usize])
                        .unwrap_or(0);
                    combined = Some(combined.map_or(mask, |m| m & mask));
                    i += 36;
                    continue;
                }
            }
            i += 1;
        }
        combined
    }

    /// Serialize ONLY the extra binary identifiers + compact block bitmasks (corpus_sha256 is reused from Catalog!).
    pub fn serialize(&self, num_groups: usize) -> Vec<u8> {
        let bytes_per_mask = ((num_groups + 7) / 8).max(1).min(8);
        let mut out = Vec::with_capacity(
            self.extra_sha256.len() * 32 + self.sha1.len() * 20 + self.uuids.len() * 16 + 1024,
        );
        out.push(bytes_per_mask as u8);
        encode_varint(self.extra_sha256.len() as u32, &mut out);
        encode_varint(self.sha1.len() as u32, &mut out);
        encode_varint(self.uuids.len() as u32, &mut out);

        for s in &self.extra_sha256 {
            out.extend_from_slice(s);
        }
        for s in &self.sha1 {
            out.extend_from_slice(s);
        }
        for u in &self.uuids {
            out.extend_from_slice(u);
        }
        // Compact block masks (only non-zero needed for corpus_sha256 + extra + sha1 + uuids)
        for &m in &self.sha256_blocks {
            out.extend_from_slice(&m.to_le_bytes()[..bytes_per_mask]);
        }
        for &m in &self.sha1_blocks {
            out.extend_from_slice(&m.to_le_bytes()[..bytes_per_mask]);
        }
        for &m in &self.uuid_blocks {
            out.extend_from_slice(&m.to_le_bytes()[..bytes_per_mask]);
        }
        out
    }

    pub fn deserialize(data: &[u8], corpus_sha256: &[[u8; 32]]) -> Result<Self> {
        let mut pos = 0usize;
        let bytes_per_mask = data[pos] as usize;
        pos += 1;
        let n_extra = decode_varint(data, &mut pos) as usize;
        let n_sha1 = decode_varint(data, &mut pos) as usize;
        let n_uuid = decode_varint(data, &mut pos) as usize;

        let mut extra_sha256 = Vec::with_capacity(n_extra);
        for _ in 0..n_extra {
            let mut s = [0u8; 32];
            s.copy_from_slice(&data[pos..pos + 32]);
            pos += 32;
            extra_sha256.push(s);
        }
        let mut sha1 = Vec::with_capacity(n_sha1);
        for _ in 0..n_sha1 {
            let mut s = [0u8; 20];
            s.copy_from_slice(&data[pos..pos + 20]);
            pos += 20;
            sha1.push(s);
        }
        let mut uuids = Vec::with_capacity(n_uuid);
        for _ in 0..n_uuid {
            let mut u = [0u8; 16];
            u.copy_from_slice(&data[pos..pos + 16]);
            pos += 16;
            uuids.push(u);
        }

        let read_mask = |data: &[u8], pos: &mut usize| -> u64 {
            let mut buf = [0u8; 8];
            buf[..bytes_per_mask].copy_from_slice(&data[*pos..*pos + bytes_per_mask]);
            *pos += bytes_per_mask;
            u64::from_le_bytes(buf)
        };

        let n_s256 = corpus_sha256.len() + n_extra;
        let mut sha256_blocks = Vec::with_capacity(n_s256);
        for _ in 0..n_s256 {
            sha256_blocks.push(read_mask(data, &mut pos));
        }
        let mut sha1_blocks = Vec::with_capacity(n_sha1);
        for _ in 0..n_sha1 {
            sha1_blocks.push(read_mask(data, &mut pos));
        }
        let mut uuid_blocks = Vec::with_capacity(n_uuid);
        for _ in 0..n_uuid {
            uuid_blocks.push(read_mask(data, &mut pos));
        }

        let mut sha256_to_id = HashMap::with_capacity(n_s256);
        for (i, &s) in corpus_sha256.iter().enumerate() {
            sha256_to_id.insert(s, i as u32);
        }
        let base = corpus_sha256.len() as u32;
        for (i, &s) in extra_sha256.iter().enumerate() {
            sha256_to_id.insert(s, base + i as u32);
        }
        let sha1_to_id = sha1.iter().enumerate().map(|(i, &s)| (s, i as u32)).collect();
        let uuid_to_id = uuids.iter().enumerate().map(|(i, &u)| (u, i as u32)).collect();

        Ok(Self {
            corpus_sha256: corpus_sha256.to_vec(),
            extra_sha256,
            sha1,
            uuids,
            sha256_to_id,
            sha1_to_id,
            uuid_to_id,
            sha256_blocks,
            sha1_blocks,
            uuid_blocks,
            sha256_occ_corpus_ref: 0,
            sha256_occ_extra: 0,
            sha1_occ: 0,
            uuid_occ: 0,
        })
    }
}
