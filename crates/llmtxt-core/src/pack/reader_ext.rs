//! Extended [`PackReader`] operations for T868:
//! - Logical manifest queries (zero block decompression).
//! - Typed [`ReadOutcome`] reads with hard per-read [`Limits`].
//! - Byte-range reads (`read_range`) without restoring untouched blocks/chunks.
//! - Rebuildable SQL-row index builders (`search_index`, `identifiers`, `ref_graph`).

use crate::pack::chunk::ChunkRef;
use crate::pack::error::{AllocBudget, Limits, PackError, ReadOutcome, sha256_bytes};
use crate::pack::ids::{IdentDict, IdentifierRow};
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::search::{SearchIndexConfig, VocabFreeHybridIndex};
use crate::pack::stage::Source;
use std::collections::HashSet;

impl PackReader {
    /// Return all logical manifest rows without decompressing any block.
    pub fn list_manifest(&self) -> &[ManifestRow] {
        &self.manifest
    }

    /// Find all manifest aliases matching `(task, slug)` without decompressing any block.
    pub fn find_manifest(&self, task: &str, slug: &str) -> Vec<&ManifestRow> {
        self.manifest
            .iter()
            .filter(|m| m.task == task && m.slug == slug)
            .collect()
    }

    /// Look up a manifest alias by `version_uid` without decompressing any block.
    pub fn find_version(&self, version_uid: &str) -> Option<&ManifestRow> {
        self.manifest.iter().find(|m| m.version_uid == version_uid)
    }

    /// Return all host-supplied reference graph rows.
    pub fn list_ref_graph(&self) -> &[RefEdgeRow] {
        &self.ref_graph
    }

    /// Query outgoing reference edges from `from_id`.
    pub fn find_refs_from(&self, from_id: &str) -> Vec<&RefEdgeRow> {
        self.ref_graph
            .iter()
            .filter(|e| e.from_id == from_id)
            .collect()
    }

    /// Query incoming reference edges targeting `to_id`.
    pub fn find_refs_to(&self, to_id: &str) -> Vec<&RefEdgeRow> {
        self.ref_graph.iter().filter(|e| e.to_id == to_id).collect()
    }

    /// Typed read of a full object enforcing explicit hard [`Limits`] on this call.
    ///
    /// Never conflates absent, corrupt, incomplete (unknown stage/codec), and external-needed.
    pub fn read(
        &mut self,
        sha256: &[u8; 32],
        source: Option<&dyn Source>,
        limits: &Limits,
    ) -> ReadOutcome {
        let Some(&idx) = self.sha_to_obj.get(sha256) else {
            return ReadOutcome::Absent;
        };
        let mut budget =
            AllocBudget::new(self.limits.max_decode_bytes.min(limits.max_decode_bytes));
        match self.reconstruct_object_bounded(idx, source, limits, &mut budget) {
            Ok(bytes) => ReadOutcome::Found(bytes),
            Err(e) => ReadOutcome::from_error(e),
        }
    }

    /// Typed byte-range read `[start..start+len)` without restoring untouched blocks or chunks.
    ///
    /// For chunked objects without an unwrap tree, skips all chunks outside `[start..end)`
    /// using `ChunkLoc.decoded_len` so untouched blocks are NEVER decompressed. Every touched
    /// block is SHA-256 verified before slicing.
    pub fn read_range(
        &mut self,
        sha256: &[u8; 32],
        start: usize,
        len: usize,
        source: Option<&dyn Source>,
        limits: &Limits,
    ) -> ReadOutcome {
        if len > limits.max_object_len {
            return ReadOutcome::Corrupt("requested range exceeds max_object_len".to_string());
        }
        let Some(&idx) = self.sha_to_obj.get(sha256) else {
            return ReadOutcome::Absent;
        };
        let mut budget =
            AllocBudget::new(self.limits.max_decode_bytes.min(limits.max_decode_bytes));
        match self.read_range_inner(idx, start, len, source, limits, &mut budget) {
            Ok(bytes) => ReadOutcome::Found(bytes),
            Err(e) => ReadOutcome::from_error(e),
        }
    }

