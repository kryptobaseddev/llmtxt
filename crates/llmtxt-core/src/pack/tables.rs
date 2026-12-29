//! Logical SQL row model (`PackTables`), streaming flat-file parser, and binary codec (`LTXPACK2` / `LTXPEND2`).
//!
//! The core crate never touches SQLite or Postgres directly: hosts persist [`PackTables`]
//! rows into any SQL database, or write/read the flat-file byte buffer / [`PackByteSource`] directly.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{
    AllocBudget, CursorReader, Limits, PackError, SharedStr, check_vec_bounds,
    checked_vec_capacity, encode_len_prefixed, encode_varint_u32, encode_varint_u64, sha256_bytes,
};
use crate::pack::ids::IdentifierRow;
use crate::pack::manifest::{
    ManifestRow, RefEdgeRow, SearchIndexRow, decode_manifest_section,
    decode_manifest_section_inner, decode_ref_graph_section, decode_ref_graph_section_inner,
    decode_search_index_section, decode_search_index_section_inner, encode_manifest_section,
    encode_ref_graph_section, encode_search_index_section,
};
use crate::pack::unwrap::StoredUnwrapTree;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 8-byte flat-file header magic (`LTXPACK2`).
pub const FLAT_HEADER_MAGIC: &[u8; 8] = b"LTXPACK2";
/// 8-byte flat-file footer magic (`LTXPEND2`).
pub const FLAT_FOOTER_MAGIC: &[u8; 8] = b"LTXPEND2";
/// Current LTXP binary format version.
pub const FORMAT_VERSION: u32 = 2;
/// Exact footer size in bytes: `index_offset(8) + index_len(8) + index_sha256(32) + magic(8) = 56`.
pub const FLAT_FOOTER_LEN: usize = 56;
/// Number of objects decoded per on-demand page in [`PagedObjectTable`].
pub(crate) const OBJECT_PAGE_SIZE: usize = 256;

/// Random-access read-only byte source for streaming flat packs without loading all blocks into RAM.
///
/// The core crate stays zero-I/O: in-memory buffers (`Arc<[u8]>`, `Vec<u8>`) implement this
/// directly, while native hosts (e.g. `examples/ltxp.rs`) may wrap a `std::fs::File`.
pub trait PackByteSource: Send + Sync {
    /// Total byte length of the underlying flat pack.
    fn byte_len(&self) -> u64;

    /// Fill `buf` with exact bytes starting at `offset`.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), PackError>;
}

impl PackByteSource for Arc<[u8]> {
    fn byte_len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), PackError> {
        let start = usize::try_from(offset).map_err(|_| PackError::Truncated)?;
        let end = start.checked_add(buf.len()).ok_or(PackError::Truncated)?;
        let slice = self.get(start..end).ok_or(PackError::Truncated)?;
        buf.copy_from_slice(slice);
        Ok(())
    }
}

impl PackByteSource for Vec<u8> {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), PackError> {
        let start = usize::try_from(offset).map_err(|_| PackError::Truncated)?;
        let end = start.checked_add(buf.len()).ok_or(PackError::Truncated)?;
        let slice = self.get(start..end).ok_or(PackError::Truncated)?;
        buf.copy_from_slice(slice);
        Ok(())
    }
}

/// Lightweight metadata for one solid block in a flat pack (compressed bytes stay on-demand).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockMeta {
    pub id: u32,
    pub method: SharedStr,
    pub offset: u64,
    pub comp_len: u64,
    pub raw_len: u32,
    pub sha256: [u8; 32],
}

/// Byte offsets of the 6 object columns at the start of one `OBJECT_PAGE_SIZE`-object page.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObjectPageCheckpoint {
    pub raw_len_off: usize,
    pub block_off: usize,
    pub start_off: usize,
    pub len_off: usize,
    pub stages_off: usize,
    pub slices_off: usize,
}

/// On-demand paged view over Section 3 (Objects) of `tables_raw`.
///
/// Validates all object ordinals and per-object limits in a single zero-row-allocation scan
/// at open time, then decodes only `<= OBJECT_PAGE_SIZE` objects at a time on demand.
#[derive(Debug, Clone)]
pub(crate) struct PagedObjectTable {
    pub(crate) tables_raw: Arc<[u8]>,
    pub(crate) stage_dict: Vec<SharedStr>,
    pub(crate) n_objs: usize,
    pub(crate) n_chunks: usize,
    pub(crate) n_refs: usize,
    pub(crate) shas_off: usize,
    pub(crate) checkpoints: Vec<ObjectPageCheckpoint>,
    pub(crate) unwrap_tree_spans: HashMap<u32, (usize, usize)>,
}

impl PagedObjectTable {
    #[inline]
    pub fn len(&self) -> usize {
        self.n_objs
    }

    /// Read object `idx`'s 32-byte SHA-256 directly from the contiguous SHA column in `tables_raw`.
    pub fn sha_at(&self, idx: usize) -> Option<[u8; 32]> {
        if idx >= self.n_objs {
            return None;
        }
        let s = self.shas_off + idx * 32;
        let slice = self.tables_raw.get(s..s + 32)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(slice);
        Some(out)
    }

