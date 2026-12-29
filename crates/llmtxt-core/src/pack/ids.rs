//! Pluggable identifier stages: `ids/1` and `objref/1`.
//!
//! - `objref/1`: a 64-hex lowercase SHA-256 string equal to another object's SHA-256 in the pack
//!   becomes `0xFA <varint obj_id>`, eliminating duplicate digest storage.
//! - `ids/1`: remaining lowercase 64-hex SHA-256, 40-hex SHA-1, and 36-char UUID tokens become
//!   `0xFB/0xFC/0xFD <varint dict_id>` into sorted fixed-width binary dictionaries stored once
//!   per pack.
//! - Literal bytes `>= 0x80` are escaped as `0xFF <byte>` so `wrt/1` (`0x80..=0xF9`) never
//!   collides with UTF-8, binary data, or identifier tags.

use crate::pack::error::{CursorReader, Limits, PackError, encode_varint_u32};
use std::collections::{BTreeSet, HashMap};

/// Marker byte for `objref/1` (object ordinal back-reference).
pub const TAG_OBJREF: u8 = 0xFA;
/// Marker byte for `ids/1` 32-byte SHA-256 dictionary reference.
pub const TAG_SHA256: u8 = 0xFB;
/// Marker byte for `ids/1` 20-byte SHA-1 dictionary reference.
pub const TAG_SHA1: u8 = 0xFC;
/// Marker byte for `ids/1` 16-byte UUID dictionary reference.
pub const TAG_UUID: u8 = 0xFD;
/// Marker byte escaping any literal input byte `>= 0x80`.
pub const TAG_RAW_ESC: u8 = 0xFF;

/// Per-type fixed-width binary identifier table (maps directly to SQL `identifiers` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifierRow {
    /// Identifier kind: `"sha256"`, `"sha1"`, or `"uuid"`.
    pub kind: String,
    /// Fixed byte width per entry (32, 20, or 16).
    pub width: u8,
    /// Concatenated sorted fixed-width binary entries (`len % width == 0`).
    pub entries: Vec<u8>,
    /// Optional compact per-entry block bitmask (for zero-vocab exact identifier search).
    pub block_masks: Vec<u8>,
    /// Bytes per mask in `block_masks` (0 if masks omitted).
    pub mask_width: u8,
}

/// Deduplicated typed identifier dictionary serving both `ids/1` and `objref/1`.
#[derive(Debug, Clone, Default)]
pub struct IdentDict {
    /// Object table SHA-256 digests in ordinal order (used by `objref/1`; not duplicated in `identifiers` rows).
    pub object_shas: Vec<[u8; 32]>,
    /// Sorted unique non-object SHA-256 digests (`ids/1`).
    pub extra_sha256: Vec<[u8; 32]>,
    /// Sorted unique SHA-1 digests (`ids/1`).
    pub sha1: Vec<[u8; 20]>,
    /// Sorted unique UUIDs (`ids/1`).
    pub uuids: Vec<[u8; 16]>,
    /// Lookup maps built deterministically from sorted vecs.
    obj_sha_map: HashMap<[u8; 32], u32>,
    extra_sha_map: HashMap<[u8; 32], u32>,
    sha1_map: HashMap<[u8; 20], u32>,
    uuid_map: HashMap<[u8; 16], u32>,
    /// Optional per-entry block bitmasks (up to 64 blocks) for zero-vocab exact identifier search.
    pub obj_sha_blocks: Vec<u64>,
    pub extra_sha_blocks: Vec<u64>,
    pub sha1_blocks: Vec<u64>,
    pub uuid_blocks: Vec<u64>,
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
fn is_hex_boundary(data: &[u8], idx: usize) -> bool {
    idx >= data.len() || !is_lower_hex(data[idx])
}

#[inline]
fn parse_hex_at<const N: usize>(data: &[u8], i: usize) -> Option<[u8; N]> {
    let hex_len = N * 2;
    if i.checked_add(hex_len)? > data.len() {
        return None;
    }
    if i > 0 && is_lower_hex(data[i - 1]) {
        return None;
    }
    if !is_hex_boundary(data, i + hex_len) {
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

#[inline]
fn parse_uuid_at(data: &[u8], i: usize) -> Option<[u8; 16]> {
    if i.checked_add(36)? > data.len() {
        return None;
    }
    if i > 0 && is_lower_hex(data[i - 1]) {
        return None;
    }
    if !is_hex_boundary(data, i + 36) {
        return None;
    }
    if data[i + 8] != b'-' || data[i + 13] != b'-' || data[i + 18] != b'-' || data[i + 23] != b'-' {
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

fn format_hex_lower(bytes: &[u8], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0F) as usize]);
    }
}

fn format_uuid_lower(u: &[u8; 16], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (idx, &b) in u.iter().enumerate() {
        if idx == 4 || idx == 6 || idx == 8 || idx == 10 {
            out.push(b'-');
        }
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0F) as usize]);
    }
}

