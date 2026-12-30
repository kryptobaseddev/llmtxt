//! Pluggable unwrap stages: `b64/1`, `zip/1`, and `deflate/1`.
//!
//! Supports recursive nesting up to [`Limits::max_unwrap_depth`] (default 4) and
//! strictly enforces [`Limits::max_unwrap_expanded`] to block zip-bomb payloads.
//!
//! `deflate/1` recipes:
//! - `DeflateRecipe::Zlib { level }` (`0x01`): stock zlib raw DEFLATE (`wbits=-15, memLevel=8`, requires `pack-zlib`).
//! - `DeflateRecipe::Preflate { corrections }` (`0x02`): pure-Rust `preflate-rs` correction stream (requires `pack-preflate`).
//! - Any member that cannot be reproduced bit-for-bit stays verbatim in the ZIP skeleton (pass-through).
//!
//! Every unwrap is accepted only if running its inverse at pack time reproduces the
//! exact input bytes.

use crate::pack::error::{
    AllocBudget, CursorReader, Limits, PackError, checked_vec_capacity, encode_len_prefixed,
    encode_varint_u32,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::io::Read;

/// Recipe explaining how to reconstruct a single ZIP DEFLATE stream bit-for-bit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeflateRecipe {
    /// Stock zlib raw deflate (`level` in `1..=9`, `mem_level = 8`, `wbits = -15`).
    Zlib { level: u8 },
    /// Pure-Rust `preflate-rs` correction stream (handles arbitrary DEFLATE encoders).
    Preflate { corrections: Vec<u8> },
}

/// One extracted DEFLATE member inside a [`ZipUnwrapNode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipMemberRecipe {
    /// Byte offset inside `zip_skeleton` where the reconstructed DEFLATE stream is spliced.
    pub skeleton_offset: u32,
    /// Original compressed DEFLATE length (checked on decode).
    pub comp_len: u32,
    /// Deterministic reconstruction recipe.
    pub recipe: DeflateRecipe,
    /// Index into the object's extracted payload array (which may itself be recursively unwrapped).
    pub payload_idx: u32,
}

/// A peeled Base64-ZIP (or raw ZIP when `is_base64 == false`) span inside an object or payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipUnwrapNode {
    /// Byte offset inside the parent skeleton where this span was excised.
    pub parent_offset: u32,
    /// Whether the ZIP bytes were canonical Base64-encoded (`b64/1` + `zip/1`).
    pub is_base64: bool,
    /// ZIP bytes with matched DEFLATE member streams excised.
    pub zip_skeleton: Vec<u8>,
    /// Extracted DEFLATE members in ascending `skeleton_offset` order.
    pub members: Vec<ZipMemberRecipe>,
}

/// Recursive unwrap tree for one payload layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwrapLayer {
    /// Skeleton bytes with unwrapped spans excised.
    pub skeleton: Vec<u8>,
    /// Unwrapped ZIP nodes spliced back into `skeleton` on decode.
    pub nodes: Vec<ZipUnwrapNode>,
    /// Child layers (one per extracted DEFLATE member across `nodes`, recursively unwrapped).
    pub children: Vec<UnwrapLayer>,
}

impl UnwrapLayer {
    /// Returns true if any unwrap occurred at this layer or any child layer.
    pub fn has_unwraps(&self) -> bool {
        !self.nodes.is_empty()
    }

    /// Collect all leaf/skeleton byte slices in deterministic traversal order (for chunking/dedup).
    pub fn collect_slices<'a>(&'a self, out: &mut Vec<&'a [u8]>) {
        out.push(self.skeleton.as_slice());
        for n in &self.nodes {
            out.push(n.zip_skeleton.as_slice());
        }
        for c in &self.children {
            c.collect_slices(out);
        }
    }

    /// Collect stage IDs actually used by this unwrap tree.
    pub fn used_stages(&self, has_b64: &mut bool, has_zip: &mut bool, has_deflate: &mut bool) {
        for n in &self.nodes {
            if n.is_base64 {
                *has_b64 = true;
            }
            *has_zip = true;
            if !n.members.is_empty() {
                *has_deflate = true;
            }
        }
        for c in &self.children {
            c.used_stages(has_b64, has_zip, has_deflate);
        }
    }
}