    /// Decode a single page (`<= OBJECT_PAGE_SIZE` objects) on demand, returning rows + approx bytes.
    pub fn decode_page(
        &self,
        page_id: usize,
        limits: &Limits,
    ) -> Result<(Vec<ObjectRow>, usize), PackError> {
        let cp = *self
            .checkpoints
            .get(page_id)
            .ok_or(PackError::OutOfRangeOrdinal("object page"))?;
        let start_idx = page_id * OBJECT_PAGE_SIZE;
        let count = (self.n_objs - start_idx).min(OBJECT_PAGE_SIZE);

        let mut r_raw = CursorReader::new(&self.tables_raw);
        let mut r_blk = CursorReader::new(&self.tables_raw);
        let mut r_start = CursorReader::new(&self.tables_raw);
        let mut r_len = CursorReader::new(&self.tables_raw);
        let mut r_stg = CursorReader::new(&self.tables_raw);
        let mut r_slc = CursorReader::new(&self.tables_raw);
        r_raw.set_pos(cp.raw_len_off)?;
        r_blk.set_pos(cp.block_off)?;
        r_start.set_pos(cp.start_off)?;
        r_len.set_pos(cp.len_off)?;
        r_stg.set_pos(cp.stages_off)?;
        r_slc.set_pos(cp.slices_off)?;

        let mut page_budget = AllocBudget::new(limits.max_total_alloc);
        page_budget.charge_vec::<ObjectRow>(count, "object page")?;

        let mut rows = Vec::with_capacity(count);
        for local_i in 0..count {
            let oid = start_idx + local_i;
            let sha256 = self
                .sha_at(oid)
                .ok_or(PackError::OutOfRangeOrdinal("object sha"))?;
            let raw_len = r_raw.read_varint_u32()?;
            let block = r_blk.read_varint_u32()?;
            let start = r_start.read_varint_u32()?;
            let len = r_len.read_varint_u32()?;

            let sc = r_stg.read_varint_u32()? as usize;
            page_budget.charge_vec::<SharedStr>(sc, "object stages")?;
            let mut stages = checked_vec_capacity(sc, 64, r_stg.remaining(), 1, "object stages")?;
            for _ in 0..sc {
                let si = r_stg.read_varint_u32()? as usize;
                let s = self
                    .stage_dict
                    .get(si)
                    .ok_or(PackError::OutOfRangeOrdinal("stage dict index"))?;
                stages.push(s.clone());
            }

            let n_sl = r_slc.read_varint_u32()? as usize;
            if n_sl > limits.max_slices_per_object {
                return Err(PackError::AllocationLimitExceeded("slices per object"));
            }
            page_budget.charge_vec::<Vec<ChunkRef>>(n_sl, "object slices")?;
            let mut slice_chunks = checked_vec_capacity(
                n_sl,
                limits.max_slices_per_object,
                r_slc.remaining(),
                1,
                "object slices",
            )?;
            for _ in 0..n_sl {
                let n_cr = r_slc.read_varint_u32()? as usize;
                page_budget.charge_vec::<ChunkRef>(n_cr, "slice chunks")?;
                let mut crs = checked_vec_capacity(
                    n_cr,
                    limits.max_chunks,
                    r_slc.remaining(),
                    1,
                    "slice chunks",
                )?;
                let mut prev_local = 0i64;
                for _ in 0..n_cr {
                    let tag = r_slc.read_varint_u32()?;
                    if (tag & 1) == 0 {
                        let zz = tag >> 1;
                        let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
                        prev_local = prev_local
                            .checked_add(delta)
                            .ok_or(PackError::OutOfRangeOrdinal("chunk delta overflow"))?;
                        if prev_local < 0 || (prev_local as usize) >= self.n_chunks {
                            return Err(PackError::OutOfRangeOrdinal("local chunk ordinal"));
                        }
                        crs.push(ChunkRef::Local(prev_local as u32));
                    } else {
                        let ext_obj_idx = tag >> 1;
                        let offset = r_slc.read_varint_u32()?;
                        let clen = r_slc.read_varint_u32()?;
                        if (ext_obj_idx as usize) >= self.n_refs {
                            return Err(PackError::OutOfRangeOrdinal("borrowed external ordinal"));
                        }
                        crs.push(ChunkRef::BorrowedExternal {
                            ext_obj_idx,
                            offset,
                            len: clen,
                        });
                    }
                }
                slice_chunks.push(crs);
            }

            let unwrap_tree = if let Some(&(us, ue)) = self.unwrap_tree_spans.get(&(oid as u32)) {
                let mut r_u = CursorReader::new(&self.tables_raw[us..ue]);
                Some(StoredUnwrapTree::decode(
                    &mut r_u,
                    limits,
                    0,
                    &mut page_budget,
                )?)
            } else {
                None
            };

            rows.push(ObjectRow {
                id: oid as u32,
                sha256,
                raw_len,
                block,
                start,
                len,
                stages,
                slice_chunks,
                unwrap_tree,
            });
        }

        let est_bytes = page_budget.used();
        Ok((rows, est_bytes))
    }
}

/// Parsed streaming flat pack metadata (no block payloads and no eager `ObjectRow` vecs).
pub(crate) struct ParsedFlatPack {
    pub blocks: Vec<BlockMeta>,
    pub chunks: Vec<ChunkLoc>,
    pub objects: PagedObjectTable,
    pub sha_to_obj: HashMap<[u8; 32], usize>,
    pub manifest: Vec<ManifestRow>,
    pub identifiers: Vec<IdentifierRow>,
    pub ref_graph: Vec<RefEdgeRow>,
    pub search_index: Vec<SearchIndexRow>,
    pub references: Vec<ReferenceRow>,
    pub meta: Vec<(String, Vec<u8>)>,
}

enum TablesRawBuf<'a> {
    Borrowed(&'a [u8]),
    Owned(Arc<[u8]>),
}

impl TablesRawBuf<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            TablesRawBuf::Borrowed(s) => s,
            TablesRawBuf::Owned(a) => a,
        }
    }

    fn into_arc(self) -> Option<Arc<[u8]>> {
        match self {
            TablesRawBuf::Borrowed(_) => None,
            TablesRawBuf::Owned(a) => Some(a),
        }
    }
}

/// Shared flat-pack open validation and `AllocBudget` accounting used by BOTH `parse_flat_source`
/// (reader) and `validate_readable_under` / `to_flat_bytes_checked` (writer).
///
/// When `VALIDATE_ONLY == true`, runs every bounds check and `AllocBudget` charge/release in the
/// exact same order as the reader without materializing decoded row collections.
fn open_flat_sections_inner<'a, const VALIDATE_ONLY: bool, F>(
    index_buf: &[u8],
    header_len: u64,
    index_off: u64,
    limits: &Limits,
    load_tables_raw: F,
) -> Result<(Option<ParsedFlatPack>, usize), PackError>
where
    F: FnOnce(&SharedStr, u64, usize, usize, [u8; 32]) -> Result<TablesRawBuf<'a>, PackError>,
{
    let index_len = index_buf.len();
    if index_len > limits.max_table_len {
        return Err(PackError::AllocationLimitExceeded("index_len"));
    }

    let mut budget = AllocBudget::new(limits.max_total_alloc);
    budget.charge(index_len, "total_alloc(index)")?;
    let (block_metas, tables_codec_id, tables_off, tables_comp_len, tables_raw_len, tables_sha) =
        parse_index_section(index_buf, header_len, index_off, limits, &mut budget)?;
    budget.release(index_len);

    budget.charge(tables_comp_len, "total_alloc(tables_comp)")?;
    budget.charge(tables_raw_len, "total_alloc(tables_raw)")?;
    let tables_buf = load_tables_raw(
        &tables_codec_id,
        tables_off,
        tables_comp_len,
        tables_raw_len,
        tables_sha,
    )?;
    budget.release(tables_comp_len);

    let parsed = decode_tables_blob_paged_inner::<VALIDATE_ONLY>(
        tables_buf,
        block_metas,
        limits,
        &mut budget,
    )?;
    Ok((parsed, budget.peak()))
}

fn validate_flat_open_sections(
    index_buf: &[u8],
    header_len: u64,
    index_off: u64,
    tables_raw: &[u8],
    limits: &Limits,
) -> Result<usize, PackError> {
    let (_parsed, peak) = open_flat_sections_inner::<true, _>(
        index_buf,
        header_len,
        index_off,
        limits,
        |_codec, _off, _comp_len, _raw_len, _sha| Ok(TablesRawBuf::Borrowed(tables_raw)),
    )?;
    Ok(peak)
}

