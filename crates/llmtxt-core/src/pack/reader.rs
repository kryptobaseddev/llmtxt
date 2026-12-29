//! Safe, verified LTXP v2 [`PackReader`].
//!
//! Opens from either a flat-file `&[u8]` or SQL-backed [`PackTables`].
//! - Validates every stage id and codec id against its registries (never guesses on unknown ids).
//! - Verifies block SHA-256 on every block decompression.
//! - Verifies object SHA-256 on EVERY restored object (both packed and external [`Source`] objects).
//! - Supports exact substring search across both packed and external objects.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::{CODEC_ZSTD_1, CodecRegistry};
use crate::pack::error::{Limits, PackError, sha256_bytes};
use crate::pack::ids::{IdentDict, unescape_high_bytes};
use crate::pack::search::VocabFreeHybridIndex;
use crate::pack::stage::{STAGE_DERIVE_1, Source, StageRegistry};
use crate::pack::tables::{PackTables, ReferenceRow};
use crate::pack::wrt::WrtDict;
use memchr::memmem::Finder;
use std::collections::HashMap;

/// A SHA-256-verified `(digest, raw_bytes)` object entry returned by batch reads.
pub type VerifiedObject = ([u8; 32], Vec<u8>);

/// Verified reader for LTXP v2 packs (pure bytes-in, bytes-out; zero I/O).
pub struct PackReader {
    pub(crate) tables: PackTables,
    pub(crate) codecs: CodecRegistry,
    pub(crate) stages: StageRegistry,
    pub(crate) limits: Limits,
    pub(crate) sha_to_obj: HashMap<[u8; 32], usize>,
    pub(crate) obj_to_ref: HashMap<u32, usize>,
    pub(crate) pack_groups: Vec<Vec<usize>>,
    pub(crate) ext_groups: Vec<Vec<usize>>,
    pub(crate) ident_dict: Option<IdentDict>,
    pub(crate) wrt_dict: Option<WrtDict>,
    pub(crate) has_ident_encoding: bool,
    pub(crate) has_wrt_encoding: bool,
    pub(crate) pack_search: Option<VocabFreeHybridIndex>,
    pub(crate) ext_search: Option<VocabFreeHybridIndex>,
    pub(crate) block_cache: HashMap<u32, Vec<u8>>,
    pub(crate) chunk_cache: HashMap<u32, Vec<u8>>,
    pub(crate) ext_cache: HashMap<usize, Vec<u8>>,
    pub(crate) blocks_decoded: usize,
}

impl PackReader {
    /// Open and validate a flat-file LTXP v2 byte slice with default registries and limits.
    pub fn from_flat(bytes: &[u8]) -> Result<Self, PackError> {
        Self::from_flat_with(
            bytes,
            CodecRegistry::default(),
            StageRegistry::default(),
            Limits::default(),
        )
    }

    /// Open and validate a flat-file LTXP v2 byte slice with custom registries and [`Limits`].
    pub fn from_flat_with(
        bytes: &[u8],
        codecs: CodecRegistry,
        stages: StageRegistry,
        limits: Limits,
    ) -> Result<Self, PackError> {
        let tables = PackTables::from_flat_bytes(bytes, &codecs, &limits)?;
        Self::from_tables_with(tables, codecs, stages, limits)
    }

    /// Open and validate from SQL-loaded [`PackTables`] with default registries and limits.
    pub fn from_tables(tables: PackTables) -> Result<Self, PackError> {
        Self::from_tables_with(
            tables,
            CodecRegistry::default(),
            StageRegistry::default(),
            Limits::default(),
        )
    }