/// Compact recipe tree referencing chunk/slice indices instead of owning payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUnwrapTree {
    /// Index into the object's stored slice list for `skeleton`.
    pub skeleton_slice_idx: u32,
    /// Nodes with `zip_skeleton` stored as a slice index.
    pub nodes: Vec<StoredZipNode>,
    /// Child unwrap trees corresponding 1:1 with member `payload_idx`.
    pub children: Vec<StoredUnwrapTree>,
}

/// Stored form of [`ZipUnwrapNode`] referencing its skeleton slice by index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredZipNode {
    pub parent_offset: u32,
    pub is_base64: bool,
    pub zip_skeleton_slice_idx: u32,
    pub members: Vec<ZipMemberRecipe>,
}

impl StoredUnwrapTree {
    /// Encode tree deterministically into `out`.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        encode_varint_u32(self.skeleton_slice_idx, out);
        encode_varint_u32(self.nodes.len() as u32, out);
        for n in &self.nodes {
            encode_varint_u32(n.parent_offset, out);
            out.push(u8::from(n.is_base64));
            encode_varint_u32(n.zip_skeleton_slice_idx, out);
            encode_varint_u32(n.members.len() as u32, out);
            for m in &n.members {
                encode_varint_u32(m.skeleton_offset, out);
                encode_varint_u32(m.comp_len, out);
                encode_varint_u32(m.payload_idx, out);
                match &m.recipe {
                    DeflateRecipe::Zlib { level } => {
                        out.push(0x01);
                        out.push(*level);
                    }
                    DeflateRecipe::Preflate { corrections } => {
                        out.push(0x02);
                        encode_len_prefixed(corrections, out);
                    }
                }
            }
        }
        encode_varint_u32(self.children.len() as u32, out);
        for c in &self.children {
            c.encode(out);
        }
    }

    /// Decode tree safely with recursion depth and cumulative allocation bounds.
    pub(crate) fn decode(
        r: &mut CursorReader<'_>,
        limits: &Limits,
        depth: usize,
        budget: &mut AllocBudget,
    ) -> Result<Self, PackError> {
        if depth > limits.max_unwrap_depth {
            return Err(PackError::AllocationLimitExceeded("unwrap depth"));
        }
        let skeleton_slice_idx = r.read_varint_u32()?;
        let n_nodes = r.read_varint_u32()? as usize;
        budget.charge_vec::<StoredZipNode>(n_nodes, "unwrap nodes")?;
        let mut nodes = checked_vec_capacity(n_nodes, 4096, r.remaining(), 4, "unwrap nodes")?;
        for _ in 0..n_nodes {
            let parent_offset = r.read_varint_u32()?;
            let is_base64 = r.read_u8()? != 0;
            let zip_skeleton_slice_idx = r.read_varint_u32()?;
            let n_mem = r.read_varint_u32()? as usize;
            budget.charge_vec::<ZipMemberRecipe>(n_mem, "unwrap members")?;
            let mut members =
                checked_vec_capacity(n_mem, 65_536, r.remaining(), 4, "unwrap members")?;
            for _ in 0..n_mem {
                let skeleton_offset = r.read_varint_u32()?;
                let comp_len = r.read_varint_u32()?;
                let payload_idx = r.read_varint_u32()?;
                let rkind = r.read_u8()?;
                let recipe = match rkind {
                    0x01 => DeflateRecipe::Zlib {
                        level: r.read_u8()?,
                    },
                    0x02 => {
                        let corr = r.read_len_prefixed_bytes(
                            limits.max_unwrap_expanded,
                            "preflate corrections",
                        )?;
                        budget.charge(corr.len(), "preflate corrections")?;
                        DeflateRecipe::Preflate {
                            corrections: corr.to_vec(),
                        }
                    }
                    other => {
                        return Err(PackError::StageDecodeFailed(format!(
                            "unknown deflate/1 recipe kind 0x{other:02x}"
                        )));
                    }
                };
                members.push(ZipMemberRecipe {
                    skeleton_offset,
                    comp_len,
                    recipe,
                    payload_idx,
                });
            }
            nodes.push(StoredZipNode {
                parent_offset,
                is_base64,
                zip_skeleton_slice_idx,
                members,
            });
        }
        let n_children = r.read_varint_u32()? as usize;
        budget.charge_vec::<StoredUnwrapTree>(n_children, "unwrap children")?;
        let mut children =
            checked_vec_capacity(n_children, 65_536, r.remaining(), 3, "unwrap children")?;
        for _ in 0..n_children {
            children.push(Self::decode(r, limits, depth + 1, budget)?);
        }
        Ok(Self {
            skeleton_slice_idx,
            nodes,
            children,
        })
    }

    /// Skip and validate an encoded tree without allocating nodes (used by streaming/paged open).
    pub(crate) fn skip_validate(
        r: &mut CursorReader<'_>,
        limits: &Limits,
        depth: usize,
    ) -> Result<(), PackError> {
        if depth > limits.max_unwrap_depth {
            return Err(PackError::AllocationLimitExceeded("unwrap depth"));
        }
        let _skeleton_slice_idx = r.read_varint_u32()?;
        let n_nodes = r.read_varint_u32()? as usize;
        if n_nodes > 4096 {
            return Err(PackError::AllocationLimitExceeded("unwrap nodes"));
        }
        for _ in 0..n_nodes {
            let _parent_offset = r.read_varint_u32()?;
            let _is_base64 = r.read_u8()?;
            let _zip_skeleton_slice_idx = r.read_varint_u32()?;
            let n_mem = r.read_varint_u32()? as usize;
            if n_mem > 65_536 {
                return Err(PackError::AllocationLimitExceeded("unwrap members"));
            }
            for _ in 0..n_mem {
                let _skeleton_offset = r.read_varint_u32()?;
                let _comp_len = r.read_varint_u32()?;
                let _payload_idx = r.read_varint_u32()?;
                let rkind = r.read_u8()?;
                match rkind {
                    0x01 => {
                        let _ = r.read_u8()?;
                    }
                    0x02 => {
                        let _ = r.read_len_prefixed_bytes(
                            limits.max_unwrap_expanded,
                            "preflate corrections",
                        )?;
                    }
                    other => {
                        return Err(PackError::StageDecodeFailed(format!(
                            "unknown deflate/1 recipe kind 0x{other:02x}"
                        )));
                    }
                }
            }
        }
        let n_children = r.read_varint_u32()? as usize;
        if n_children > 65_536 {
            return Err(PackError::AllocationLimitExceeded("unwrap children"));
        }
        for _ in 0..n_children {
            Self::skip_validate(r, limits, depth + 1)?;
        }
        Ok(())
    }

    /// Reconstruct exact original bytes from a slice resolver and [`Limits`].
    pub fn reconstruct(
        &self,
        slices: &[Vec<u8>],
        limits: &Limits,
        depth: usize,
        budget: &mut usize,
    ) -> Result<Vec<u8>, PackError> {
        if depth > limits.max_unwrap_depth {
            return Err(PackError::AllocationLimitExceeded("unwrap depth"));
        }
        let skel = slices
            .get(self.skeleton_slice_idx as usize)
            .ok_or(PackError::OutOfRangeOrdinal("unwrap skeleton slice"))?;
        let charge = |budget: &mut usize, n: usize| -> Result<(), PackError> {
            *budget = budget
                .checked_sub(n)
                .ok_or(PackError::AllocationLimitExceeded("unwrap reconstruct"))?;
            Ok(())
        };
        if self.nodes.is_empty() {
            charge(budget, skel.len())?;
            if skel.len() > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("unwrap output"));
            }
            return Ok(skel.clone());
        }

        let mut out = Vec::with_capacity(skel.len().min(limits.max_object_len));
        let mut cur = 0usize;
        for node in &self.nodes {
            let off = node.parent_offset as usize;
            if off < cur || off > skel.len() {
                return Err(PackError::OutOfRangeOrdinal("unwrap parent_offset"));
            }
            let prefix_len = off - cur;
            charge(budget, prefix_len)?;
            if out.len().saturating_add(prefix_len) > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("unwrap output"));
            }
            out.extend_from_slice(&skel[cur..off]);

            let zskel = slices
                .get(node.zip_skeleton_slice_idx as usize)
                .ok_or(PackError::OutOfRangeOrdinal("unwrap zip skeleton slice"))?;
            let mut zip_buf = Vec::with_capacity(zskel.len().min(limits.max_object_len));
            let mut zc = 0usize;
            for m in &node.members {
                let so = m.skeleton_offset as usize;
                if so < zc || so > zskel.len() {
                    return Err(PackError::OutOfRangeOrdinal("unwrap zip skeleton_offset"));
                }
                let zpart_len = so - zc;
                charge(budget, zpart_len)?;
                if zip_buf.len().saturating_add(zpart_len) > limits.max_object_len {
                    return Err(PackError::AllocationLimitExceeded("unwrap zip_buf"));
                }
                zip_buf.extend_from_slice(&zskel[zc..so]);
                let child = self
                    .children
                    .get(m.payload_idx as usize)
                    .ok_or(PackError::OutOfRangeOrdinal("unwrap child payload"))?;
                let plain = child.reconstruct(slices, limits, depth + 1, budget)?;
                let comp = recompress_deflate(&plain, &m.recipe, limits)?;
                if comp.len() != m.comp_len as usize {
                    return Err(PackError::StageDecodeFailed(format!(
                        "deflate/1 length mismatch: {} != {}",
                        comp.len(),
                        m.comp_len
                    )));
                }
                charge(budget, comp.len())?;
                if zip_buf.len().saturating_add(comp.len()) > limits.max_object_len {
                    return Err(PackError::AllocationLimitExceeded("unwrap zip_buf"));
                }
                zip_buf.extend_from_slice(&comp);
                zc = so;
            }
            let ztail_len = zskel.len() - zc;
            charge(budget, ztail_len)?;
            if zip_buf.len().saturating_add(ztail_len) > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("unwrap zip_buf"));
            }
            zip_buf.extend_from_slice(&zskel[zc..]);

            if node.is_base64 {
                let enc_len = zip_buf.len().div_ceil(3).saturating_mul(4);
                charge(budget, enc_len)?;
                if out.len().saturating_add(enc_len) > limits.max_object_len {
                    return Err(PackError::AllocationLimitExceeded("unwrap output"));
                }
                let encoded = B64.encode(&zip_buf);
                out.extend_from_slice(encoded.as_bytes());
            } else {
                charge(budget, zip_buf.len())?;
                if out.len().saturating_add(zip_buf.len()) > limits.max_object_len {
                    return Err(PackError::AllocationLimitExceeded("unwrap output"));
                }
                out.extend_from_slice(&zip_buf);
            }
            cur = off;
        }
        let tail_len = skel.len() - cur;
        charge(budget, tail_len)?;
        if out.len().saturating_add(tail_len) > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("unwrap output"));
        }
        out.extend_from_slice(&skel[cur..]);
        Ok(out)
    }
}