/// Parse and verify a flat pack from any [`PackByteSource`] without copying blocks or eagerly
/// materializing per-object slice/stage vectors.
pub(crate) fn parse_flat_source(
    source: &dyn PackByteSource,
    codecs: &CodecRegistry,
    limits: &Limits,
) -> Result<ParsedFlatPack, PackError> {
    let total_len = source.byte_len();
    let header_len = (FLAT_HEADER_MAGIC.len() + 4) as u64;
    if total_len < header_len + FLAT_FOOTER_LEN as u64 {
        return Err(PackError::Truncated);
    }

    let mut hdr = [0u8; 12];
    source.read_exact_at(0, &mut hdr)?;
    if &hdr[..8] != FLAT_HEADER_MAGIC {
        return Err(PackError::BadMagic);
    }
    let version = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if version != FORMAT_VERSION {
        return Err(PackError::UnsupportedVersion(version));
    }

    let fstart = total_len - FLAT_FOOTER_LEN as u64;
    let mut footer = [0u8; FLAT_FOOTER_LEN];
    source.read_exact_at(fstart, &mut footer)?;
    if &footer[48..56] != FLAT_FOOTER_MAGIC {
        return Err(PackError::BadMagic);
    }
    let index_off = u64::from_le_bytes(footer[0..8].try_into().unwrap());
    let index_len_u64 = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let index_len = usize::try_from(index_len_u64)
        .map_err(|_| PackError::AllocationLimitExceeded("index_len"))?;
    let mut expected_index_sha = [0u8; 32];
    expected_index_sha.copy_from_slice(&footer[16..48]);

    if index_len > limits.max_table_len || index_len > limits.max_total_alloc {
        return Err(PackError::AllocationLimitExceeded("index_len"));
    }
    let index_end = index_off
        .checked_add(index_len_u64)
        .ok_or(PackError::Truncated)?;
    if index_off < header_len || index_end != fstart {
        return Err(PackError::Truncated);
    }

    let mut index_buf = vec![0u8; index_len];
    source.read_exact_at(index_off, &mut index_buf)?;
    if sha256_bytes(&index_buf) != expected_index_sha {
        return Err(PackError::FooterDigestMismatch);
    }

    let (parsed, _peak) = open_flat_sections_inner::<false, _>(
        &index_buf,
        header_len,
        index_off,
        limits,
        |tables_codec_id, tables_off, tables_comp_len, tables_raw_len, tables_sha| {
            let mut tables_comp = vec![0u8; tables_comp_len];
            source.read_exact_at(tables_off, &mut tables_comp)?;
            let tcodec = codecs.get(tables_codec_id)?;
            let tables_raw_vec = tcodec.decompress(&tables_comp, tables_raw_len, limits)?;
            drop(tables_comp);
            if sha256_bytes(&tables_raw_vec) != tables_sha {
                return Err(PackError::CorruptData("tables SHA-256 mismatch".into()));
            }
            Ok(TablesRawBuf::Owned(Arc::from(tables_raw_vec)))
        },
    )?;
    Ok(parsed.expect("VALIDATE_ONLY=false always returns Some"))
}

type ParsedIndexTuple = (Vec<BlockMeta>, SharedStr, u64, usize, usize, [u8; 32]);

fn encode_index_section(
    blocks: &[BlockRow],
    block_entries: &[(u64, u64)],
    tables_codec_id: &str,
    tables_off: u64,
    tables_comp_len: u64,
    tables_raw_len: u64,
    tables_sha: &[u8; 32],
) -> Vec<u8> {
    let mut index_buf = Vec::with_capacity(blocks.len() * 64 + 128);
    encode_varint_u32(blocks.len() as u32, &mut index_buf);
    for (b, &(off, clen)) in blocks.iter().zip(block_entries.iter()) {
        encode_varint_u32(b.id, &mut index_buf);
        encode_len_prefixed(b.method.as_bytes(), &mut index_buf);
        encode_varint_u64(off, &mut index_buf);
        encode_varint_u64(clen, &mut index_buf);
        encode_varint_u32(b.raw_len, &mut index_buf);
        index_buf.extend_from_slice(&b.sha256);
    }
    encode_len_prefixed(tables_codec_id.as_bytes(), &mut index_buf);
    encode_varint_u64(tables_off, &mut index_buf);
    encode_varint_u64(tables_comp_len, &mut index_buf);
    encode_varint_u64(tables_raw_len, &mut index_buf);
    index_buf.extend_from_slice(tables_sha);
    index_buf
}

fn parse_index_section(
    index_slice: &[u8],
    header_len: u64,
    index_off: u64,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<ParsedIndexTuple, PackError> {
    let mut r = CursorReader::new(index_slice);
    let n_blocks = r.read_varint_u32()? as usize;
    budget.charge_vec::<BlockMeta>(n_blocks, "blocks")?;
    let mut blocks =
        checked_vec_capacity(n_blocks, limits.max_blocks, r.remaining(), 36, "blocks")?;
    let mut method_intern: HashMap<String, SharedStr> = HashMap::new();

    for expected_id in 0..n_blocks {
        let id = r.read_varint_u32()?;
        if id as usize != expected_id {
            return Err(PackError::CorruptData("non-sequential block id".into()));
        }
        let method_raw = r.read_len_prefixed_str(64, "block codec id")?;
        let method = if let Some(existing) = method_intern.get(&method_raw) {
            existing.clone()
        } else {
            budget.charge(method_raw.len(), "block codec id")?;
            let shared = SharedStr::from(method_raw.as_str());
            method_intern.insert(method_raw, shared.clone());
            shared
        };
        let off = r.read_varint_u64()?;
        let clen = r.read_varint_u64()?;
        let raw_len = r.read_varint_u32()?;
        let sha256 = r.read_array::<32>()?;
        if raw_len as usize > limits.max_block_raw_len
            || clen > (limits.max_block_raw_len.saturating_add(1 << 20)) as u64
        {
            return Err(PackError::AllocationLimitExceeded("block len"));
        }
        let end = off.checked_add(clen).ok_or(PackError::Truncated)?;
        if off < header_len || end > index_off {
            return Err(PackError::Truncated);
        }
        blocks.push(BlockMeta {
            id,
            method,
            offset: off,
            comp_len: clen,
            raw_len,
            sha256,
        });
    }

    let tables_codec_id = r.read_len_prefixed_shared_str(64, "tables codec id", budget)?;
    let tables_off = r.read_varint_u64()?;
    let tables_comp_len_u64 = r.read_varint_u64()?;
    let tables_raw_len_u64 = r.read_varint_u64()?;
    let tables_sha = r.read_array::<32>()?;
    if r.remaining() != 0 {
        return Err(PackError::CorruptData("trailing bytes in index".into()));
    }
    let tables_comp_len = usize::try_from(tables_comp_len_u64)
        .map_err(|_| PackError::AllocationLimitExceeded("tables len"))?;
    let tables_raw_len = usize::try_from(tables_raw_len_u64)
        .map_err(|_| PackError::AllocationLimitExceeded("tables len"))?;
    if tables_raw_len > limits.max_table_len || tables_comp_len > limits.max_table_len {
        return Err(PackError::AllocationLimitExceeded("tables len"));
    }
    let tables_end = tables_off
        .checked_add(tables_comp_len_u64)
        .ok_or(PackError::Truncated)?;
    if tables_off < header_len || tables_end > index_off {
        return Err(PackError::Truncated);
    }

    // Verify ALL block regions lie strictly inside header_len..tables_off and are pairwise disjoint!
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(blocks.len());
    for b in &blocks {
        let end = b.offset + b.comp_len;
        if end > tables_off {
            return Err(PackError::CorruptData(
                "block region overlaps tables section".into(),
            ));
        }
        spans.push((b.offset, end));
    }
    spans.sort_unstable();
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(PackError::CorruptData(
                "overlapping block regions in flat pack".into(),
            ));
        }
    }

    Ok((
        blocks,
        tables_codec_id,
        tables_off,
        tables_comp_len,
        tables_raw_len,
        tables_sha,
    ))
}