/// Escape literal bytes `>= 0x80` as `0xFF <byte>` without touching identifier tokens.
pub fn escape_high_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        if b >= 0x80 {
            out.push(TAG_RAW_ESC);
        }
        out.push(b);
    }
    out
}

/// Reverse [`escape_high_bytes`] safely.
pub fn unescape_high_bytes(data: &[u8], limits: &Limits) -> Result<Vec<u8>, PackError> {
    let mut out = Vec::with_capacity(data.len().min(1 << 20));
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == TAG_RAW_ESC {
            let next = *data.get(i + 1).ok_or(PackError::Truncated)?;
            out.push(next);
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
        if out.len() > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("unescape_high_bytes"));
        }
    }
    Ok(out)
}

impl IdentDict {
    /// Scan all unique chunks deterministically to build sorted `ids/1` + `objref/1` tables.
    pub fn build(
        object_shas: &[[u8; 32]],
        chunks: &[Vec<u8>],
        enable_objref: bool,
        enable_ids: bool,
    ) -> Self {
        let mut obj_sha_map = HashMap::with_capacity(object_shas.len());
        if enable_objref {
            for (i, &s) in object_shas.iter().enumerate() {
                obj_sha_map.insert(s, i as u32);
            }
        }
        let mut extra_set: BTreeSet<[u8; 32]> = BTreeSet::new();
        let mut sha1_set: BTreeSet<[u8; 20]> = BTreeSet::new();
        let mut uuid_set: BTreeSet<[u8; 16]> = BTreeSet::new();

        if enable_ids {
            for chunk in chunks {
                let data = chunk.as_slice();
                let mut i = 0usize;
                while i < data.len() {
                    if is_lower_hex(data[i]) && (i == 0 || !is_lower_hex(data[i - 1])) {
                        if let Some(s64) = parse_hex_at::<32>(data, i) {
                            if !obj_sha_map.contains_key(&s64) {
                                extra_set.insert(s64);
                            }
                            i += 64;
                            continue;
                        }
                        if let Some(s40) = parse_hex_at::<20>(data, i) {
                            sha1_set.insert(s40);
                            i += 40;
                            continue;
                        }
                        if let Some(u) = parse_uuid_at(data, i) {
                            uuid_set.insert(u);
                            i += 36;
                            continue;
                        }
                        while i < data.len() && is_lower_hex(data[i]) {
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
        }

        let extra_sha256: Vec<[u8; 32]> = extra_set.into_iter().collect();
        let sha1: Vec<[u8; 20]> = sha1_set.into_iter().collect();
        let uuids: Vec<[u8; 16]> = uuid_set.into_iter().collect();

        let extra_sha_map = extra_sha256
            .iter()
            .enumerate()
            .map(|(i, &s)| (s, i as u32))
            .collect();
        let sha1_map = sha1
            .iter()
            .enumerate()
            .map(|(i, &s)| (s, i as u32))
            .collect();
        let uuid_map = uuids
            .iter()
            .enumerate()
            .map(|(i, &u)| (u, i as u32))
            .collect();

        let n_obj = object_shas.len();
        let n_ext = extra_sha256.len();
        let n_s1 = sha1.len();
        let n_uu = uuids.len();

        Self {
            object_shas: object_shas.to_vec(),
            extra_sha256,
            sha1,
            uuids,
            obj_sha_map,
            extra_sha_map,
            sha1_map,
            uuid_map,
            obj_sha_blocks: vec![0u64; n_obj],
            extra_sha_blocks: vec![0u64; n_ext],
            sha1_blocks: vec![0u64; n_s1],
            uuid_blocks: vec![0u64; n_uu],
        }
    }

    /// Encode a raw chunk replacing `objref/1` and `ids/1` tokens and escaping bytes `>= 0x80`.
    /// Returns `(encoded, used_objref, used_ids)`.
    pub fn encode_chunk(
        &self,
        data: &[u8],
        enable_objref: bool,
        enable_ids: bool,
    ) -> (Vec<u8>, bool, bool) {
        let mut out = Vec::with_capacity(data.len());
        let mut used_objref = false;
        let mut used_ids = false;
        let mut i = 0usize;

        while i < data.len() {
            let b = data[i];
            if (enable_objref || enable_ids)
                && is_lower_hex(b)
                && (i == 0 || !is_lower_hex(data[i - 1]))
            {
                if let Some(s64) = parse_hex_at::<32>(data, i) {
                    if enable_objref {
                        if let Some(&oid) = self.obj_sha_map.get(&s64) {
                            out.push(TAG_OBJREF);
                            encode_varint_u32(oid, &mut out);
                            used_objref = true;
                            i += 64;
                            continue;
                        }
                    }
                    if enable_ids {
                        if let Some(&id) = self.extra_sha_map.get(&s64) {
                            out.push(TAG_SHA256);
                            encode_varint_u32(id, &mut out);
                            used_ids = true;
                            i += 64;
                            continue;
                        }
                    }
                }
                if enable_ids {
                    if let Some(s40) = parse_hex_at::<20>(data, i) {
                        if let Some(&id) = self.sha1_map.get(&s40) {
                            out.push(TAG_SHA1);
                            encode_varint_u32(id, &mut out);
                            used_ids = true;
                            i += 40;
                            continue;
                        }
                    }
                    if let Some(u) = parse_uuid_at(data, i) {
                        if let Some(&id) = self.uuid_map.get(&u) {
                            out.push(TAG_UUID);
                            encode_varint_u32(id, &mut out);
                            used_ids = true;
                            i += 36;
                            continue;
                        }
                    }
                }
            }
            if b >= 0x80 {
                out.push(TAG_RAW_ESC);
            }
            out.push(b);
            i += 1;
        }
        (out, used_objref, used_ids)
    }

    /// Populate per-identifier block bitmasks by scanning already-encoded (post-WRT) chunks.
    pub fn record_block_masks(&mut self, encoded_chunks: &[Vec<u8>], chunk_group_masks: &[u64]) {
        for (cid, data) in encoded_chunks.iter().enumerate() {
            let gmask = chunk_group_masks[cid];
            if gmask == 0 {
                continue;
            }
            let mut r = CursorReader::new(data);
            while r.remaining() > 0 {
                let Ok(b) = r.read_u8() else { break };
                match b {
                    TAG_RAW_ESC => {
                        let _ = r.read_u8();
                    }
                    TAG_OBJREF => {
                        if let Ok(id) = r.read_varint_u32() {
                            if let Some(slot) = self.obj_sha_blocks.get_mut(id as usize) {
                                *slot |= gmask;
                            }
                        }
                    }
                    TAG_SHA256 => {
                        if let Ok(id) = r.read_varint_u32() {
                            if let Some(slot) = self.extra_sha_blocks.get_mut(id as usize) {
                                *slot |= gmask;
                            }
                        }
                    }
                    TAG_SHA1 => {
                        if let Ok(id) = r.read_varint_u32() {
                            if let Some(slot) = self.sha1_blocks.get_mut(id as usize) {
                                *slot |= gmask;
                            }
                        }
                    }
                    TAG_UUID => {
                        if let Ok(id) = r.read_varint_u32() {
                            if let Some(slot) = self.uuid_blocks.get_mut(id as usize) {
                                *slot |= gmask;
                            }
                        }
                    }
                    0xD0..=0xF9 => {
                        // 2-byte WRT code
                        let _ = r.read_u8();
                    }
                    _ => {}
                }
            }
        }
    }

    /// Decode an `ids/1` + `objref/1` chunk safely with bounds and allocation checks.
    pub fn decode_chunk(&self, data: &[u8], limits: &Limits) -> Result<Vec<u8>, PackError> {
        let mut out = Vec::with_capacity(data.len().min(1 << 20));
        let mut r = CursorReader::new(data);
        while r.remaining() > 0 {
            let b = r.read_u8()?;
            match b {
                TAG_RAW_ESC => {
                    out.push(r.read_u8()?);
                }
                TAG_OBJREF => {
                    let id = r.read_varint_u32()? as usize;
                    let sha = self
                        .object_shas
                        .get(id)
                        .ok_or(PackError::OutOfRangeOrdinal("objref/1 ordinal"))?;
                    format_hex_lower(sha, &mut out);
                }
                TAG_SHA256 => {
                    let id = r.read_varint_u32()? as usize;
                    let sha = self
                        .extra_sha256
                        .get(id)
                        .ok_or(PackError::OutOfRangeOrdinal("ids/1 sha256 ordinal"))?;
                    format_hex_lower(sha, &mut out);
                }
                TAG_SHA1 => {
                    let id = r.read_varint_u32()? as usize;
                    let sha = self
                        .sha1
                        .get(id)
                        .ok_or(PackError::OutOfRangeOrdinal("ids/1 sha1 ordinal"))?;
                    format_hex_lower(sha, &mut out);
                }
                TAG_UUID => {
                    let id = r.read_varint_u32()? as usize;
                    let u = self
                        .uuids
                        .get(id)
                        .ok_or(PackError::OutOfRangeOrdinal("ids/1 uuid ordinal"))?;
                    format_uuid_lower(u, &mut out);
                }
                other => out.push(other),
            }
            if out.len() > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("ids/1 decode"));
            }
        }
        Ok(out)
    }

    /// Zero-vocab exact search fast-path: if `literal` contains a full SHA-256, SHA-1, or UUID,
    /// returns `Some(block_mask)` directly from the dictionary (or `Some(0)` if absent!).
    pub fn query_block_mask(&self, literal: &[u8]) -> Option<u64> {
        let mut combined: Option<u64> = None;
        let mut i = 0usize;
        while i < literal.len() {
            if is_lower_hex(literal[i]) && (i == 0 || !is_lower_hex(literal[i - 1])) {
                if let Some(s64) = parse_hex_at::<32>(literal, i) {
                    let m_obj = self
                        .obj_sha_map
                        .get(&s64)
                        .and_then(|&id| self.obj_sha_blocks.get(id as usize).copied())
                        .unwrap_or(0);
                    let m_ext = self
                        .extra_sha_map
                        .get(&s64)
                        .and_then(|&id| self.extra_sha_blocks.get(id as usize).copied())
                        .unwrap_or(0);
                    let mask = m_obj | m_ext;
                    combined = Some(combined.map_or(mask, |c| c & mask));
                    i += 64;
                    continue;
                }
                if let Some(s40) = parse_hex_at::<20>(literal, i) {
                    let mask = self
                        .sha1_map
                        .get(&s40)
                        .and_then(|&id| self.sha1_blocks.get(id as usize).copied())
                        .unwrap_or(0);
                    combined = Some(combined.map_or(mask, |c| c & mask));
                    i += 40;
                    continue;
                }
                if let Some(u) = parse_uuid_at(literal, i) {
                    let mask = self
                        .uuid_map
                        .get(&u)
                        .and_then(|&id| self.uuid_blocks.get(id as usize).copied())
                        .unwrap_or(0);
                    combined = Some(combined.map_or(mask, |c| c & mask));
                    i += 36;
                    continue;
                }
            }
            i += 1;
        }
        combined
    }

    /// Export as SQL-friendly [`IdentifierRow`] records (for `PackTables` and flat serialization).
    pub fn to_rows(&self, num_blocks: usize) -> Vec<IdentifierRow> {
        let mw = if num_blocks == 0 || num_blocks > 64 {
            0u8
        } else {
            ((num_blocks + 7) / 8) as u8
        };
        let pack_masks = |masks: &[u64]| -> Vec<u8> {
            if mw == 0 {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(masks.len() * (mw as usize));
            for &m in masks {
                out.extend_from_slice(&m.to_le_bytes()[..mw as usize]);
            }
            out
        };

        let mut rows = Vec::new();
        if !self.extra_sha256.is_empty() {
            let mut entries = Vec::with_capacity(self.extra_sha256.len() * 32);
            for s in &self.extra_sha256 {
                entries.extend_from_slice(s);
            }
            rows.push(IdentifierRow {
                kind: "sha256".to_string(),
                width: 32,
                entries,
                block_masks: pack_masks(&self.extra_sha_blocks),
                mask_width: mw,
            });
        }
        if !self.sha1.is_empty() {
            let mut entries = Vec::with_capacity(self.sha1.len() * 20);
            for s in &self.sha1 {
                entries.extend_from_slice(s);
            }
            rows.push(IdentifierRow {
                kind: "sha1".to_string(),
                width: 20,
                entries,
                block_masks: pack_masks(&self.sha1_blocks),
                mask_width: mw,
            });
        }
        if !self.uuids.is_empty() {
            let mut entries = Vec::with_capacity(self.uuids.len() * 16);
            for u in &self.uuids {
                entries.extend_from_slice(u);
            }
            rows.push(IdentifierRow {
                kind: "uuid".to_string(),
                width: 16,
                entries,
                block_masks: pack_masks(&self.uuid_blocks),
                mask_width: mw,
            });
        }
        if mw > 0 && self.obj_sha_blocks.iter().any(|&m| m != 0) {
            rows.push(IdentifierRow {
                kind: "objref_masks".to_string(),
                width: 0,
                entries: Vec::new(),
                block_masks: pack_masks(&self.obj_sha_blocks),
                mask_width: mw,
            });
        }
        rows
    }

    /// Reconstruct an [`IdentDict`] safely from SQL [`IdentifierRow`] records + object SHAs.
    pub fn from_rows(
        rows: &[IdentifierRow],
        object_shas: &[[u8; 32]],
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let mut dict = Self {
            object_shas: object_shas.to_vec(),
            obj_sha_blocks: vec![0u64; object_shas.len()],
            ..Default::default()
        };
        for (i, &s) in object_shas.iter().enumerate() {
            dict.obj_sha_map.insert(s, i as u32);
        }

        let unpack_masks = |bytes: &[u8], mw: u8, expected: usize| -> Result<Vec<u64>, PackError> {
            if mw == 0 || bytes.is_empty() {
                return Ok(vec![0u64; expected]);
            }
            if mw > 8 {
                return Err(PackError::CorruptData("identifier mask_width > 8".into()));
            }
            let w = mw as usize;
            if bytes.len() != expected.saturating_mul(w) {
                return Err(PackError::CorruptData(
                    "identifier block_masks length mismatch".into(),
                ));
            }
            let mut out = Vec::with_capacity(expected);
            for chunk in bytes.chunks_exact(w) {
                let mut buf = [0u8; 8];
                buf[..w].copy_from_slice(chunk);
                out.push(u64::from_le_bytes(buf));
            }
            Ok(out)
        };

        for row in rows {
            if row.entries.len() > limits.max_table_len
                || row.block_masks.len() > limits.max_table_len
            {
                return Err(PackError::AllocationLimitExceeded("identifier row"));
            }
            match row.kind.as_str() {
                "sha256" => {
                    if row.width != 32 || row.entries.len() % 32 != 0 {
                        return Err(PackError::CorruptData(
                            "invalid sha256 identifier table".into(),
                        ));
                    }
                    let count = row.entries.len() / 32;
                    dict.extra_sha256.reserve(count);
                    for (i, c) in row.entries.chunks_exact(32).enumerate() {
                        let mut s = [0u8; 32];
                        s.copy_from_slice(c);
                        dict.extra_sha_map.insert(s, i as u32);
                        dict.extra_sha256.push(s);
                    }
                    dict.extra_sha_blocks = unpack_masks(&row.block_masks, row.mask_width, count)?;
                }
                "sha1" => {
                    if row.width != 20 || row.entries.len() % 20 != 0 {
                        return Err(PackError::CorruptData(
                            "invalid sha1 identifier table".into(),
                        ));
                    }
                    let count = row.entries.len() / 20;
                    dict.sha1.reserve(count);
                    for (i, c) in row.entries.chunks_exact(20).enumerate() {
                        let mut s = [0u8; 20];
                        s.copy_from_slice(c);
                        dict.sha1_map.insert(s, i as u32);
                        dict.sha1.push(s);
                    }
                    dict.sha1_blocks = unpack_masks(&row.block_masks, row.mask_width, count)?;
                }
                "uuid" => {
                    if row.width != 16 || row.entries.len() % 16 != 0 {
                        return Err(PackError::CorruptData(
                            "invalid uuid identifier table".into(),
                        ));
                    }
                    let count = row.entries.len() / 16;
                    dict.uuids.reserve(count);
                    for (i, c) in row.entries.chunks_exact(16).enumerate() {
                        let mut u = [0u8; 16];
                        u.copy_from_slice(c);
                        dict.uuid_map.insert(u, i as u32);
                        dict.uuids.push(u);
                    }
                    dict.uuid_blocks = unpack_masks(&row.block_masks, row.mask_width, count)?;
                }
                "objref_masks" => {
                    dict.obj_sha_blocks =
                        unpack_masks(&row.block_masks, row.mask_width, object_shas.len())?;
                }
                other => {
                    return Err(PackError::CorruptData(format!(
                        "unknown identifier table kind: {other}"
                    )));
                }
            }
        }
        Ok(dict)
    }
}