/// Convert an [`UnwrapLayer`] into its flat slice array + [`StoredUnwrapTree`].
pub fn flatten_unwrap_layer(
    layer: &UnwrapLayer,
    out_slices: &mut Vec<Vec<u8>>,
) -> StoredUnwrapTree {
    let skeleton_slice_idx = out_slices.len() as u32;
    out_slices.push(layer.skeleton.clone());
    let mut nodes = Vec::with_capacity(layer.nodes.len());
    for n in &layer.nodes {
        let zip_skeleton_slice_idx = out_slices.len() as u32;
        out_slices.push(n.zip_skeleton.clone());
        nodes.push(StoredZipNode {
            parent_offset: n.parent_offset,
            is_base64: n.is_base64,
            zip_skeleton_slice_idx,
            members: n.members.clone(),
        });
    }
    let mut children = Vec::with_capacity(layer.children.len());
    for c in &layer.children {
        children.push(flatten_unwrap_layer(c, out_slices));
    }
    StoredUnwrapTree {
        skeleton_slice_idx,
        nodes,
        children,
    }
}

#[inline]
fn is_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='
}

/// Attempt to recursively unwrap Base64-ZIP or raw ZIP DEFLATE payloads from `data`.
/// Always verifies exact inverse round-trip before returning unwrapped nodes.
pub fn unwrap_recursive(data: &[u8], limits: &Limits) -> UnwrapLayer {
    let mut budget = limits.max_unwrap_expanded;
    let layer = unwrap_at_depth(data, limits, 0, &mut budget);
    if !layer.has_unwraps() {
        return layer;
    }
    // Pack-time self-verification invariant: accept only if inverse reproduces `data` bit-for-bit!
    let mut slices = Vec::new();
    let tree = flatten_unwrap_layer(&layer, &mut slices);
    let mut verify_budget = limits.max_unwrap_expanded.saturating_mul(2);
    match tree.reconstruct(&slices, limits, 0, &mut verify_budget) {
        Ok(rebuilt) if rebuilt == data => layer,
        _ => UnwrapLayer {
            skeleton: data.to_vec(),
            nodes: Vec::new(),
            children: Vec::new(),
        },
    }
}

