//! Logical SQL row model (`PackTables`) and flat-file binary codec (`LTXPACK2` / `LTXPEND2`).
//!
//! The core crate never touches SQLite or Postgres directly: hosts persist [`PackTables`]
//! rows into any SQL database, or write/read the flat-file byte buffer directly.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{
    CursorReader, Limits, PackError, checked_vec_capacity, encode_len_prefixed, encode_varint_u32,
    encode_varint_u64, sha256_bytes,
};
use crate::pack::ids::IdentifierRow;
use crate::pack::manifest::{
    ManifestRow, RefEdgeRow, SearchIndexRow, decode_manifest_section, decode_ref_graph_section,
    decode_search_index_section, encode_manifest_section, encode_ref_graph_section,
    encode_search_index_section,
};
use crate::pack::unwrap::StoredUnwrapTree;
use std::collections::HashMap;

/// 8-byte flat-file header magic (`LTXPACK2`).
pub const FLAT_HEADER_MAGIC: &[u8; 8] = b"LTXPACK2";
/// 8-byte flat-file footer magic (`LTXPEND2`).
pub const FLAT_FOOTER_MAGIC: &[u8; 8] = b"LTXPEND2";
/// Current LTXP binary format version.
pub const FORMAT_VERSION: u32 = 2;
/// Exact footer size in bytes: `index_offset(8) + index_len(8) + index_sha256(32) + magic(8) = 56`.
pub const FLAT_FOOTER_LEN: usize = 56;

/// One compressed solid block row (maps to SQL `blocks` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRow {
    pub id: u32,
    pub method: String,
    pub raw_len: u32,
    pub sha256: [u8; 32],
    pub data: Vec<u8>,
}

/// Location of a deduplicated local chunk inside a solid block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLoc {
    pub block_id: u32,
    pub offset: u32,
    /// Encoded byte length inside the block (post-`ids/1` and post-`wrt/1`).
    pub len: u32,
    /// Raw decoded byte length of this chunk before `ids/1`/`wrt/1` (enables O(range) `read_range`).
    pub decoded_len: u32,
}

/// One stored object row (maps to SQL `objects` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectRow {
    pub id: u32,
    pub sha256: [u8; 32],
    pub raw_len: u32,
    /// Primary block ordinal (`0` for external-only objects).
    pub block: u32,
    /// Start offset in `block` (0 for chunked or external objects).
    pub start: u32,
    /// Byte length in `block` (0 for chunked or external objects).
    pub len: u32,
    /// Ordered ASCII stage ids applied to this object (e.g. `["b64/1", "zip/1", "deflate/1", "chunk/1", "ids/1", "wrt/1"]`).
    pub stages: Vec<String>,
    /// Per-slice chunk composition (1 slice for normal objects; N slices for unwrapped trees).
    pub slice_chunks: Vec<Vec<ChunkRef>>,
    /// Optional recursive unwrap recipe tree (`b64/1` / `zip/1` / `deflate/1`).
    pub unwrap_tree: Option<StoredUnwrapTree>,
}

/// One external source reference row (maps to SQL `references` table, `derive/1` stage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceRow {
    /// Ordinal into `objects` table.
    pub obj_id: u32,
    /// External source kind (e.g. `"git"`).
    pub kind: String,
    /// Opaque host locator bytes (e.g. 20-byte git blob OID or pinned-tree index).
    pub locator: Vec<u8>,
    /// Similarity-clustered search group id for this external object.
    pub group_id: u16,
}

/// Complete SQL-portable logical representation of an LTXP v2 pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackTables {
    pub blocks: Vec<BlockRow>,
    pub chunks: Vec<ChunkLoc>,
    pub objects: Vec<ObjectRow>,
    /// Logical manifest rows (separate from payload dedup; listing never decodes blocks).
    pub manifest: Vec<ManifestRow>,
    /// Optional, rebuildable binary identifier dictionary rows (`identifiers` SQL table).
    pub identifiers: Vec<IdentifierRow>,
    /// Optional, rebuildable host-supplied reference graph edges (`ref_graph` SQL table).
    pub ref_graph: Vec<RefEdgeRow>,
    /// Optional, rebuildable literal-search index bit-plane rows (`search_index` SQL table).
    pub search_index: Vec<SearchIndexRow>,
    /// Generic external-source references (`ext_references` SQL table; empty by default).
    pub references: Vec<ReferenceRow>,
    pub meta: Vec<(String, Vec<u8>)>,
}