fn decode_tables_blob_paged_inner<const VALIDATE_ONLY: bool>(
    tables_buf: TablesRawBuf<'_>,
    blocks: Vec<BlockMeta>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Option<ParsedFlatPack>, PackError> {
    let tables_slice = tables_buf.as_slice();
    let mut r = CursorReader::new(tables_slice);

    // 1. Chunks (two-cursor lockstep pass avoids allocating a temporary block-id Vec)
    let n_chunks = r.read_varint_u32()? as usize;
    budget.charge_vec::<ChunkLoc>(n_chunks, "chunks")?;
    check_vec_bounds(n_chunks, limits.max_chunks, r.remaining(), 1, "chunks")?;
    let bids_start = r.pos();
    let mut cur_bid = 0u32;
    for _ in 0..n_chunks {
        cur_bid = cur_bid
            .checked_add(r.read_varint_u32()?)
            .ok_or(PackError::OutOfRangeOrdinal("chunk block_id overflow"))?;
        if (cur_bid as usize) >= blocks.len() {
            return Err(PackError::OutOfRangeOrdinal("chunk block_id"));
        }
    }
    let mut r_bid = CursorReader::new(tables_slice);
    r_bid.set_pos(bids_start)?;
    let mut chunks = if VALIDATE_ONLY {
        Vec::new()
    } else {
        Vec::with_capacity(n_chunks.min(65_536))
    };
    let mut blk_off = 0u32;
    let mut last_bid = u32::MAX;
    let mut bid_acc = 0u32;
    for _ in 0..n_chunks {
        bid_acc = bid_acc
            .checked_add(r_bid.read_varint_u32()?)
            .ok_or(PackError::OutOfRangeOrdinal("chunk block_id overflow"))?;
        let bid = bid_acc;
        let len = r.read_varint_u32()?;
        if bid != last_bid {
            blk_off = 0;
            last_bid = bid;
        }
        let block_meta = blocks
            .get(bid as usize)
            .ok_or(PackError::OutOfRangeOrdinal("chunk block_id"))?;
        let end = blk_off
            .checked_add(len)
            .ok_or(PackError::OutOfRangeOrdinal("chunk end overflow"))?;
        if end > block_meta.raw_len {
            return Err(PackError::OutOfRangeOrdinal("chunk exceeds block raw_len"));
        }
        if !VALIDATE_ONLY {
            chunks.push(ChunkLoc {
                block_id: bid,
                offset: blk_off,
                len,
                decoded_len: 0,
            });
        }
        blk_off = end;
    }
    let mut chunk_iter = chunks.iter_mut();
    for _ in 0..n_chunks {
        let dlen = r.read_varint_u32()?;
        if dlen as usize > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("chunk decoded_len"));
        }
        if let Some(c) = chunk_iter.next() {
            c.decoded_len = dlen;
        }
    }

    // 2. Stage string dictionary (interned as SharedStr)
    let n_stages = r.read_varint_u32()? as usize;
    let mut stage_dict = if VALIDATE_ONLY {
        check_vec_bounds(n_stages, 1024, r.remaining(), 1, "stage dict")?;
        Vec::new()
    } else {
        checked_vec_capacity(n_stages, 1024, r.remaining(), 1, "stage dict")?
    };
    for _ in 0..n_stages {
        if let Some(s) =
            r.read_len_prefixed_shared_str_charged::<VALIDATE_ONLY>(128, "stage id", budget)?
        {
            stage_dict.push(s);
        }
    }

    // 3. Objects — single-pass streaming validation + page checkpoints every OBJECT_PAGE_SIZE!
    let n_objs = r.read_varint_u32()? as usize;
    if n_objs > limits.max_objects {
        return Err(PackError::AllocationLimitExceeded("objects"));
    }
    let shas_bytes = n_objs
        .checked_mul(32)
        .ok_or(PackError::AllocationLimitExceeded("objects"))?;
    if shas_bytes > r.remaining() {
        return Err(PackError::Truncated);
    }
    let shas_off = r.pos();
    // Charge sha_to_obj map memory (~48 bytes per entry) and temporary all_shas slice
    budget.charge(
        n_objs
            .checked_mul(48)
            .ok_or(PackError::AllocationLimitExceeded("sha_to_obj"))?,
        "sha_to_obj",
    )?;
    budget.charge_vec::<[u8; 32]>(n_objs, "object shas")?;
    let (sha_to_obj, all_shas) = if VALIDATE_ONLY {
        r.read_exact_slice(shas_bytes)?;
        (HashMap::new(), Vec::new())
    } else {
        let mut map = HashMap::with_capacity(n_objs.min(65_536));
        let mut shas = Vec::with_capacity(n_objs.min(65_536));
        for i in 0..n_objs {
            let sha = r.read_array::<32>()?;
            map.insert(sha, i);
            shas.push(sha);
        }
        (map, shas)
    };

    let num_pages = n_objs.div_ceil(OBJECT_PAGE_SIZE);
    budget.charge_vec::<ObjectPageCheckpoint>(num_pages, "object checkpoints")?;
    let mut checkpoints = if VALIDATE_ONLY {
        Vec::new()
    } else {
        vec![
            ObjectPageCheckpoint {
                raw_len_off: 0,
                block_off: 0,
                start_off: 0,
                len_off: 0,
                stages_off: 0,
                slices_off: 0,
            };
            num_pages
        ]
    };

    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].raw_len_off = r.pos();
        }
        let rl = r.read_varint_u32()?;
        if rl as usize > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("object raw_len"));
        }
    }
    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].block_off = r.pos();
        }
        let _blk = r.read_varint_u32()?;
    }
    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].start_off = r.pos();
        }
        let _st = r.read_varint_u32()?;
    }
    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].len_off = r.pos();
        }
        let _ln = r.read_varint_u32()?;
    }
    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].stages_off = r.pos();
        }
        let sc = r.read_varint_u32()? as usize;
        if sc > 64 {
            return Err(PackError::AllocationLimitExceeded("object stages"));
        }
        for _ in 0..sc {
            let si = r.read_varint_u32()? as usize;
            if si >= n_stages {
                return Err(PackError::OutOfRangeOrdinal("stage dict index"));
            }
        }
    }

    let mut max_borrowed_ext: Option<u32> = None;
    for i in 0..n_objs {
        if !VALIDATE_ONLY && i.is_multiple_of(OBJECT_PAGE_SIZE) {
            checkpoints[i / OBJECT_PAGE_SIZE].slices_off = r.pos();
        }
        let n_sl = r.read_varint_u32()? as usize;
        if n_sl > limits.max_slices_per_object {
            return Err(PackError::AllocationLimitExceeded("slices per object"));
        }
        for _ in 0..n_sl {
            let n_cr = r.read_varint_u32()? as usize;
            if n_cr > limits.max_chunks {
                return Err(PackError::AllocationLimitExceeded("slice chunks"));
            }
            let mut prev_local = 0i64;
            for _ in 0..n_cr {
                let tag = r.read_varint_u32()?;
                if (tag & 1) == 0 {
                    let zz = tag >> 1;
                    let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
                    prev_local = prev_local
                        .checked_add(delta)
                        .ok_or(PackError::OutOfRangeOrdinal("chunk delta overflow"))?;
                    if prev_local < 0 || (prev_local as usize) >= n_chunks {
                        return Err(PackError::OutOfRangeOrdinal("local chunk ordinal"));
                    }
                } else {
                    let ext_obj_idx = tag >> 1;
                    let _offset = r.read_varint_u32()?;
                    let _len = r.read_varint_u32()?;
                    max_borrowed_ext = Some(match max_borrowed_ext {
                        Some(m) => m.max(ext_obj_idx),
                        None => ext_obj_idx,
                    });
                }
            }
        }
    }

    let n_unwrapped = r.read_varint_u32()? as usize;
    if n_unwrapped > n_objs {
        return Err(PackError::OutOfRangeOrdinal("unwrapped object count"));
    }
    budget.charge(
        n_unwrapped
            .checked_mul(24)
            .ok_or(PackError::AllocationLimitExceeded("unwrap spans"))?,
        "unwrap spans",
    )?;
    let mut unwrap_tree_spans = if VALIDATE_ONLY {
        HashMap::new()
    } else {
        HashMap::with_capacity(n_unwrapped.min(4096))
    };
    for _ in 0..n_unwrapped {
        let oid = r.read_varint_u32()?;
        if (oid as usize) >= n_objs {
            return Err(PackError::OutOfRangeOrdinal("unwrap object id"));
        }
        let start_u = r.pos();
        StoredUnwrapTree::skip_validate(&mut r, limits, 0)?;
        let end_u = r.pos();
        if !VALIDATE_ONLY {
            unwrap_tree_spans.insert(oid, (start_u, end_u));
        }
    }

    // 4. Identifiers
    let identifiers = decode_identifiers_section_inner::<VALIDATE_ONLY>(&mut r, limits, budget)?;

    // 5. External references
    let (references, n_refs) =
        decode_references_section_inner::<VALIDATE_ONLY>(&mut r, n_objs, limits, budget)?;
    if let Some(max_ext) = max_borrowed_ext
        && (max_ext as usize) >= n_refs
    {
        return Err(PackError::OutOfRangeOrdinal("borrowed external ordinal"));
    }

    // 6. Meta
    let meta = decode_meta_section_inner::<VALIDATE_ONLY>(&mut r, limits, budget)?;

    // 7-9. Manifest, RefGraph, SearchIndex
    let (manifest, ref_graph, search_index) = if r.remaining() == 0 {
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        let shas_opt = if VALIDATE_ONLY {
            None
        } else {
            Some(all_shas.as_slice())
        };
        let m = decode_manifest_section_inner::<VALIDATE_ONLY>(
            &mut r, n_objs, shas_opt, limits, budget,
        )?;
        let rg = decode_ref_graph_section_inner::<VALIDATE_ONLY>(&mut r, limits, budget)?;
        let si = decode_search_index_section_inner::<VALIDATE_ONLY>(&mut r, limits, budget)?;
        (m, rg, si)
    };

    if r.remaining() != 0 {
        return Err(PackError::CorruptData(
            "trailing bytes in tables blob".into(),
        ));
    }

    // Release temporary `all_shas` vector (shas live inside `tables_raw`!)
    let shas_mem = n_objs * std::mem::size_of::<[u8; 32]>();
    drop(all_shas);
    budget.release(shas_mem);

    if VALIDATE_ONLY {
        return Ok(None);
    }

    let tables_raw = tables_buf
        .into_arc()
        .expect("VALIDATE_ONLY=false always has Owned Arc<[u8]>");
    let objects = PagedObjectTable {
        tables_raw,
        stage_dict,
        n_objs,
        n_chunks,
        n_refs,
        shas_off,
        checkpoints,
        unwrap_tree_spans,
    };

    Ok(Some(ParsedFlatPack {
        blocks,
        chunks,
        objects,
        sha_to_obj,
        manifest,
        identifiers,
        ref_graph,
        search_index,
        references,
        meta,
    }))
}