fn unwrap_at_depth(data: &[u8], limits: &Limits, depth: usize, budget: &mut usize) -> UnwrapLayer {
    if depth >= limits.max_unwrap_depth || data.len() < 64 {
        return UnwrapLayer {
            skeleton: data.to_vec(),
            nodes: Vec::new(),
            children: Vec::new(),
        };
    }

    // Case 1: Raw binary ZIP object starting directly with PK\x03\x04
    if data.starts_with(b"PK\x03\x04")
        && let Some((zip_skel, members, payloads)) = unwrap_zip_bytes(data, limits, budget)
    {
        let children = payloads
            .iter()
            .map(|p| unwrap_at_depth(p, limits, depth + 1, budget))
            .collect();
        return UnwrapLayer {
            skeleton: Vec::new(),
            nodes: vec![ZipUnwrapNode {
                parent_offset: 0,
                is_base64: false,
                zip_skeleton: zip_skel,
                members,
            }],
            children,
        };
    }

    // Case 2: Embedded canonical Base64-ZIP spans (`UEsDB...`)
    if memchr::memmem::find(data, b"UEsDB").is_none() {
        return UnwrapLayer {
            skeleton: data.to_vec(),
            nodes: Vec::new(),
            children: Vec::new(),
        };
    }

    let mut skeleton = Vec::with_capacity(data.len());
    let mut nodes = Vec::new();
    let mut children = Vec::new();
    let mut cursor = 0usize;
    let finder = memchr::memmem::Finder::new(b"UEsDB");

    while let Some(rel) = finder.find(&data[cursor..]) {
        let start = cursor + rel;
        let mut end = start;
        while end < data.len() && is_b64_byte(data[end]) {
            end += 1;
        }
        let span = &data[start..end];
        if span.len() >= 128
            && span.len() % 4 == 0
            && let Ok(zip_bytes) = B64.decode(span)
            && B64.encode(&zip_bytes).as_bytes() == span
            && let Some((zip_skel, mut members, payloads)) =
                unwrap_zip_bytes(&zip_bytes, limits, budget)
        {
            let base_child_idx = children.len() as u32;
            for m in &mut members {
                m.payload_idx += base_child_idx;
            }
            for p in payloads {
                children.push(unwrap_at_depth(&p, limits, depth + 1, budget));
            }
            skeleton.extend_from_slice(&data[cursor..start]);
            let parent_offset = skeleton.len() as u32;
            nodes.push(ZipUnwrapNode {
                parent_offset,
                is_base64: true,
                zip_skeleton: zip_skel,
                members,
            });
            cursor = end;
            continue;
        }
        skeleton.extend_from_slice(&data[cursor..start + 5]);
        cursor = start + 5;
    }
    skeleton.extend_from_slice(&data[cursor..]);

    UnwrapLayer {
        skeleton,
        nodes,
        children,
    }
}