    /// Open and validate from SQL-loaded [`PackTables`] with custom registries and [`Limits`].
    pub fn from_tables_with(
        tables: PackTables,
        codecs: CodecRegistry,
        stages: StageRegistry,
        limits: Limits,
    ) -> Result<Self, PackError> {
        if tables.objects.len() > limits.max_objects {
            return Err(PackError::AllocationLimitExceeded("objects"));
        }
        if tables.blocks.len() > limits.max_blocks {
            return Err(PackError::AllocationLimitExceeded("blocks"));
        }
        if tables.chunks.len() > limits.max_chunks {
            return Err(PackError::AllocationLimitExceeded("chunks"));
        }

        // Verify chunk bounds
        for c in &tables.chunks {
            let blk = tables
                .blocks
                .get(c.block_id as usize)
                .ok_or(PackError::OutOfRangeOrdinal("chunk block_id"))?;
            let end = c
                .offset
                .checked_add(c.len)
                .ok_or(PackError::OutOfRangeOrdinal("chunk offset+len"))?;
            if end > blk.raw_len {
                return Err(PackError::OutOfRangeOrdinal("chunk exceeds block"));
            }
        }

        let mut sha_to_obj = HashMap::with_capacity(tables.objects.len());
        let mut all_shas = Vec::with_capacity(tables.objects.len());
        let mut pack_groups: Vec<Vec<usize>> = vec![Vec::new(); tables.blocks.len().max(1)];

        for (i, o) in tables.objects.iter().enumerate() {
            sha_to_obj.insert(o.sha256, i);
            all_shas.push(o.sha256);
            if !o.stages.iter().any(|s| s == STAGE_DERIVE_1) {
                let b = o.block as usize;
                if b >= pack_groups.len() {
                    return Err(PackError::OutOfRangeOrdinal("object primary block"));
                }
                pack_groups[b].push(i);
            }
            for sl in &o.slice_chunks {
                for cr in sl {
                    match *cr {
                        ChunkRef::Local(cid) => {
                            if (cid as usize) >= tables.chunks.len() {
                                return Err(PackError::OutOfRangeOrdinal("object chunk_id"));
                            }
                        }
                        ChunkRef::BorrowedExternal { ext_obj_idx, .. } => {
                            if (ext_obj_idx as usize) >= tables.references.len() {
                                return Err(PackError::OutOfRangeOrdinal(
                                    "object borrowed external ordinal",
                                ));
                            }
                        }
                    }
                }
            }
        }

        let mut obj_to_ref = HashMap::with_capacity(tables.references.len());
        let mut max_eg = 0usize;
        for (ri, rf) in tables.references.iter().enumerate() {
            if (rf.obj_id as usize) >= tables.objects.len() {
                return Err(PackError::OutOfRangeOrdinal("reference obj_id"));
            }
            obj_to_ref.insert(rf.obj_id, ri);
            if rf.group_id as usize > max_eg {
                max_eg = rf.group_id as usize;
            }
        }
        let mut ext_groups: Vec<Vec<usize>> = if tables.references.is_empty() {
            Vec::new()
        } else {
            vec![Vec::new(); max_eg + 1]
        };
        for (ri, rf) in tables.references.iter().enumerate() {
            ext_groups[rf.group_id as usize].push(ri);
        }

        let (has_ident_encoding, has_wrt_encoding) = match tables.meta_get("chunk_encoding") {
            Some(b) if b.len() >= 2 => (b[0] != 0, b[1] != 0),
            _ => (
                !tables.identifiers.is_empty(),
                tables.meta_get("wrt_dict").is_some(),
            ),
        };

        let ident_dict = if has_ident_encoding || !tables.identifiers.is_empty() {
            Some(IdentDict::from_rows(
                &tables.identifiers,
                &all_shas,
                &limits,
            )?)
        } else {
            None
        };

        let wrt_dict = match tables.meta_get("wrt_dict") {
            Some(raw) => Some(WrtDict::deserialize(raw, &limits)?),
            None => None,
        };

        let meta_codec_id = tables
            .meta_get("meta_codec")
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or(CODEC_ZSTD_1);

        let pack_search =
            match VocabFreeHybridIndex::from_rows(&tables.search_index, "pack", &limits)? {
                Some(idx) => Some(idx),
                None => match tables.meta_get("pack_search_index") {
                    Some(framed) => {
                        let mc = codecs.get(meta_codec_id)?;
                        let raw = decompress_framed_meta(mc, framed, &limits)?;
                        Some(VocabFreeHybridIndex::deserialize(&raw, &limits)?)
                    }
                    None => None,
                },
            };

        let ext_search =
            match VocabFreeHybridIndex::from_rows(&tables.search_index, "external", &limits)? {
                Some(idx) => Some(idx),
                None => match tables.meta_get("ext_search_index") {
                    Some(framed) => {
                        let mc = codecs.get(meta_codec_id)?;
                        let raw = decompress_framed_meta(mc, framed, &limits)?;
                        Some(VocabFreeHybridIndex::deserialize(&raw, &limits)?)
                    }
                    None => None,
                },
            };

        Ok(Self {
            tables,
            codecs,
            stages,
            limits,
            sha_to_obj,
            obj_to_ref,
            pack_groups,
            ext_groups,
            ident_dict,
            wrt_dict,
            has_ident_encoding,
            has_wrt_encoding,
            pack_search,
            ext_search,
            block_cache: HashMap::new(),
            chunk_cache: HashMap::new(),
            ext_cache: HashMap::new(),
            blocks_decoded: 0,
        })
    }