    fn read_range_inner(
        &mut self,
        idx: usize,
        start: usize,
        len: usize,
        source: Option<&dyn Source>,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Vec<u8>, PackError> {
        let obj = self.load_object_row(idx, limits, budget)?;

        self.stages.validate(&obj.stages)?;

        let total = obj.raw_len as usize;
        if len == 0 || start >= total {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(len).min(total);
        let want = end - start;

        // External or unwrapped objects fall back to bounded full restore then slice
        if self.obj_to_ref.contains_key(&obj.id) || obj.unwrap_tree.is_some() {
            let full = self.reconstruct_object_bounded(idx, source, limits, budget)?;
            return Ok(full[start.min(full.len())..end.min(full.len())].to_vec());
        }

        let Some(slice_refs) = obj.slice_chunks.first() else {
            return Ok(Vec::new());
        };

        // Check whether decoded_len metadata is populated on all local chunks
        let can_skip = slice_refs.iter().all(|cr| match *cr {
            ChunkRef::Local(cid) => self
                .chunks
                .get(cid as usize)
                .is_some_and(|loc| loc.decoded_len > 0),
            ChunkRef::BorrowedExternal { .. } => true,
        });
        if !can_skip {
            let full = self.reconstruct_object_bounded(idx, source, limits, budget)?;
            return Ok(full[start.min(full.len())..end.min(full.len())].to_vec());
        }

        // Collect only external references overlapping [start..end)
        let mut cursor = 0usize;
        let mut needed_ext = Vec::new();
        for cr in slice_refs {
            let clen = match *cr {
                ChunkRef::Local(cid) => self.chunks[cid as usize].decoded_len as usize,
                ChunkRef::BorrowedExternal { len, .. } => len as usize,
            };
            let cend = cursor
                .checked_add(clen)
                .ok_or(PackError::OutOfRangeOrdinal("range cursor overflow"))?;
            if cend > start
                && cursor < end
                && let ChunkRef::BorrowedExternal { ext_obj_idx, .. } = *cr
            {
                needed_ext.push(ext_obj_idx as usize);
            }
            cursor = cend;
            if cursor >= end {
                break;
            }
        }
        if !needed_ext.is_empty() {
            self.prefetch_externals(&needed_ext, source)?;
        }

        // Decode ONLY overlapping chunks and enforce max_blocks_per_read!
        let mut out = Vec::with_capacity(want);
        let mut touched_blocks: HashSet<u32> = HashSet::new();
        cursor = 0;
        for cr in slice_refs {
            let clen = match *cr {
                ChunkRef::Local(cid) => self.chunks[cid as usize].decoded_len as usize,
                ChunkRef::BorrowedExternal { len, .. } => len as usize,
            };
            let cend = cursor
                .checked_add(clen)
                .ok_or(PackError::OutOfRangeOrdinal("range cursor overflow"))?;
            if cend <= start {
                cursor = cend;
                continue;
            }
            if cursor >= end {
                break;
            }

            let lo = start.saturating_sub(cursor);
            let hi = (end - cursor).min(clen);
            match *cr {
                ChunkRef::Local(cid) => {
                    let bid = self.chunks[cid as usize].block_id;
                    touched_blocks.insert(bid);
                    if touched_blocks.len() > limits.max_blocks_per_read {
                        return Err(PackError::AllocationLimitExceeded("max_blocks_per_read"));
                    }
                    let dec = self.get_decoded_chunk_bounded(cid, limits, budget)?;
                    if dec.len() != clen {
                        return Err(PackError::CorruptData(
                            "chunk decoded_len mismatch during read_range".into(),
                        ));
                    }
                    out.extend_from_slice(&dec[lo..hi]);
                }
                ChunkRef::BorrowedExternal {
                    ext_obj_idx,
                    offset,
                    len: blen,
                } => {
                    let gblob = self
                        .ext_cache
                        .get(&(ext_obj_idx as usize))
                        .ok_or(PackError::OutOfRangeOrdinal("borrowed external cache"))?;
                    let s = offset as usize;
                    let e = s
                        .checked_add(blen as usize)
                        .ok_or(PackError::OutOfRangeOrdinal("borrowed slice overflow"))?;
                    let part = gblob
                        .get(s..e)
                        .ok_or(PackError::OutOfRangeOrdinal("borrowed slice out of bounds"))?;
                    out.extend_from_slice(&part[lo..hi]);
                }
            }
            cursor = cend;
        }
        Ok(out)
    }

    pub(crate) fn reconstruct_object_bounded(
        &mut self,
        idx: usize,
        source: Option<&dyn Source>,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Vec<u8>, PackError> {
        let obj = self.load_object_row(idx, limits, budget)?;

        if (obj.raw_len as usize) > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("object raw_len"));
        }
        if obj.slice_chunks.len() > limits.max_slices_per_object {
            return Err(PackError::AllocationLimitExceeded("slices per object"));
        }
        self.stages.validate(&obj.stages)?;

        if let Some(&ri) = self.obj_to_ref.get(&obj.id) {
            self.prefetch_externals(&[ri], source)?;
            let bytes = self.ext_cache.get(&ri).unwrap().clone();
            if bytes.len() > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("external object"));
            }
            let actual = sha256_bytes(&bytes);
            if actual != obj.sha256 {
                return Err(PackError::ObjectDigestMismatch {
                    expected: obj.sha256,
                    actual,
                });
            }
            return Ok(bytes);
        }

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