type ZipUnwrapParts = (Vec<u8>, Vec<ZipMemberRecipe>, Vec<Vec<u8>>);

/// Parse ZIP Central Directory and extract all reproducible DEFLATE members.
fn unwrap_zip_bytes(zip: &[u8], limits: &Limits, budget: &mut usize) -> Option<ZipUnwrapParts> {
    let spans = find_zip_deflate_spans(zip)?;
    let mut zip_skel = Vec::with_capacity(zip.len());
    let mut members = Vec::new();
    let mut payloads = Vec::new();
    let mut cur = 0usize;

    for (ds, de, uncomp_sz) in spans {
        if uncomp_sz > *budget || uncomp_sz > limits.max_object_len {
            continue;
        }
        let orig_comp = &zip[ds..de];
        if let Some((plain, recipe)) = try_extract_deflate(orig_comp, uncomp_sz, limits) {
            if plain.len() > *budget {
                continue;
            }
            *budget -= plain.len();
            zip_skel.extend_from_slice(&zip[cur..ds]);
            let skel_off = zip_skel.len() as u32;
            let pidx = payloads.len() as u32;
            payloads.push(plain);
            members.push(ZipMemberRecipe {
                skeleton_offset: skel_off,
                comp_len: orig_comp.len() as u32,
                recipe,
                payload_idx: pidx,
            });
            cur = de;
        }
    }
    if members.is_empty() {
        return None;
    }
    zip_skel.extend_from_slice(&zip[cur..]);
    Some((zip_skel, members, payloads))
}