    /// Access the underlying [`PackTables`].
    pub fn tables(&self) -> &PackTables {
        &self.tables
    }

    /// Return all object SHA-256 digests in deterministic ordinal order.
    pub fn list_objects(&self) -> Vec<[u8; 32]> {
        self.tables.objects.iter().map(|o| o.sha256).collect()
    }

    /// Total number of block decompressions performed by this reader (excluding cache hits).
    pub fn blocks_decoded(&self) -> usize {
        self.blocks_decoded
    }

    /// Reset the block decompression counter and clear block/chunk decode caches (for measuring cold reads).
    pub fn reset_decode_cache(&mut self) {
        self.block_cache.clear();
        self.chunk_cache.clear();
        self.blocks_decoded = 0;
    }

    /// Look up a metadata entry by key.
    pub fn meta_get(&self, key: &str) -> Option<&[u8]> {
        self.tables.meta_get(key)
    }

    /// Retrieve and SHA-256-verify a single object by digest.
    pub fn get(
        &mut self,
        sha256: &[u8; 32],
        source: Option<&dyn Source>,
    ) -> Result<Vec<u8>, PackError> {
        let idx = *self
            .sha_to_obj
            .get(sha256)
            .ok_or(PackError::ObjectNotFound(*sha256))?;
        self.reconstruct_object(idx, source)
    }

    /// Retrieve and SHA-256-verify multiple objects, batching external source fetches.
    pub fn get_many(
        &mut self,
        shas: &[[u8; 32]],
        source: Option<&dyn Source>,
    ) -> Result<Vec<VerifiedObject>, PackError> {
        let mut obj_idxs = Vec::with_capacity(shas.len());
        let mut needed_ext: Vec<usize> = Vec::new();
        for sha in shas {
            let idx = *self
                .sha_to_obj
                .get(sha)
                .ok_or(PackError::ObjectNotFound(*sha))?;
            obj_idxs.push(idx);
            self.collect_needed_externals(idx, &mut needed_ext);
        }
        if !needed_ext.is_empty() {
            self.prefetch_externals(&needed_ext, source)?;
        }
        let mut out = Vec::with_capacity(shas.len());
        for (sha, idx) in shas.iter().zip(obj_idxs) {
            let bytes = self.reconstruct_object(idx, source)?;
            out.push((*sha, bytes));
        }
        Ok(out)
    }

    /// Unpack and SHA-256-verify every object in the pack.
    pub fn unpack_all(
        &mut self,
        source: Option<&dyn Source>,
    ) -> Result<Vec<VerifiedObject>, PackError> {
        let n_refs = self.tables.references.len();
        if n_refs > 0 {
            let all_ext: Vec<usize> = (0..n_refs).collect();
            self.prefetch_externals(&all_ext, source)?;
        }
        let n_objs = self.tables.objects.len();
        let mut out = Vec::with_capacity(n_objs);
        for idx in 0..n_objs {
            let sha = self.tables.objects[idx].sha256;
            let bytes = self.reconstruct_object(idx, source)?;
            out.push((sha, bytes));
        }
        Ok(out)
    }