        let mut touched_blocks: HashSet<u32> = HashSet::new();
        let mut total_slice_bytes = 0usize;
        let max_slices_total = limits.max_object_len.min(limits.max_total_alloc);
        let mut slices: Vec<Vec<u8>> = Vec::with_capacity(obj.slice_chunks.len());
        for sl in &obj.slice_chunks {
            let mut buf = Vec::new();
            for cr in sl {
                match *cr {
                    ChunkRef::Local(cid) => {
                        let bid = self
                            .chunks
                            .get(cid as usize)
                            .ok_or(PackError::OutOfRangeOrdinal("chunk_id"))?
                            .block_id;
                        touched_blocks.insert(bid);
                        if touched_blocks.len() > limits.max_blocks_per_read {
                            return Err(PackError::AllocationLimitExceeded("max_blocks_per_read"));
                        }
                        let dec = self.get_decoded_chunk_bounded(cid, limits, budget)?;
                        total_slice_bytes = total_slice_bytes
                            .checked_add(dec.len())
                            .ok_or(PackError::AllocationLimitExceeded("reconstructed slices"))?;
                        if total_slice_bytes > max_slices_total {
                            return Err(PackError::AllocationLimitExceeded("reconstructed slices"));
                        }
                        buf.extend_from_slice(&dec);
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
                        total_slice_bytes = total_slice_bytes
                            .checked_add(part.len())
                            .ok_or(PackError::AllocationLimitExceeded("reconstructed slices"))?;
                        if total_slice_bytes > max_slices_total {
                            return Err(PackError::AllocationLimitExceeded("reconstructed slices"));
                        }
                        buf.extend_from_slice(part);
                    }
                }
            }
            slices.push(buf);
        }

        let restored = if let Some(ref tree) = obj.unwrap_tree {
            let mut budget = limits.max_unwrap_expanded.min(limits.max_total_alloc);
            tree.reconstruct(&slices, limits, 0, &mut budget)?
        } else {
            slices.into_iter().next().unwrap_or_default()
        };