fn find_zip_deflate_spans(zip: &[u8]) -> Option<Vec<(usize, usize, usize)>> {
    if zip.len() < 22 {
        return None;
    }
    let min_pos = zip.len().saturating_sub(65_557);
    let mut eocd_pos = None;
    for pos in (min_pos..=zip.len() - 22).rev() {
        if &zip[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([zip[pos + 20], zip[pos + 21]]) as usize;
            if pos + 22 + comment_len == zip.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos?;
    let total_entries = u16::from_le_bytes([zip[eocd + 10], zip[eocd + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        zip[eocd + 12],
        zip[eocd + 13],
        zip[eocd + 14],
        zip[eocd + 15],
    ]) as usize;
    let cd_off = u32::from_le_bytes([
        zip[eocd + 16],
        zip[eocd + 17],
        zip[eocd + 18],
        zip[eocd + 19],
    ]) as usize;
    if cd_off.checked_add(cd_size)? > zip.len() {
        return None;
    }

    let mut spans = Vec::new();
    let mut p = cd_off;
    for _ in 0..total_entries {
        if p.checked_add(46)? > zip.len() || &zip[p..p + 4] != b"PK\x01\x02" {
            return None;
        }
        let flags = u16::from_le_bytes([zip[p + 8], zip[p + 9]]);
        let method = u16::from_le_bytes([zip[p + 10], zip[p + 11]]);
        let comp_size =
            u32::from_le_bytes([zip[p + 20], zip[p + 21], zip[p + 22], zip[p + 23]]) as usize;
        let uncomp_size =
            u32::from_le_bytes([zip[p + 24], zip[p + 25], zip[p + 26], zip[p + 27]]) as usize;
        let name_len = u16::from_le_bytes([zip[p + 28], zip[p + 29]]) as usize;
        let extra_len = u16::from_le_bytes([zip[p + 30], zip[p + 31]]) as usize;
        let comment_len = u16::from_le_bytes([zip[p + 32], zip[p + 33]]) as usize;
        let lfh_off =
            u32::from_le_bytes([zip[p + 42], zip[p + 43], zip[p + 44], zip[p + 45]]) as usize;
        p = p.checked_add(46 + name_len + extra_len + comment_len)?;

        // Skip encrypted entries, non-DEFLATE, and tiny streams
        if (flags & 1) != 0 || method != 8 || comp_size < 48 {
            continue;
        }
        if lfh_off.checked_add(30)? > zip.len() || &zip[lfh_off..lfh_off + 4] != b"PK\x03\x04" {
            return None;
        }
        let lfh_name_len = u16::from_le_bytes([zip[lfh_off + 26], zip[lfh_off + 27]]) as usize;
        let lfh_extra_len = u16::from_le_bytes([zip[lfh_off + 28], zip[lfh_off + 29]]) as usize;
        let data_start = lfh_off.checked_add(30 + lfh_name_len + lfh_extra_len)?;
        let data_end = data_start.checked_add(comp_size)?;
        if data_end > zip.len() {
            return None;
        }
        spans.push((data_start, data_end, uncomp_size));
    }

    spans.sort_by_key(|s| s.0);
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return None;
        }
    }
    Some(spans)
}

fn inflate_raw_bounded(comp: &[u8], limit: usize) -> Option<Vec<u8>> {
    let dec = flate2::read::DeflateDecoder::new(comp);
    let mut out = Vec::new();
    dec.take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)
        .ok()?;
    if out.len() > limit {
        return None;
    }
    Some(out)
}