fn decode_identifiers_section(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<IdentifierRow>, PackError> {
    decode_identifiers_section_inner::<false>(r, limits, budget)
}

fn decode_identifiers_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<IdentifierRow>, PackError> {
    let n_id_rows = r.read_varint_u32()? as usize;
    budget.charge_vec::<IdentifierRow>(n_id_rows, "identifier rows")?;
    let mut identifiers = if VALIDATE_ONLY {
        check_vec_bounds(n_id_rows, 64, r.remaining(), 4, "identifier rows")?;
        Vec::new()
    } else {
        checked_vec_capacity(n_id_rows, 64, r.remaining(), 4, "identifier rows")?
    };
    for _ in 0..n_id_rows {
        let kind_s = r.read_len_prefixed_str_slice(64, "identifier kind")?;
        budget.charge(kind_s.len(), "identifier kind")?;
        let width = r.read_u8()?;
        let entries_s = r.read_len_prefixed_bytes(limits.max_table_len, "identifier entries")?;
        budget.charge(entries_s.len(), "identifier entries")?;
        let mask_width = r.read_u8()?;
        let masks_s = r.read_len_prefixed_bytes(limits.max_table_len, "identifier masks")?;
        budget.charge(masks_s.len(), "identifier masks")?;
        if !VALIDATE_ONLY {
            identifiers.push(IdentifierRow {
                kind: kind_s.to_string(),
                width,
                entries: entries_s.to_vec(),
                block_masks: masks_s.to_vec(),
                mask_width,
            });
        }
    }
    Ok(identifiers)
}

fn decode_references_section(
    r: &mut CursorReader<'_>,
    n_objs: usize,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<ReferenceRow>, PackError> {
    Ok(decode_references_section_inner::<false>(r, n_objs, limits, budget)?.0)
}

fn decode_references_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    n_objs: usize,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<(Vec<ReferenceRow>, usize), PackError> {
    let n_kinds = r.read_varint_u32()? as usize;
    let mut kind_dict = if VALIDATE_ONLY {
        check_vec_bounds(n_kinds, 256, r.remaining(), 1, "ref kinds")?;
        Vec::new()
    } else {
        checked_vec_capacity(n_kinds, 256, r.remaining(), 1, "ref kinds")?
    };
    for _ in 0..n_kinds {
        if let Some(k) =
            r.read_len_prefixed_shared_str_charged::<VALIDATE_ONLY>(64, "ref kind", budget)?
        {
            kind_dict.push(k);
        }
    }
    let n_refs = r.read_varint_u32()? as usize;
    budget.charge_vec::<ReferenceRow>(n_refs, "references")?;
    let mut ref_oids = if VALIDATE_ONLY {
        check_vec_bounds(n_refs, limits.max_objects, r.remaining(), 1, "references")?;
        Vec::new()
    } else {
        checked_vec_capacity(n_refs, limits.max_objects, r.remaining(), 1, "references")?
    };
    for _ in 0..n_refs {
        let oid = r.read_varint_u32()?;
        if (oid as usize) >= n_objs {
            return Err(PackError::OutOfRangeOrdinal("reference obj_id"));
        }
        if !VALIDATE_ONLY {
            ref_oids.push(oid);
        }
    }
    let mut ref_kinds = if VALIDATE_ONLY {
        Vec::new()
    } else {
        Vec::with_capacity(n_refs.min(65_536))
    };
    for _ in 0..n_refs {
        let ki = r.read_varint_u32()? as usize;
        if ki >= n_kinds {
            return Err(PackError::OutOfRangeOrdinal("reference kind index"));
        }
        if !VALIDATE_ONLY {
            ref_kinds.push(kind_dict[ki].clone());
        }
    }
    let mut ref_groups = if VALIDATE_ONLY {
        Vec::new()
    } else {
        Vec::with_capacity(n_refs.min(65_536))
    };
    for _ in 0..n_refs {
        let g = r.read_varint_u32()? as u16;
        if !VALIDATE_ONLY {
            ref_groups.push(g);
        }
    }
    let mut references = if VALIDATE_ONLY {
        Vec::new()
    } else {
        Vec::with_capacity(n_refs.min(65_536))
    };
    for i in 0..n_refs {
        let loc_s = r.read_len_prefixed_bytes(4096, "reference locator")?;
        budget.charge(loc_s.len(), "reference locator")?;
        if !VALIDATE_ONLY {
            references.push(ReferenceRow {
                obj_id: ref_oids[i],
                kind: std::mem::take(&mut ref_kinds[i]),
                locator: loc_s.to_vec(),
                group_id: ref_groups[i],
            });
        }
    }
    Ok((references, n_refs))
}

fn decode_meta_section(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<(String, Vec<u8>)>, PackError> {
    decode_meta_section_inner::<false>(r, limits, budget)
}

fn decode_meta_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<(String, Vec<u8>)>, PackError> {
    let n_meta = r.read_varint_u32()? as usize;
    budget.charge_vec::<(String, Vec<u8>)>(n_meta, "meta rows")?;
    let mut meta = if VALIDATE_ONLY {
        check_vec_bounds(n_meta, 4096, r.remaining(), 2, "meta rows")?;
        Vec::new()
    } else {
        checked_vec_capacity(n_meta, 4096, r.remaining(), 2, "meta rows")?
    };
    for _ in 0..n_meta {
        let k_s = r.read_len_prefixed_str_slice(256, "meta key")?;
        budget.charge(k_s.len(), "meta key")?;
        let v_s = r.read_len_prefixed_bytes(limits.max_table_len, "meta value")?;
        budget.charge(v_s.len(), "meta value")?;
        if !VALIDATE_ONLY {
            meta.push((k_s.to_string(), v_s.to_vec()));
        }
    }
    Ok(meta)
}

/// One compressed solid block row (maps to SQL `blocks` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRow {
    pub id: u32,
    pub method: SharedStr,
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
    /// Ordered interned ASCII stage ids applied to this object.
    pub stages: Vec<SharedStr>,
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
    /// External source kind (e.g. `"git"`), interned.
    pub kind: SharedStr,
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

    /// Verify per-object, per-block, per-chunk, and per-object-page limits enforced on read.
    pub(crate) fn validate_per_object_limits(&self, limits: &Limits) -> Result<(), PackError> {
        if self.objects.len() > limits.max_objects {
            return Err(PackError::AllocationLimitExceeded("objects"));
        }
        if self.blocks.len() > limits.max_blocks {
            return Err(PackError::AllocationLimitExceeded("blocks"));
        }
        if self.chunks.len() > limits.max_chunks {
            return Err(PackError::AllocationLimitExceeded("chunks"));
        }

        for b in &self.blocks {
            if b.raw_len as usize > limits.max_block_raw_len
                || b.data.len() > limits.max_block_raw_len.saturating_add(1 << 20)
            {
                return Err(PackError::AllocationLimitExceeded("block len"));
            }
        }
        for c in &self.chunks {
            let blk = self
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
            if c.decoded_len as usize > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("chunk decoded_len"));
            }
        }

        let max_slices_total = limits.max_object_len.min(limits.max_total_alloc);
        let mut touched_blocks: HashSet<u32> = HashSet::new();
        for o in &self.objects {
            if o.raw_len as usize > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("object raw_len"));
            }
            if o.slice_chunks.len() > limits.max_slices_per_object {
                return Err(PackError::AllocationLimitExceeded("slices per object"));
            }
            touched_blocks.clear();
            let mut slice_bytes = 0usize;
            for sl in &o.slice_chunks {
                for cr in sl {
                    match *cr {
                        ChunkRef::Local(cid) => {
                            let loc = self
                                .chunks
                                .get(cid as usize)
                                .ok_or(PackError::OutOfRangeOrdinal("object chunk_id"))?;
                            touched_blocks.insert(loc.block_id);
                            if touched_blocks.len() > limits.max_blocks_per_read {
                                return Err(PackError::AllocationLimitExceeded(
                                    "max_blocks_per_read",
                                ));
                            }
                            slice_bytes = slice_bytes.checked_add(loc.decoded_len as usize).ok_or(
                                PackError::AllocationLimitExceeded("reconstructed slices"),
                            )?;
                            if slice_bytes > max_slices_total {
                                return Err(PackError::AllocationLimitExceeded(
                                    "reconstructed slices",
                                ));
                            }
                        }
                        ChunkRef::BorrowedExternal {
                            ext_obj_idx, len, ..
                        } => {
                            if (ext_obj_idx as usize) >= self.references.len() {
                                return Err(PackError::OutOfRangeOrdinal(
                                    "object borrowed external ordinal",
                                ));
                            }
                            slice_bytes = slice_bytes.checked_add(len as usize).ok_or(
                                PackError::AllocationLimitExceeded("reconstructed slices"),
                            )?;
                            if slice_bytes > max_slices_total {
                                return Err(PackError::AllocationLimitExceeded(
                                    "reconstructed slices",
                                ));
                            }
                        }
                    }
                }
            }
        }

        // Verify every OBJECT_PAGE_SIZE page passes PagedObjectTable::decode_page budget.
        let mut unwrap_buf = Vec::new();
        for page in self.objects.chunks(OBJECT_PAGE_SIZE) {
            let mut page_budget = AllocBudget::new(limits.max_total_alloc);
            page_budget.charge_vec::<ObjectRow>(page.len(), "object page")?;
            for o in page {
                page_budget.charge_vec::<SharedStr>(o.stages.len(), "object stages")?;
                page_budget.charge_vec::<Vec<ChunkRef>>(o.slice_chunks.len(), "object slices")?;
                for sl in &o.slice_chunks {
                    page_budget.charge_vec::<ChunkRef>(sl.len(), "slice chunks")?;
                }
                if let Some(ref tree) = o.unwrap_tree {
                    unwrap_buf.clear();
                    tree.encode(&mut unwrap_buf);
                    let mut r_u = CursorReader::new(&unwrap_buf);
                    let _ = StoredUnwrapTree::decode(&mut r_u, limits, 0, &mut page_budget)?;
                }
            }
        }
        Ok(())
    }

    /// Verify at write time that a reader enforcing `limits` can open this pack and read every
    /// object, using the exact same open-time `AllocBudget` accounting as [`parse_flat_source`].
    pub(crate) fn validate_readable_under(&self, limits: &Limits) -> Result<(), PackError> {
        self.validate_per_object_limits(limits)?;

        let tables_raw = self.encode_tables_blob();
        if tables_raw.len() > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("tables len"));
        }
        let header_len = (FLAT_HEADER_MAGIC.len() + 4) as u64;
        let mut cursor = header_len;
        let mut block_entries = Vec::with_capacity(self.blocks.len());
        for b in &self.blocks {
            let clen = b.data.len() as u64;
            block_entries.push((cursor, clen));
            cursor = cursor.saturating_add(clen);
        }
        let tables_off = cursor;
        let tables_codec_id = self
            .meta_get("meta_codec")
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("zstd/1");
        let index_buf = encode_index_section(
            &self.blocks,
            &block_entries,
            tables_codec_id,
            tables_off,
            0,
            tables_raw.len() as u64,
            &[0u8; 32],
        );
        let _ =
            validate_flat_open_sections(&index_buf, header_len, tables_off, &tables_raw, limits)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn flat_open_peak_alloc_bytes(
        &self,
        tables_codec_id: &str,
        codecs: &CodecRegistry,
    ) -> Result<usize, PackError> {
        let header_len = (FLAT_HEADER_MAGIC.len() + 4) as u64;
        let mut cursor = header_len;
        let mut block_entries = Vec::with_capacity(self.blocks.len());
        for b in &self.blocks {
            let clen = b.data.len() as u64;
            block_entries.push((cursor, clen));
            cursor = cursor.saturating_add(clen);
        }
        let tables_raw = self.encode_tables_blob();
        let tables_sha = sha256_bytes(&tables_raw);
        let tcodec = codecs.get(tables_codec_id)?;
        let tables_comp = tcodec.compress(&tables_raw)?;
        let tables_off = cursor;
        let index_off = tables_off.saturating_add(tables_comp.len() as u64);
        let index_buf = encode_index_section(
            &self.blocks,
            &block_entries,
            tables_codec_id,
            tables_off,
            tables_comp.len() as u64,
            tables_raw.len() as u64,
            &tables_sha,
        );
        let unbounded = Limits {
            max_total_alloc: usize::MAX,
            max_table_len: usize::MAX,
            ..Limits::default()
        };
        validate_flat_open_sections(&index_buf, header_len, index_off, &tables_raw, &unbounded)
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

    /// Decode logical tables blob safely with interned strings and cumulative allocation checks.
    pub fn decode_tables_blob(
        data: &[u8],
        blocks: Vec<BlockRow>,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let mut budget = AllocBudget::new(limits.max_total_alloc);
        Self::decode_tables_blob_with_budget(data, blocks, limits, &mut budget)
    }

    fn decode_tables_blob_with_budget(
        data: &[u8],
        blocks: Vec<BlockRow>,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Self, PackError> {
        let mut r = CursorReader::new(data);

        // 1. Chunks
        let n_chunks = r.read_varint_u32()? as usize;
        budget.charge_vec::<ChunkLoc>(n_chunks, "chunks")?;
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

        // 2. Stage string dictionary (interned as SharedStr)
        let n_stages = r.read_varint_u32()? as usize;
        let mut stage_dict = checked_vec_capacity(n_stages, 1024, r.remaining(), 1, "stage dict")?;
        for _ in 0..n_stages {
            stage_dict.push(r.read_len_prefixed_shared_str(128, "stage id", budget)?);
        }

        // 3. Objects
        let n_objs = r.read_varint_u32()? as usize;
        budget.charge_vec::<ObjectRow>(n_objs, "objects")?;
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
        let mut obj_stages: Vec<Vec<SharedStr>> = Vec::with_capacity(n_objs.min(65_536));
        for _ in 0..n_objs {
            let sc = r.read_varint_u32()? as usize;
            budget.charge_vec::<SharedStr>(sc, "object stages")?;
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
        for _ in 0..n_objs {
            let n_sl = r.read_varint_u32()? as usize;
            if n_sl > limits.max_slices_per_object {
                return Err(PackError::AllocationLimitExceeded("slices per object"));
            }
            budget.charge_vec::<Vec<ChunkRef>>(n_sl, "object slices")?;
            let mut slices = checked_vec_capacity(
                n_sl,
                limits.max_slices_per_object,
                r.remaining(),
                1,
                "object slices",
            )?;
            for _ in 0..n_sl {
                let n_cr = r.read_varint_u32()? as usize;
                budget.charge_vec::<ChunkRef>(n_cr, "slice chunks")?;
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
            let tree = StoredUnwrapTree::decode(&mut r, limits, 0, budget)?;
            let obj = objects
                .get_mut(oid)
                .ok_or(PackError::OutOfRangeOrdinal("unwrap object id"))?;
            obj.unwrap_tree = Some(tree);
        }

        // 4. Identifiers
        let identifiers = decode_identifiers_section(&mut r, limits, budget)?;

        // 5. External references
        let references = decode_references_section(&mut r, objects.len(), limits, budget)?;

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
        let meta = decode_meta_section(&mut r, limits, budget)?;

        let (manifest, ref_graph, search_index) = if r.remaining() == 0 {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            let m = decode_manifest_section(&mut r, &shas, limits, budget)?;
            let rg = decode_ref_graph_section(&mut r, limits, budget)?;
            let si = decode_search_index_section(&mut r, limits, budget)?;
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
        let index_buf = encode_index_section(
            &self.blocks,
            &block_entries,
            tables_codec_id,
            tables_off,
            tables_comp.len() as u64,
            tables_raw.len() as u64,
            &tables_sha,
        );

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

    /// Encode this pack as a flat file while verifying that `limits` can open the resulting wire
    /// sections and read every object, using the exact same open-time accounting as [`parse_flat_source`].
    pub(crate) fn to_flat_bytes_checked(
        &self,
        tables_codec_id: &str,
        codecs: &CodecRegistry,
        limits: &Limits,
    ) -> Result<Vec<u8>, PackError> {
        self.validate_per_object_limits(limits)?;

        let mut out =
            Vec::with_capacity(self.blocks.iter().map(|b| b.data.len()).sum::<usize>() + 4096);
        out.extend_from_slice(FLAT_HEADER_MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        let header_len = out.len() as u64;

        let mut block_entries: Vec<(u64, u64)> = Vec::with_capacity(self.blocks.len());
        for b in &self.blocks {
            let off = out.len() as u64;
            out.extend_from_slice(&b.data);
            block_entries.push((off, b.data.len() as u64));
        }

        let tables_raw = self.encode_tables_blob();
        if tables_raw.len() > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("tables len"));
        }
        let tables_sha = sha256_bytes(&tables_raw);
        let tcodec = codecs.get(tables_codec_id)?;
        let tables_comp = tcodec.compress(&tables_raw)?;
        if tables_comp.len() > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("tables len"));
        }
        let tables_off = out.len() as u64;
        out.extend_from_slice(&tables_comp);

        let index_off = out.len() as u64;
        let index_buf = encode_index_section(
            &self.blocks,
            &block_entries,
            tables_codec_id,
            tables_off,
            tables_comp.len() as u64,
            tables_raw.len() as u64,
            &tables_sha,
        );
        let _ =
            validate_flat_open_sections(&index_buf, header_len, index_off, &tables_raw, limits)?;

        let index_sha = sha256_bytes(&index_buf);
        let index_len = index_buf.len() as u64;
        out.extend_from_slice(&index_buf);

        out.extend_from_slice(&index_off.to_le_bytes());
        out.extend_from_slice(&index_len.to_le_bytes());
        out.extend_from_slice(&index_sha);
        out.extend_from_slice(FLAT_FOOTER_MAGIC);
        Ok(out)
    }

    /// Parse and verify an LTXP v2 flat-file byte buffer into materialized [`PackTables`].
    ///
    /// For streaming / bounded-RAM reads of arbitrarily large flat packs, prefer
    /// [`crate::pack::PackReader::from_flat_source`] or [`crate::pack::PackReader::from_flat_owned`].
    pub fn from_flat_bytes(
        bytes: &[u8],
        codecs: &CodecRegistry,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let header_len = (FLAT_HEADER_MAGIC.len() + 4) as u64;
        if (bytes.len() as u64) < header_len + FLAT_FOOTER_LEN as u64 {
            return Err(PackError::Truncated);
        }
        if &bytes[..8] != FLAT_HEADER_MAGIC {
            return Err(PackError::BadMagic);
        }
        let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if version != FORMAT_VERSION {
            return Err(PackError::UnsupportedVersion(version));
        }

        let fstart = bytes.len() - FLAT_FOOTER_LEN;
        let footer = &bytes[fstart..];
        if &footer[48..56] != FLAT_FOOTER_MAGIC {
            return Err(PackError::BadMagic);
        }
        let index_off = u64::from_le_bytes(footer[0..8].try_into().unwrap());
        let index_len_u64 = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        let index_len = usize::try_from(index_len_u64)
            .map_err(|_| PackError::AllocationLimitExceeded("index_len"))?;
        let mut expected_index_sha = [0u8; 32];
        expected_index_sha.copy_from_slice(&footer[16..48]);

        if index_len > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("index_len"));
        }
        let index_end = index_off
            .checked_add(index_len_u64)
            .ok_or(PackError::Truncated)?;
        if index_off < header_len || index_end != fstart as u64 {
            return Err(PackError::Truncated);
        }
        let index_slice = &bytes[index_off as usize..index_end as usize];
        if sha256_bytes(index_slice) != expected_index_sha {
            return Err(PackError::FooterDigestMismatch);
        }

        let mut budget = AllocBudget::new(limits.max_total_alloc);
        budget.charge(index_len, "total_alloc(index)")?;
        let (block_metas, tables_codec_id, tables_off, tables_comp_len, tables_raw_len, tables_sha) =
            parse_index_section(index_slice, header_len, index_off, limits, &mut budget)?;
        budget.release(index_len);

        // Block regions are strictly disjoint inside header_len..tables_off, so copying them
        // cannot amplify beyond the already-materialized `bytes` slice.
        let mut blocks = Vec::with_capacity(block_metas.len());
        for m in block_metas {
            let s = m.offset as usize;
            let e = (m.offset + m.comp_len) as usize;
            blocks.push(BlockRow {
                id: m.id,
                method: m.method,
                raw_len: m.raw_len,
                sha256: m.sha256,
                data: bytes[s..e].to_vec(),
            });
        }

        let tables_end = (tables_off as usize) + tables_comp_len;
        budget.charge(tables_raw_len, "total_alloc(tables_raw)")?;
        let tcodec = codecs.get(&tables_codec_id)?;
        let tables_raw = tcodec.decompress(
            &bytes[tables_off as usize..tables_end],
            tables_raw_len,
            limits,
        )?;
        if sha256_bytes(&tables_raw) != tables_sha {
            return Err(PackError::CorruptData("tables SHA-256 mismatch".into()));
        }
        Self::decode_tables_blob_with_budget(&tables_raw, blocks, limits, &mut budget)
    }
}