        let actual = sha256_bytes(&restored);
        if actual != obj.sha256 {
            return Err(PackError::ObjectDigestMismatch {
                expected: obj.sha256,
                actual,
            });
        }
        Ok(restored)
    }

    /// Rebuild the optional `search_index` SQL table rows directly from this pack.
    pub fn rebuild_search_index(
        &mut self,
        pack_cfg: SearchIndexConfig,
        ext_cfg: SearchIndexConfig,
        source: Option<&dyn Source>,
    ) -> Result<Vec<SearchIndexRow>, PackError> {
        let mut rows = Vec::new();
        let mut q_scratch = Vec::new();
        let num_blocks = self.blocks.len();
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);

        if num_blocks > 0 && !pack_cfg.is_empty() {
            let mut sidx = VocabFreeHybridIndex::new(num_blocks as u32, pack_cfg);
            let n_objs = self.objects.len();
            for oi in 0..n_objs {
                if self.obj_to_ref.contains_key(&(oi as u32)) {
                    continue;
                }
                let obj = self.load_object_row(oi, &lim, &mut budget)?;
                let primary_block = obj.block as usize;
                let bytes = self.reconstruct_object_bounded(oi, source, &lim, &mut budget)?;
                sidx.add_doc(primary_block, &bytes, &mut q_scratch);
            }
            rows.extend(sidx.to_rows("pack"));
        }

        let num_ext_groups = self.ext_groups.len();
        if num_ext_groups > 0 && !ext_cfg.is_empty() {
            let mut esidx = VocabFreeHybridIndex::new(num_ext_groups as u32, ext_cfg);
            let n_refs = self.references.len();
            let all_refs: Vec<usize> = (0..n_refs).collect();
            self.prefetch_externals(&all_refs, source)?;
            for ri in 0..n_refs {
                let grp = self.references[ri].group_id as usize;
                let bytes = self.ext_cache.get(&ri).unwrap();
                esidx.add_doc(grp, bytes, &mut q_scratch);
            }
            rows.extend(esidx.to_rows("external"));
        }

        Ok(rows)
    }

    /// Rebuild the optional `identifiers` SQL table rows by scanning all objects in this pack.
    pub fn rebuild_identifier_index(
        &mut self,
        source: Option<&dyn Source>,
    ) -> Result<Vec<IdentifierRow>, PackError> {
        let all_shas = self.list_objects();
        let n_objs = self.objects.len();
        let mut docs: Vec<Vec<u8>> = Vec::with_capacity(n_objs);
        let mut doc_masks: Vec<u64> = Vec::with_capacity(n_objs);
        let num_blocks = self.blocks.len();
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);

        for oi in 0..n_objs {
            let obj = self.load_object_row(oi, &lim, &mut budget)?;
            let bytes = self.reconstruct_object_bounded(oi, source, &lim, &mut budget)?;
            let mask = if !self.obj_to_ref.contains_key(&obj.id) && obj.block < 64 {
                1u64 << obj.block
            } else {
                0
            };
            docs.push(bytes);
            doc_masks.push(mask);
        }

        let mut dict = IdentDict::build(&all_shas, &docs, true, true);
        let mut encoded = Vec::with_capacity(docs.len());
        for d in &docs {
            let (enc, _, _) = dict.encode_chunk(d, true, true);
            encoded.push(enc);
        }
        dict.record_block_masks(&encoded, &doc_masks);
        Ok(dict.to_rows(num_blocks))
    }

    /// Rebuild the optional `ref_graph` SQL table rows using a host-supplied edge extractor.
    pub fn rebuild_ref_graph<F>(
        &mut self,
        source: Option<&dyn Source>,
        mut extractor: F,
    ) -> Result<Vec<RefEdgeRow>, PackError>
    where
        F: FnMut([u8; 32], &[u8]) -> Vec<RefEdgeRow>,
    {
        let n_objs = self.objects.len();
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);
        let mut edges = Vec::new();
        for oi in 0..n_objs {
            let sha = self
                .objects
                .sha_at(oi)
                .ok_or(PackError::OutOfRangeOrdinal("object_id"))?;
            let bytes = self.reconstruct_object_bounded(oi, source, &lim, &mut budget)?;
            edges.extend(extractor(sha, &bytes));
        }
        edges.sort();
        edges.dedup();
        Ok(edges)
    }

    /// Built-in reference graph rebuilder extracting cross-object 64-hex SHA-256 mentions.
    pub fn rebuild_sha256_ref_graph(
        &mut self,
        source: Option<&dyn Source>,
    ) -> Result<Vec<RefEdgeRow>, PackError> {
        let known: HashSet<[u8; 32]> = self.list_objects().into_iter().collect();
        self.rebuild_ref_graph(source, |from_sha, bytes| {
            let mut out = Vec::new();
            let from_hex = hex::encode(from_sha);
            let mut i = 0usize;
            while i + 64 <= bytes.len() {
                if bytes[i].is_ascii_hexdigit() && (i == 0 || !bytes[i - 1].is_ascii_hexdigit()) {
                    let cand = &bytes[i..i + 64];
                    if cand.iter().all(|b| b.is_ascii_hexdigit())
                        && (i + 64 == bytes.len() || !bytes[i + 64].is_ascii_hexdigit())
                        && let Ok(raw) = hex::decode(cand)
                        && raw.len() == 32
                    {
                        let mut target = [0u8; 32];
                        target.copy_from_slice(&raw);
                        if known.contains(&target) {
                            out.push(RefEdgeRow {
                                from_id: from_hex.clone(),
                                to_id: hex::encode(target),
                                kind: "sha256".into(),
                            });
                            i += 64;
                            continue;
                        }
                    }
                }
                i += 1;
            }
            out
        })
    }
}