impl PackTables {
    /// Look up a metadata entry by key.
    pub fn meta_get(&self, key: &str) -> Option<&[u8]> {
        self.meta
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_slice())
    }

    /// Encode the logical tables (everything except block payloads) into a deterministic byte blob.
    pub fn encode_tables_blob(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.objects.len() * 64 + self.chunks.len() * 6 + 1024);

        // 1. Chunks (monotonic block_id deltas + lengths; offsets reconstructed on decode!)
        encode_varint_u32(self.chunks.len() as u32, &mut out);
        let mut prev_bid = 0u32;
        for c in &self.chunks {
            encode_varint_u32(c.block_id.saturating_sub(prev_bid), &mut out);
            prev_bid = c.block_id;
        }
        for c in &self.chunks {
            encode_varint_u32(c.len, &mut out);
        }
        for c in &self.chunks {
            encode_varint_u32(c.decoded_len, &mut out);
        }

        // 2. Stage string dictionary (deduplicate ASCII stage IDs across all objects!)
        let mut stage_dict: Vec<&str> = Vec::new();
        for o in &self.objects {
            for s in &o.stages {
                if !stage_dict.contains(&s.as_str()) {
                    stage_dict.push(s.as_str());
                }
            }
        }
        stage_dict.sort_unstable();
        encode_varint_u32(stage_dict.len() as u32, &mut out);
        for s in &stage_dict {
            encode_len_prefixed(s.as_bytes(), &mut out);
        }

        // 3. Objects (columnar for high compressibility!)
        encode_varint_u32(self.objects.len() as u32, &mut out);
        for o in &self.objects {
            out.extend_from_slice(&o.sha256);
        }
        for o in &self.objects {
            encode_varint_u32(o.raw_len, &mut out);
        }
        for o in &self.objects {
            encode_varint_u32(o.block, &mut out);
        }
        for o in &self.objects {
            encode_varint_u32(o.start, &mut out);
        }
        for o in &self.objects {
            encode_varint_u32(o.len, &mut out);
        }
        // Stages per object (by stage_dict index)
        for o in &self.objects {
            encode_varint_u32(o.stages.len() as u32, &mut out);
            for s in &o.stages {
                let idx = stage_dict.binary_search(&s.as_str()).unwrap() as u32;
                encode_varint_u32(idx, &mut out);
            }
        }
        // Slice chunks per object (delta-zigzag for local chunks, tagged for external borrows)
        for o in &self.objects {
            encode_varint_u32(o.slice_chunks.len() as u32, &mut out);
            for slice in &o.slice_chunks {
                encode_varint_u32(slice.len() as u32, &mut out);
                let mut prev_local = 0i64;
                for cr in slice {
                    match *cr {
                        ChunkRef::Local(cid) => {
                            let d = (cid as i64) - prev_local;
                            let zz = ((d << 1) ^ (d >> 63)) as u32;
                            encode_varint_u32(zz << 1, &mut out);
                            prev_local = cid as i64;
                        }
                        ChunkRef::BorrowedExternal {
                            ext_obj_idx,
                            offset,
                            len,
                        } => {
                            encode_varint_u32((ext_obj_idx << 1) | 1, &mut out);
                            encode_varint_u32(offset, &mut out);
                            encode_varint_u32(len, &mut out);
                        }
                    }
                }
            }
        }
        // Sparse unwrap trees
        let unwrapped: Vec<(u32, &StoredUnwrapTree)> = self
            .objects
            .iter()
            .filter_map(|o| o.unwrap_tree.as_ref().map(|t| (o.id, t)))
            .collect();
        encode_varint_u32(unwrapped.len() as u32, &mut out);
        for (oid, tree) in unwrapped {
            encode_varint_u32(oid, &mut out);
            tree.encode(&mut out);
        }

        // 4. Identifiers
        encode_varint_u32(self.identifiers.len() as u32, &mut out);
        for idr in &self.identifiers {
            encode_len_prefixed(idr.kind.as_bytes(), &mut out);
            out.push(idr.width);
            encode_len_prefixed(&idr.entries, &mut out);
            out.push(idr.mask_width);
            encode_len_prefixed(&idr.block_masks, &mut out);
        }

        // 5. External references (kind table + columnar obj_id/group/locator)
        let mut kind_dict: Vec<&str> = Vec::new();
        for rf in &self.references {
            if !kind_dict.contains(&rf.kind.as_str()) {
                kind_dict.push(rf.kind.as_str());
            }
        }
        kind_dict.sort_unstable();
        encode_varint_u32(kind_dict.len() as u32, &mut out);
        for k in &kind_dict {
            encode_len_prefixed(k.as_bytes(), &mut out);
        }
        encode_varint_u32(self.references.len() as u32, &mut out);
        for rf in &self.references {
            encode_varint_u32(rf.obj_id, &mut out);
        }
        for rf in &self.references {
            let ki = kind_dict.binary_search(&rf.kind.as_str()).unwrap() as u32;
            encode_varint_u32(ki, &mut out);
        }
        for rf in &self.references {
            encode_varint_u32(rf.group_id as u32, &mut out);
        }
        for rf in &self.references {
            encode_len_prefixed(&rf.locator, &mut out);
        }

        // 6. Meta key-value pairs (sorted by key for determinism)
        let mut meta_sorted: Vec<&(String, Vec<u8>)> = self.meta.iter().collect();
        meta_sorted.sort_by(|a, b| a.0.cmp(&b.0));
        encode_varint_u32(meta_sorted.len() as u32, &mut out);
        for (k, v) in meta_sorted {
            encode_len_prefixed(k.as_bytes(), &mut out);
            encode_len_prefixed(v, &mut out);
        }

        // 7. Logical manifest (separate from payload dedup)
        let sha_to_oid: HashMap<[u8; 32], u32> =
            self.objects.iter().map(|o| (o.sha256, o.id)).collect();
        encode_manifest_section(&self.manifest, &sha_to_oid, &mut out);

        // 8. Reference graph (optional, rebuildable)
        encode_ref_graph_section(&self.ref_graph, &mut out);

        // 9. Literal-search index rows (optional, rebuildable)
        encode_search_index_section(&self.search_index, &mut out);

        out
    }

    /// Decode logical tables blob safely with full bounds & allocation checks.
    pub fn decode_tables_blob(
        data: &[u8],
        blocks: Vec<BlockRow>,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let mut r = CursorReader::new(data);

        // 1. Chunks
        let n_chunks = r.read_varint_u32()? as usize;
        let mut bids =
            checked_vec_capacity(n_chunks, limits.max_chunks, r.remaining(), 1, "chunks")?;
        let mut cur_bid = 0u32;
        for _ in 0..n_chunks {
            cur_bid = cur_bid
                .checked_add(r.read_varint_u32()?)
                .ok_or(PackError::OutOfRangeOrdinal("chunk block_id overflow"))?;
            bids.push(cur_bid);
        }
        let mut chunks = Vec::with_capacity(n_chunks.min(65_536));
        let mut blk_off = 0u32;
        let mut last_bid = u32::MAX;
        for bid in bids {
            let len = r.read_varint_u32()?;
            if bid != last_bid {
                blk_off = 0;
                last_bid = bid;
            }
            let block_row = blocks
                .get(bid as usize)
                .ok_or(PackError::OutOfRangeOrdinal("chunk block_id"))?;
            let end = blk_off
                .checked_add(len)
                .ok_or(PackError::OutOfRangeOrdinal("chunk end overflow"))?;
            if end > block_row.raw_len {
                return Err(PackError::OutOfRangeOrdinal("chunk exceeds block raw_len"));
            }
            chunks.push(ChunkLoc {
                block_id: bid,
                offset: blk_off,
                len,
                decoded_len: 0,
            });
            blk_off = end;
        }
        for c in &mut chunks {
            let dlen = r.read_varint_u32()?;
            if dlen as usize > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("chunk decoded_len"));
            }
            c.decoded_len = dlen;
        }

        // 2. Stage string dictionary
        let n_stages = r.read_varint_u32()? as usize;
        let mut stage_dict = checked_vec_capacity(n_stages, 1024, r.remaining(), 1, "stage dict")?;
        for _ in 0..n_stages {
            stage_dict.push(r.read_len_prefixed_str(128, "stage id")?);
        }

        // 3. Objects
        let n_objs = r.read_varint_u32()? as usize;
        let mut shas =
            checked_vec_capacity(n_objs, limits.max_objects, r.remaining(), 32, "objects")?;
        for _ in 0..n_objs {
            shas.push(r.read_array::<32>()?);
        }
        let mut raw_lens = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            let rl = r.read_varint_u32()?;
            if rl as usize > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("object raw_len"));
            }
            raw_lens.push(rl);
        }
        let mut obj_blocks = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            obj_blocks.push(r.read_varint_u32()?);
        }
        let mut obj_starts = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            obj_starts.push(r.read_varint_u32()?);
        }
        let mut obj_lens = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            obj_lens.push(r.read_varint_u32()?);
        }
        let mut obj_stages: Vec<Vec<String>> = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            let sc = r.read_varint_u32()? as usize;
            let mut st = checked_vec_capacity(sc, 64, r.remaining(), 1, "object stages")?;
            for _ in 0..sc {
                let si = r.read_varint_u32()? as usize;
                let s = stage_dict
                    .get(si)
                    .ok_or(PackError::OutOfRangeOrdinal("stage dict index"))?;
                st.push(s.clone());
            }
            obj_stages.push(st);
        }
        let mut obj_slices: Vec<Vec<Vec<ChunkRef>>> = Vec::with_capacity(n_objs.min(65_536));
        let mut total_slices = 0usize;
        for _ in 0..n_objs {
            let n_sl = r.read_varint_u32()? as usize;
            total_slices = total_slices
                .checked_add(n_sl)
                .ok_or(PackError::AllocationLimitExceeded("total object slices"))?;
            if total_slices > limits.max_total_object_slices {
                return Err(PackError::AllocationLimitExceeded("total object slices"));
            }
            let mut slices = checked_vec_capacity(
                n_sl,
                limits.max_total_object_slices,
                r.remaining(),
                1,
                "object slices",
            )?;
            for _ in 0..n_sl {
                let n_cr = r.read_varint_u32()? as usize;
                let mut crs = checked_vec_capacity(
                    n_cr,
                    limits.max_chunks,
                    r.remaining(),
                    1,
                    "slice chunks",
                )?;
                let mut prev_local = 0i64;
                for _ in 0..n_cr {
                    let tag = r.read_varint_u32()?;
                    if (tag & 1) == 0 {
                        let zz = tag >> 1;
                        let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
                        prev_local = prev_local
                            .checked_add(delta)
                            .ok_or(PackError::OutOfRangeOrdinal("chunk delta overflow"))?;
                        if prev_local < 0 || (prev_local as usize) >= chunks.len() {
                            return Err(PackError::OutOfRangeOrdinal("local chunk ordinal"));
                        }
                        crs.push(ChunkRef::Local(prev_local as u32));
                    } else {
                        let ext_obj_idx = tag >> 1;
                        let offset = r.read_varint_u32()?;
                        let len = r.read_varint_u32()?;
                        crs.push(ChunkRef::BorrowedExternal {
                            ext_obj_idx,
                            offset,
                            len,
                        });
                    }
                }
                slices.push(crs);
            }
            obj_slices.push(slices);
        }

        let mut objects: Vec<ObjectRow> = (0..n_objs)
            .map(|i| ObjectRow {
                id: i as u32,
                sha256: shas[i],
                raw_len: raw_lens[i],
                block: obj_blocks[i],
                start: obj_starts[i],
                len: obj_lens[i],
                stages: std::mem::take(&mut obj_stages[i]),
                slice_chunks: std::mem::take(&mut obj_slices[i]),
                unwrap_tree: None,
            })
            .collect();

        let n_unwrapped = r.read_varint_u32()? as usize;
        if n_unwrapped > n_objs {
            return Err(PackError::OutOfRangeOrdinal("unwrapped object count"));
        }
        for _ in 0..n_unwrapped {
            let oid = r.read_varint_u32()? as usize;
            let tree = StoredUnwrapTree::decode(&mut r, limits, 0)?;
            let obj = objects
                .get_mut(oid)
                .ok_or(PackError::OutOfRangeOrdinal("unwrap object id"))?;
            obj.unwrap_tree = Some(tree);
        }

        // 4. Identifiers
        let n_id_rows = r.read_varint_u32()? as usize;
        let mut identifiers =
            checked_vec_capacity(n_id_rows, 64, r.remaining(), 4, "identifier rows")?;
        for _ in 0..n_id_rows {
            let kind = r.read_len_prefixed_str(64, "identifier kind")?;
            let width = r.read_u8()?;
            let entries = r
                .read_len_prefixed_bytes(limits.max_table_len, "identifier entries")?
                .to_vec();
            let mask_width = r.read_u8()?;
            let block_masks = r
                .read_len_prefixed_bytes(limits.max_table_len, "identifier masks")?
                .to_vec();
            identifiers.push(IdentifierRow {
                kind,
                width,
                entries,
                block_masks,
                mask_width,
            });
        }

        // 5. External references
        let n_kinds = r.read_varint_u32()? as usize;
        let mut kind_dict = checked_vec_capacity(n_kinds, 256, r.remaining(), 1, "ref kinds")?;
        for _ in 0..n_kinds {
            kind_dict.push(r.read_len_prefixed_str(64, "ref kind")?);
        }
        let n_refs = r.read_varint_u32()? as usize;
        let mut ref_oids =
            checked_vec_capacity(n_refs, limits.max_objects, r.remaining(), 1, "references")?;
        for _ in 0..n_refs {
            let oid = r.read_varint_u32()?;
            if (oid as usize) >= objects.len() {
                return Err(PackError::OutOfRangeOrdinal("reference obj_id"));
            }
            ref_oids.push(oid);
        }
        let mut ref_kinds = Vec::with_capacity(n_refs.min(65_536));
        for _ in 0..n_refs {
            let ki = r.read_varint_u32()? as usize;
            let k = kind_dict
                .get(ki)
                .ok_or(PackError::OutOfRangeOrdinal("reference kind index"))?;
            ref_kinds.push(k.clone());
        }
        let mut ref_groups = Vec::with_capacity(n_refs.min(65_536));
        for _ in 0..n_refs {
            ref_groups.push(r.read_varint_u32()? as u16);
        }
        let mut references = Vec::with_capacity(n_refs.min(65_536));
        for i in 0..n_refs {
            let loc = r
                .read_len_prefixed_bytes(4096, "reference locator")?
                .to_vec();
            references.push(ReferenceRow {
                obj_id: ref_oids[i],
                kind: std::mem::take(&mut ref_kinds[i]),
                locator: loc,
                group_id: ref_groups[i],
            });
        }

        // Validate BorrowedExternal indices against references.len()
        for o in &objects {
            for sl in &o.slice_chunks {
                for cr in sl {
                    if let ChunkRef::BorrowedExternal { ext_obj_idx, .. } = *cr
                        && (ext_obj_idx as usize) >= references.len()
                    {
                        return Err(PackError::OutOfRangeOrdinal("borrowed external ordinal"));
                    }
                }
            }
        }

        // 6. Meta
        let n_meta = r.read_varint_u32()? as usize;
        let mut meta = checked_vec_capacity(n_meta, 4096, r.remaining(), 2, "meta rows")?;
        for _ in 0..n_meta {
            let k = r.read_len_prefixed_str(256, "meta key")?;
            let v = r
                .read_len_prefixed_bytes(limits.max_table_len, "meta value")?
                .to_vec();
            meta.push((k, v));
        }

        let (manifest, ref_graph, search_index) = if r.remaining() == 0 {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            let m = decode_manifest_section(&mut r, &shas, limits)?;
            let rg = decode_ref_graph_section(&mut r, limits)?;
            let si = decode_search_index_section(&mut r, limits)?;
            (m, rg, si)
        };

        if r.remaining() != 0 {
            return Err(PackError::CorruptData(
                "trailing bytes in tables blob".into(),
            ));
        }

        Ok(Self {
            blocks,
            chunks,
            objects,
            manifest,
            identifiers,
            ref_graph,
            search_index,
            references,
            meta,
        })
    }

    /// Encode this pack as a self-verifying LTXP v2 flat file (`LTXPACK2` ... 56-byte `LTXPEND2` footer).
    pub fn to_flat_bytes(
        &self,
        tables_codec_id: &str,
        codecs: &CodecRegistry,
    ) -> Result<Vec<u8>, PackError> {
        let mut out =
            Vec::with_capacity(self.blocks.iter().map(|b| b.data.len()).sum::<usize>() + 4096);
        // Header: LTXPACK2 + version(u32 LE)
        out.extend_from_slice(FLAT_HEADER_MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());

        // Blocks section: record (offset, comp_len) for each block
        let mut block_entries: Vec<(u64, u64)> = Vec::with_capacity(self.blocks.len());
        for b in &self.blocks {
            let off = out.len() as u64;
            out.extend_from_slice(&b.data);
            block_entries.push((off, b.data.len() as u64));
        }

        // Tables section: compress logical tables blob with `tables_codec_id`
        let tables_raw = self.encode_tables_blob();
        let tables_sha = sha256_bytes(&tables_raw);
        let tcodec = codecs.get(tables_codec_id)?;
        let tables_comp = tcodec.compress(&tables_raw)?;
        let tables_off = out.len() as u64;
        out.extend_from_slice(&tables_comp);

        // Index section: block directory + tables directory
        let index_off = out.len() as u64;
        let mut index_buf = Vec::with_capacity(self.blocks.len() * 64 + 128);
        encode_varint_u32(self.blocks.len() as u32, &mut index_buf);
        for (b, &(off, clen)) in self.blocks.iter().zip(block_entries.iter()) {
            encode_varint_u32(b.id, &mut index_buf);
            encode_len_prefixed(b.method.as_bytes(), &mut index_buf);
            encode_varint_u64(off, &mut index_buf);
            encode_varint_u64(clen, &mut index_buf);
            encode_varint_u32(b.raw_len, &mut index_buf);
            index_buf.extend_from_slice(&b.sha256);
        }
        encode_len_prefixed(tables_codec_id.as_bytes(), &mut index_buf);
        encode_varint_u64(tables_off, &mut index_buf);
        encode_varint_u64(tables_comp.len() as u64, &mut index_buf);
        encode_varint_u64(tables_raw.len() as u64, &mut index_buf);
        index_buf.extend_from_slice(&tables_sha);

        let index_sha = sha256_bytes(&index_buf);
        let index_len = index_buf.len() as u64;
        out.extend_from_slice(&index_buf);

        // Exact 56-byte footer: index_off(8) + index_len(8) + index_sha256(32) + LTXPEND2(8)
        out.extend_from_slice(&index_off.to_le_bytes());
        out.extend_from_slice(&index_len.to_le_bytes());
        out.extend_from_slice(&index_sha);
        out.extend_from_slice(FLAT_FOOTER_MAGIC);
        Ok(out)
    }

    /// Parse and verify an LTXP v2 flat-file byte buffer into [`PackTables`].
    pub fn from_flat_bytes(
        bytes: &[u8],
        codecs: &CodecRegistry,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let header_len = FLAT_HEADER_MAGIC.len() + 4;
        if bytes.len() < header_len + FLAT_FOOTER_LEN {
            return Err(PackError::Truncated);
        }
        if &bytes[..8] != FLAT_HEADER_MAGIC {
            return Err(PackError::BadMagic);
        }
        let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if version != FORMAT_VERSION {
            return Err(PackError::UnsupportedVersion(version));
        }

        // Verify 56-byte footer
        let fstart = bytes.len() - FLAT_FOOTER_LEN;
        let footer = &bytes[fstart..];
        if &footer[48..56] != FLAT_FOOTER_MAGIC {
            return Err(PackError::BadMagic);
        }
        let index_off = u64::from_le_bytes(footer[0..8].try_into().unwrap()) as usize;
        let index_len = u64::from_le_bytes(footer[8..16].try_into().unwrap()) as usize;
        let mut expected_index_sha = [0u8; 32];
        expected_index_sha.copy_from_slice(&footer[16..48]);

        if index_len > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("index_len"));
        }
        let index_end = index_off
            .checked_add(index_len)
            .ok_or(PackError::Truncated)?;
        if index_off < header_len || index_end != fstart {
            return Err(PackError::Truncated);
        }
        let index_slice = &bytes[index_off..index_end];
        if sha256_bytes(index_slice) != expected_index_sha {
            return Err(PackError::FooterDigestMismatch);
        }

        // Charge all allocations during open against one cumulative budget in Limits
        let mut total_alloc = 0usize;
        let charge_alloc =
            |used: &mut usize, n: usize, what: &'static str| -> Result<(), PackError> {
                *used = used
                    .checked_add(n)
                    .ok_or(PackError::AllocationLimitExceeded(what))?;
                if *used > limits.max_total_alloc {
                    return Err(PackError::AllocationLimitExceeded(what));
                }
                Ok(())
            };
        charge_alloc(&mut total_alloc, index_len, "total_alloc(index)")?;

        // Decode index section headers FIRST (zero block byte copying until disjointness & budget pass!)
        let mut r = CursorReader::new(index_slice);
        let n_blocks = r.read_varint_u32()? as usize;
        let mut block_hdrs =
            checked_vec_capacity(n_blocks, limits.max_blocks, r.remaining(), 36, "blocks")?;
        for expected_id in 0..n_blocks {
            let id = r.read_varint_u32()?;
            if id as usize != expected_id {
                return Err(PackError::CorruptData("non-sequential block id".into()));
            }
            let method = r.read_len_prefixed_str(64, "block codec id")?;
            let off = r.read_varint_u64()? as usize;
            let clen = r.read_varint_u64()? as usize;
            let raw_len = r.read_varint_u32()?;
            let sha256 = r.read_array::<32>()?;
            if raw_len as usize > limits.max_block_raw_len
                || clen > limits.max_block_raw_len.saturating_add(1 << 20)
            {
                return Err(PackError::AllocationLimitExceeded("block len"));
            }
            let end = off.checked_add(clen).ok_or(PackError::Truncated)?;
            if off < header_len || end > index_off {
                return Err(PackError::Truncated);
            }
            block_hdrs.push((id, method, off, end, raw_len, sha256));
        }

        let tables_codec_id = r.read_len_prefixed_str(64, "tables codec id")?;
        let tables_off = r.read_varint_u64()? as usize;
        let tables_comp_len = r.read_varint_u64()? as usize;
        let tables_raw_len = r.read_varint_u64()? as usize;
        let tables_sha = r.read_array::<32>()?;
        if r.remaining() != 0 {
            return Err(PackError::CorruptData("trailing bytes in index".into()));
        }
        if tables_raw_len > limits.max_table_len || tables_comp_len > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("tables len"));
        }
        let tables_end = tables_off
            .checked_add(tables_comp_len)
            .ok_or(PackError::Truncated)?;
        if tables_off < header_len || tables_end > index_off {
            return Err(PackError::Truncated);
        }

        // Verify ALL block regions lie strictly inside header_len..tables_off and are pairwise disjoint!
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(block_hdrs.len());
        for &(_, _, off, end, _, _) in &block_hdrs {
            if end > tables_off {
                return Err(PackError::CorruptData(
                    "block region overlaps tables section".into(),
                ));
            }
            spans.push((off, end));
        }
        spans.sort_unstable();
        for w in spans.windows(2) {
            if w[0].1 > w[1].0 {
                return Err(PackError::CorruptData(
                    "overlapping block regions in flat pack".into(),
                ));
            }
        }

        charge_alloc(
            &mut total_alloc,
            tables_comp_len,
            "total_alloc(tables_comp)",
        )?;
        charge_alloc(&mut total_alloc, tables_raw_len, "total_alloc(tables_raw)")?;
        let mut blocks = Vec::with_capacity(block_hdrs.len());
        for (id, method, off, end, raw_len, sha256) in block_hdrs {
            charge_alloc(&mut total_alloc, end - off, "total_alloc(blocks)")?;
            blocks.push(BlockRow {
                id,
                method,
                raw_len,
                sha256,
                data: bytes[off..end].to_vec(),
            });
        }

        let tcodec = codecs.get(&tables_codec_id)?;
        let tables_raw =
            tcodec.decompress(&bytes[tables_off..tables_end], tables_raw_len, limits)?;
        if sha256_bytes(&tables_raw) != tables_sha {
            return Err(PackError::CorruptData("tables SHA-256 mismatch".into()));
        }
        Self::decode_tables_blob(&tables_raw, blocks, limits)
    }
}