    /// Exact literal substring search across ALL objects (both packed and external).
    pub fn search(
        &mut self,
        literal: &[u8],
        source: Option<&dyn Source>,
    ) -> Result<Vec<[u8; 32]>, PackError> {
        if literal.is_empty() {
            let mut all = self.list_objects();
            all.sort_unstable();
            return Ok(all);
        }
        let finder = Finder::new(literal);
        let mut hits: Vec<[u8; 32]> = Vec::new();

        // 1. Packed objects via IdentDict fast-path + VocabFreeHybridIndex
        if !self.tables.blocks.is_empty() {
            let ident_mask = if self.tables.blocks.len() <= 64 {
                self.ident_dict
                    .as_ref()
                    .and_then(|d| d.query_block_mask(literal))
            } else {
                None
            };
            let cand_blocks: Vec<u32> = match self.pack_search {
                Some(ref sidx) => sidx.query_groups(literal, ident_mask),
                None => match ident_mask {
                    Some(m) if self.tables.blocks.len() <= 64 => (0..self.tables.blocks.len()
                        as u32)
                        .filter(|&g| ((m >> g) & 1) == 1)
                        .collect(),
                    _ => (0..self.tables.blocks.len() as u32).collect(),
                },
            };

            let mut cand_objs = Vec::new();
            let mut needed_ext = Vec::new();
            for b in cand_blocks {
                if let Some(objs) = self.pack_groups.get(b as usize) {
                    for &oi in objs {
                        cand_objs.push(oi);
                        self.collect_needed_externals(oi, &mut needed_ext);
                    }
                }
            }
            if !needed_ext.is_empty() {
                self.prefetch_externals(&needed_ext, source)?;
            }

            let mut chunk_hit_cache: HashMap<u32, bool> = HashMap::new();
            let qlen = literal.len();
            let edge_len = qlen.saturating_sub(1);
            let mut seam_buf = Vec::with_capacity(qlen * 2);

            for oi in cand_objs {
                let has_unwrap = self.tables.objects[oi].unwrap_tree.is_some();
                let has_borrow = self.tables.objects[oi].slice_chunks.iter().any(|sl| {
                    sl.iter()
                        .any(|c| matches!(c, ChunkRef::BorrowedExternal { .. }))
                });
                if has_unwrap || has_borrow {
                    let full = self.reconstruct_object(oi, source)?;
                    if finder.find(&full).is_some() {
                        hits.push(self.tables.objects[oi].sha256);
                    }
                    continue;
                }

                // Fast path: scan each unique local chunk ONCE + seam check!
                let sl = match self.tables.objects[oi].slice_chunks.first() {
                    Some(v) => v.clone(),
                    None => continue,
                };
                // Validate stages before serving hits from this object
                self.stages.validate(&self.tables.objects[oi].stages)?;

                let mut matched = false;
                for cr in &sl {
                    if let ChunkRef::Local(cid) = *cr {
                        if let Some(&h) = chunk_hit_cache.get(&cid) {
                            if h {
                                matched = true;
                                break;
                            }
                        } else {
                            let decoded = self.get_decoded_chunk(cid)?;
                            let h = finder.find(decoded).is_some();
                            chunk_hit_cache.insert(cid, h);
                            if h {
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched && sl.len() >= 2 && edge_len > 0 {
                    let mut tail: Vec<u8> = Vec::with_capacity(qlen);
                    for cr in &sl {
                        if let ChunkRef::Local(cid) = *cr {
                            let slice = self.get_decoded_chunk(cid)?;
                            if !tail.is_empty() {
                                seam_buf.clear();
                                seam_buf.extend_from_slice(&tail);
                                let take = edge_len.min(slice.len());
                                seam_buf.extend_from_slice(&slice[..take]);
                                if finder.find(&seam_buf).is_some() {
                                    matched = true;
                                    break;
                                }
                            }
                            if slice.len() >= edge_len {
                                tail.clear();
                                tail.extend_from_slice(&slice[slice.len() - edge_len..]);
                            } else {
                                tail.extend_from_slice(slice);
                                if tail.len() > edge_len {
                                    let drop_n = tail.len() - edge_len;
                                    tail.drain(0..drop_n);
                                }
                            }
                        }
                    }
                }
                if matched {
                    hits.push(self.tables.objects[oi].sha256);
                }
            }
        }

        // 2. External objects via ext_search index (or full batched fetch if disabled)
        if !self.tables.references.is_empty() {
            let cand_ext_groups: Vec<u32> = match self.ext_search {
                Some(ref esidx) => esidx.query_groups(literal, None),
                None => (0..self.ext_groups.len() as u32).collect(),
            };
            let mut cand_refs: Vec<usize> = Vec::new();
            for g in cand_ext_groups {
                if let Some(v) = self.ext_groups.get(g as usize) {
                    cand_refs.extend_from_slice(v);
                }
            }
            if !cand_refs.is_empty() {
                self.prefetch_externals(&cand_refs, source)?;
                for ri in cand_refs {
                    let oid = self.tables.references[ri].obj_id as usize;
                    let expected_sha = self.tables.objects[oid].sha256;
                    let bytes = self.ext_cache.get(&ri).unwrap();
                    if finder.find(bytes).is_some() {
                        hits.push(expected_sha);
                    }
                }
            }
        }

        hits.sort_unstable();
        hits.dedup();
        Ok(hits)
    }

    fn collect_needed_externals(&self, obj_idx: usize, out: &mut Vec<usize>) {
        if let Some(&ri) = self.obj_to_ref.get(&(obj_idx as u32)) {
            out.push(ri);
        }
        for sl in &self.tables.objects[obj_idx].slice_chunks {
            for cr in sl {
                if let ChunkRef::BorrowedExternal { ext_obj_idx, .. } = *cr {
                    out.push(ext_obj_idx as usize);
                }
            }
        }
    }

    pub(crate) fn prefetch_externals(
        &mut self,
        ref_idxs: &[usize],
        source: Option<&dyn Source>,
    ) -> Result<(), PackError> {
        let mut missing: Vec<usize> = ref_idxs
            .iter()
            .copied()
            .filter(|ri| !self.ext_cache.contains_key(ri))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort_unstable();
        missing.dedup();

        let src = source.ok_or_else(|| {
            let kind = self
                .tables
                .references
                .get(missing[0])
                .map(|r| r.kind.clone())
                .unwrap_or_else(|| "external".to_string());
            PackError::ExternalSourceMissing { kind }
        })?;

        let mut reqs: Vec<(&str, &[u8])> = Vec::with_capacity(missing.len());
        for &ri in &missing {
            let rf: &ReferenceRow = self
                .tables
                .references
                .get(ri)
                .ok_or(PackError::OutOfRangeOrdinal("reference ordinal"))?;
            reqs.push((rf.kind.as_str(), rf.locator.as_slice()));
        }
        let blobs = src.fetch_batch(&reqs)?;
        if blobs.len() != missing.len() {
            return Err(PackError::CorruptData(
                "external Source::fetch_batch returned wrong count".into(),
            ));
        }

        for (ri, blob) in missing.into_iter().zip(blobs) {
            let oid = self.tables.references[ri].obj_id as usize;
            let expected = self.tables.objects[oid].sha256;
            let actual = sha256_bytes(&blob);
            if actual != expected {
                return Err(PackError::ExternalDigestMismatch { expected, actual });
            }
            self.ext_cache.insert(ri, blob);
        }
        Ok(())
    }

    pub(crate) fn get_block_bounded(
        &mut self,
        block_id: u32,
        limits: &Limits,
    ) -> Result<&[u8], PackError> {
        if !self.block_cache.contains_key(&block_id) {
            let row = self
                .tables
                .blocks
                .get(block_id as usize)
                .ok_or(PackError::OutOfRangeOrdinal("block_id"))?;
            let codec = self.codecs.get(&row.method)?;
            let dec = codec.decompress(&row.data, row.raw_len as usize, limits)?;
            if sha256_bytes(&dec) != row.sha256 {
                return Err(PackError::BlockDigestMismatch { block_id });
            }
            self.blocks_decoded += 1;
            self.block_cache.insert(block_id, dec);
        }
        Ok(self.block_cache.get(&block_id).unwrap().as_slice())
    }

    pub(crate) fn get_decoded_chunk_bounded(
        &mut self,
        cid: u32,
        limits: &Limits,
    ) -> Result<&[u8], PackError> {
        if !self.chunk_cache.contains_key(&cid) {
            let loc = *self
                .tables
                .chunks
                .get(cid as usize)
                .ok_or(PackError::OutOfRangeOrdinal("chunk_id"))?;
            self.get_block_bounded(loc.block_id, limits)?;
            let blk = self.block_cache.get(&loc.block_id).unwrap();
            let start = loc.offset as usize;
            let end = start
                .checked_add(loc.len as usize)
                .ok_or(PackError::OutOfRangeOrdinal("chunk range overflow"))?;
            let raw_slice = blk
                .get(start..end)
                .ok_or(PackError::OutOfRangeOrdinal("chunk range out of block"))?;

            let after_wrt: Vec<u8> = if self.has_wrt_encoding {
                let wrt = self
                    .wrt_dict
                    .as_ref()
                    .ok_or(PackError::CorruptData("missing wrt_dict".into()))?;
                wrt.decode(raw_slice, limits)?
            } else {
                raw_slice.to_vec()
            };

            let decoded: Vec<u8> = if self.has_ident_encoding {
                let idict = self
                    .ident_dict
                    .as_ref()
                    .ok_or(PackError::CorruptData("missing ident_dict".into()))?;
                idict.decode_chunk(&after_wrt, limits)?
            } else if self.has_wrt_encoding {
                unescape_high_bytes(&after_wrt, limits)?
            } else {
                after_wrt
            };
            self.chunk_cache.insert(cid, decoded);
        }
        Ok(self.chunk_cache.get(&cid).unwrap().as_slice())
    }

    fn get_decoded_chunk(&mut self, cid: u32) -> Result<&[u8], PackError> {
        let lim = self.limits;
        self.get_decoded_chunk_bounded(cid, &lim)
    }

    fn reconstruct_object(
        &mut self,
        idx: usize,
        source: Option<&dyn Source>,
    ) -> Result<Vec<u8>, PackError> {
        let obj = self
            .tables
            .objects
            .get(idx)
            .ok_or(PackError::OutOfRangeOrdinal("object_id"))?
            .clone();

        // Fail immediately if ANY declared stage id is unknown — never guess!
        self.stages.validate(&obj.stages)?;

        // External-source object (`derive/1`)
        if let Some(&ri) = self.obj_to_ref.get(&obj.id) {
            self.prefetch_externals(&[ri], source)?;
            let bytes = self.ext_cache.get(&ri).unwrap().clone();
            let actual = sha256_bytes(&bytes);
            if actual != obj.sha256 {
                return Err(PackError::ObjectDigestMismatch {
                    expected: obj.sha256,
                    actual,
                });
            }
            return Ok(bytes);
        }

        // Prefetch any borrowed external objects referenced by `chunk/1`
        let mut needed_ext = Vec::new();
        for sl in &obj.slice_chunks {
            for cr in sl {
                if let ChunkRef::BorrowedExternal { ext_obj_idx, .. } = *cr {
                    needed_ext.push(ext_obj_idx as usize);
                }
            }
        }
        if !needed_ext.is_empty() {
            self.prefetch_externals(&needed_ext, source)?;
        }

        // Reconstruct each slice
        let mut slices: Vec<Vec<u8>> = Vec::with_capacity(obj.slice_chunks.len());
        for sl in &obj.slice_chunks {
            let mut buf = Vec::new();
            for cr in sl {
                match *cr {
                    ChunkRef::Local(cid) => {
                        let dec = self.get_decoded_chunk(cid)?;
                        buf.extend_from_slice(dec);
                    }
                    ChunkRef::BorrowedExternal {
                        ext_obj_idx,
                        offset,
                        len,
                    } => {
                        let gblob = self
                            .ext_cache
                            .get(&(ext_obj_idx as usize))
                            .ok_or(PackError::OutOfRangeOrdinal("borrowed external cache"))?;
                        let s = offset as usize;
                        let e = s
                            .checked_add(len as usize)
                            .ok_or(PackError::OutOfRangeOrdinal("borrowed slice overflow"))?;
                        let part = gblob
                            .get(s..e)
                            .ok_or(PackError::OutOfRangeOrdinal("borrowed slice out of bounds"))?;
                        buf.extend_from_slice(part);
                    }
                }
                if buf.len() > self.limits.max_object_len {
                    return Err(PackError::AllocationLimitExceeded("reconstructed slice"));
                }
            }
            slices.push(buf);
        }

        let restored = if let Some(ref tree) = obj.unwrap_tree {
            let mut budget = self.limits.max_unwrap_expanded.saturating_mul(2);
            tree.reconstruct(&slices, &self.limits, 0, &mut budget)?
        } else {
            slices.into_iter().next().unwrap_or_default()
        };

        // Always verify SHA-256 of restored bytes!
        let actual = sha256_bytes(&restored);
        if actual != obj.sha256 {
            return Err(PackError::ObjectDigestMismatch {
                expected: obj.sha256,
                actual,
            });
        }
        Ok(restored)
    }
}

/// Decompress a 4-byte-raw-len-prefixed metadata blob through ANY registered [`BlockCodec`].
fn decompress_framed_meta(
    codec: &dyn crate::pack::codec::BlockCodec,
    framed: &[u8],
    limits: &Limits,
) -> Result<Vec<u8>, PackError> {
    if framed.len() < 4 {
        return Err(PackError::Truncated);
    }
    let raw_len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
    if raw_len > limits.max_table_len {
        return Err(PackError::AllocationLimitExceeded("framed meta blob"));
    }
    codec.decompress(&framed[4..], raw_len, limits)
}