#[cfg(feature = "pack-zlib")]
fn deflate_raw_zlib(plain: &[u8], level: u8) -> Result<Vec<u8>, PackError> {
    use flate2::{Compress, Compression, FlushCompress, Status};
    let mut c = Compress::new_with_window_bits(Compression::new(level as u32), false, 15);
    let mut out = Vec::with_capacity(plain.len().min(65_536) + 64);
    let mut in_pos = 0usize;
    let mut buf = [0u8; 32_768];
    loop {
        let before_in = c.total_in();
        let before_out = c.total_out();
        let flush = if in_pos >= plain.len() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = c
            .compress(&plain[in_pos..], &mut buf, flush)
            .map_err(|e| PackError::StageDecodeFailed(format!("zlib deflate: {e}")))?;
        in_pos += (c.total_in() - before_in) as usize;
        let written = (c.total_out() - before_out) as usize;
        out.extend_from_slice(&buf[..written]);
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if written == 0 && in_pos >= plain.len() && flush == FlushCompress::Finish {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn try_extract_deflate(
    orig_comp: &[u8],
    expected_uncomp: usize,
    limits: &Limits,
) -> Option<(Vec<u8>, DeflateRecipe)> {
    let limit = limits
        .max_object_len
        .min(expected_uncomp.saturating_add(64));
    let plain = inflate_raw_bounded(orig_comp, limit)?;

    // 1. Prefer 2-byte stock zlib recipe when pack-zlib is enabled and matches bit-for-bit!
    #[cfg(feature = "pack-zlib")]
    {
        for &lvl in &[6u8, 5, 1, 4, 8, 3, 7, 9, 2] {
            if let Ok(cand) = deflate_raw_zlib(&plain, lvl)
                && cand == orig_comp
            {
                return Some((plain, DeflateRecipe::Zlib { level: lvl }));
            }
        }
    }

    // 2. Fallback to pure-Rust preflate-rs for ANY arbitrary DEFLATE encoder!
    #[cfg(feature = "pack-preflate")]
    {
        let cfg = preflate_rs::PreflateConfig {
            plain_text_limit: limit,
            verify_compression: true,
            ..Default::default()
        };
        if let Ok((res, ptext)) = preflate_rs::preflate_whole_deflate_stream(orig_comp, &cfg) {
            let plain_bytes = ptext.text().to_vec();
            let corr = res.corrections;
            // Accept only if correction overhead is smaller than storing compressed bytes directly
            if corr.len() < orig_comp.len() / 2
                && let Ok(rebuilt) = preflate_rs::recreate_whole_deflate_stream(&plain_bytes, &corr)
                && rebuilt == orig_comp
            {
                return Some((plain_bytes, DeflateRecipe::Preflate { corrections: corr }));
            }
        }
    }

    let _ = plain;
    None
}

fn recompress_deflate(
    plain: &[u8],
    recipe: &DeflateRecipe,
    _limits: &Limits,
) -> Result<Vec<u8>, PackError> {
    match recipe {
        DeflateRecipe::Zlib { level } => {
            #[cfg(feature = "pack-zlib")]
            {
                deflate_raw_zlib(plain, *level)
            }
            #[cfg(not(feature = "pack-zlib"))]
            {
                let _ = (plain, level);
                Err(PackError::UnknownStage(
                    "deflate/1(zlib requires pack-zlib feature)".to_string(),
                ))
            }
        }
        DeflateRecipe::Preflate { corrections } => {
            #[cfg(feature = "pack-preflate")]
            {
                preflate_rs::recreate_whole_deflate_stream(plain, corrections)
                    .map_err(|e| PackError::StageDecodeFailed(format!("preflate recreate: {e}")))
            }
            #[cfg(not(feature = "pack-preflate"))]
            {
                let _ = (plain, corrections);
                Err(PackError::UnknownStage(
                    "deflate/1(preflate requires pack-preflate feature)".to_string(),
                ))
            }
        }
    }
}
