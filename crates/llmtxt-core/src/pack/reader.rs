//! Safe, verified, streaming/paged LTXP v2 [`PackReader`].
//!
//! Opens from a flat-file byte slice, owned flat buffer, random-access [`PackByteSource`],
//! or SQL-backed [`PackTables`].
//! - Streams block payloads on demand for flat packs (never copies all blocks into RAM at open).
//! - Pages the object table and per-object slices on demand (never eagerly materializes all
//!   `ObjectRow`s / slice vectors at open).
//! - Validates every stage id and codec id against its registries (never guesses on unknown ids).
//! - Verifies block SHA-256 on every block decompression and object SHA-256 on EVERY restored object.
//! - Bounds working memory, decode caches (`max_cache_bytes`), and per-read block count (`max_blocks_per_read`).

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::{CODEC_ZSTD_1, CodecRegistry};
use crate::pack::error::{AllocBudget, Limits, PackError, sha256_bytes};
use crate::pack::ids::{IdentDict, IdentifierRow, unescape_high_bytes};
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::search::VocabFreeHybridIndex;
use crate::pack::stage::{STAGE_DERIVE_1, Source, StageRegistry};
use crate::pack::tables::{
    BlockMeta, BlockRow, ChunkLoc, FULL_ADDRESS_LEN, OBJECT_PAGE_SIZE, ObjectRow, PackByteSource,
    PackTables, PagedObjectTable, ReferenceRow, parse_flat_source, shorten,
};
use crate::pack::wrt::WrtDict;
use memchr::memmem::Finder;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// A SHA-256-verified `(digest, raw_bytes)` object entry returned by batch reads.
pub type VerifiedObject = ([u8; 32], Vec<u8>);

/// Most object rows, and most shared chunks, that a scan keeps at once.
const SCAN_ROWS: usize = 65_536;

pub(crate) enum BlockBackend {
    InMemory(Vec<BlockRow>),
    Flat {
        source: Arc<dyn PackByteSource>,
        metas: Vec<BlockMeta>,
    },
}

impl BlockBackend {
    pub fn len(&self) -> usize {
        match self {
            BlockBackend::InMemory(v) => v.len(),
            BlockBackend::Flat { metas, .. } => metas.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn raw_len(&self, block_id: u32) -> usize {
        let raw_len = match self {
            BlockBackend::InMemory(v) => v.get(block_id as usize).map(|b| b.raw_len),
            BlockBackend::Flat { metas, .. } => metas.get(block_id as usize).map(|b| b.raw_len),
        };
        raw_len.unwrap_or(0) as usize
    }

    pub fn decompress_block(
        &self,
        block_id: u32,
        codecs: &CodecRegistry,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Vec<u8>, PackError> {
        match self {
            BlockBackend::InMemory(v) => {
                let row = v
                    .get(block_id as usize)
                    .ok_or(PackError::OutOfRangeOrdinal("block_id"))?;
                budget.charge(row.raw_len as usize, "max_decode_bytes")?;
                let codec = codecs.get(&row.method)?;
                let dec = codec.decompress(&row.data, row.raw_len as usize, limits)?;
                if sha256_bytes(&dec) != row.sha256 {
                    return Err(PackError::BlockDigestMismatch { block_id });
                }
                Ok(dec)
            }
            BlockBackend::Flat { source, metas } => {
                let meta = metas
                    .get(block_id as usize)
                    .ok_or(PackError::OutOfRangeOrdinal("block_id"))?;
                let clen = usize::try_from(meta.comp_len)
                    .map_err(|_| PackError::AllocationLimitExceeded("block len"))?;
                if clen > limits.max_block_raw_len.saturating_add(1 << 20)
                    || (meta.raw_len as usize) > limits.max_block_raw_len
                {
                    return Err(PackError::AllocationLimitExceeded("block len"));
                }
                budget.charge(meta.raw_len as usize, "max_decode_bytes")?;
                let mut comp = vec![0u8; clen];
                source.read_exact_at(meta.offset, &mut comp)?;
                let codec = codecs.get(&meta.method)?;
                let dec = codec.decompress(&comp, meta.raw_len as usize, limits)?;
                if sha256_bytes(&dec) != meta.sha256 {
                    return Err(PackError::BlockDigestMismatch { block_id });
                }
                Ok(dec)
            }
        }
    }
}

pub(crate) enum ObjectTableBackend {
    InMemory(Vec<ObjectRow>),
    Paged(PagedObjectTable),
}

impl ObjectTableBackend {
    pub fn len(&self) -> usize {
        match self {
            ObjectTableBackend::InMemory(v) => v.len(),
            ObjectTableBackend::Paged(p) => p.len(),
        }
    }

    pub fn sha_at(&self, idx: usize) -> Option<[u8; 32]> {
        match self {
            ObjectTableBackend::InMemory(v) => v.get(idx).map(|o| o.sha256),
            ObjectTableBackend::Paged(p) => p.sha_at(idx),
        }
    }

    pub fn list_shas(&self) -> Vec<[u8; 32]> {
        match self {
            ObjectTableBackend::InMemory(v) => v.iter().map(|o| o.sha256).collect(),
            ObjectTableBackend::Paged(p) => (0..p.len()).filter_map(|i| p.sha_at(i)).collect(),
        }
    }
}

/// Verified streaming/paged reader for LTXP v2 packs (pure bytes-in, bytes-out; zero I/O).
pub struct PackReader {
    pub(crate) pack_digest: [u8; 32],
    pub(crate) blocks: BlockBackend,
    pub(crate) chunks: Vec<ChunkLoc>,
    pub(crate) objects: ObjectTableBackend,
    pub(crate) manifest: Vec<ManifestRow>,
    pub(crate) ref_graph: Vec<RefEdgeRow>,
    pub(crate) references: Vec<ReferenceRow>,
    pub(crate) meta: Vec<(String, Vec<u8>)>,
    pub(crate) codecs: CodecRegistry,
    pub(crate) stages: StageRegistry,
    pub(crate) limits: Limits,
    /// By the address as listed, see `listed`.
    pub(crate) sha_to_obj: HashMap<[u8; 32], usize>,
    /// Stored bytes of each address, 32 unless the pack has short ones.
    pub(crate) address_len: usize,
    pub(crate) obj_to_ref: HashMap<u32, usize>,
    pub(crate) ext_groups: Vec<Vec<usize>>,
    pub(crate) ident_dict: Option<IdentDict>,
    pub(crate) wrt_dict: Option<WrtDict>,
    pub(crate) has_ident_encoding: bool,
    pub(crate) has_wrt_encoding: bool,
    pub(crate) pack_search: Option<VocabFreeHybridIndex>,
    pub(crate) ext_search: Option<VocabFreeHybridIndex>,
    pub(crate) block_cache: HashMap<u32, Arc<[u8]>>,
    pub(crate) block_cache_order: VecDeque<u32>,
    pub(crate) block_cache_bytes: usize,
    pub(crate) chunk_cache: HashMap<u32, Arc<[u8]>>,
    pub(crate) chunk_cache_order: VecDeque<u32>,
    /// Chunks the running scan keeps, whatever the queue says.
    pinned_chunks: HashSet<u32>,
    pub(crate) chunk_cache_bytes: usize,
    pub(crate) object_page_cache: HashMap<usize, (Arc<[ObjectRow]>, usize)>,
    pub(crate) object_page_order: VecDeque<usize>,
    pub(crate) object_page_bytes: usize,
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
        let source: Arc<dyn PackByteSource> = Arc::new(Arc::<[u8]>::from(bytes));
        Self::from_flat_source_with(source, codecs, stages, limits)
    }

    /// Open and validate an owned flat-file `Vec<u8>` with zero extra copy of block payloads.
    pub fn from_flat_owned(bytes: Vec<u8>) -> Result<Self, PackError> {
        Self::from_flat_owned_with(
            bytes,
            CodecRegistry::default(),
            StageRegistry::default(),
            Limits::default(),
        )
    }

    /// Open and validate an owned flat-file `Vec<u8>` with custom registries and [`Limits`].
    pub fn from_flat_owned_with(
        bytes: Vec<u8>,
        codecs: CodecRegistry,
        stages: StageRegistry,
        limits: Limits,
    ) -> Result<Self, PackError> {
        let source: Arc<dyn PackByteSource> = Arc::new(bytes);
        Self::from_flat_source_with(source, codecs, stages, limits)
    }

    /// Open and validate a flat-file LTXP v2 [`PackByteSource`] with default registries and limits.
    pub fn from_flat_source(source: Arc<dyn PackByteSource>) -> Result<Self, PackError> {
        Self::from_flat_source_with(
            source,
            CodecRegistry::default(),
            StageRegistry::default(),
            Limits::default(),
        )
    }

    /// Open and validate a flat-file LTXP v2 [`PackByteSource`] with streaming block reads
    /// and on-demand paged object/slice decoding.
    pub fn from_flat_source_with(
        source: Arc<dyn PackByteSource>,
        codecs: CodecRegistry,
        stages: StageRegistry,
        limits: Limits,
    ) -> Result<Self, PackError> {
        let parsed = parse_flat_source(source.as_ref(), &codecs, &limits)?;
        let blocks = BlockBackend::Flat {
            source,
            metas: parsed.blocks,
        };
        let address_len = parsed.objects.address_len;
        let objects = ObjectTableBackend::Paged(parsed.objects);
        Self::assemble(
            address_len,
            parsed.pack_digest,
            blocks,
            parsed.chunks,
            objects,
            parsed.sha_to_obj,
            parsed.manifest,
            parsed.identifiers,
            parsed.ref_graph,
            parsed.search_index,
            parsed.references,
            parsed.meta,
            codecs,
            stages,
            limits,
        )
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

        let short = tables.short_len();
        let address_len = short.unwrap_or(FULL_ADDRESS_LEN);
        if short.is_some() && !tables.references.is_empty() {
            return Err(PackError::CorruptData(
                "external objects in a pack with short addresses".into(),
            ));
        }
        let num_blocks = tables.blocks.len().max(1);
        let mut sha_to_obj = HashMap::with_capacity(tables.objects.len());
        for (i, o) in tables.objects.iter().enumerate() {
            if o.slice_chunks.len() > limits.max_slices_per_object {
                return Err(PackError::AllocationLimitExceeded("slices per object"));
            }
            let double = sha_to_obj.insert(o.sha256, i).is_some();
            if short.is_some() && (double || shorten(&o.sha256, address_len) != o.sha256) {
                return Err(PackError::CorruptData(
                    "address is not short or not unique".into(),
                ));
            }
            if !o.stages.iter().any(|s| s == STAGE_DERIVE_1) && (o.block as usize) >= num_blocks {
                return Err(PackError::OutOfRangeOrdinal("object primary block"));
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

        if short.is_some() {
            tables.check_row_lengths()?;
        }
        let pack_digest = crate::pack::index_web::pack_digest(&tables);
        Self::assemble(
            address_len,
            pack_digest,
            BlockBackend::InMemory(tables.blocks),
            tables.chunks,
            ObjectTableBackend::InMemory(tables.objects),
            sha_to_obj,
            tables.manifest,
            tables.identifiers,
            tables.ref_graph,
            tables.search_index,
            tables.references,
            tables.meta,
            codecs,
            stages,
            limits,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        address_len: usize,
        pack_digest: [u8; 32],
        blocks: BlockBackend,
        chunks: Vec<ChunkLoc>,
        objects: ObjectTableBackend,
        sha_to_obj: HashMap<[u8; 32], usize>,
        manifest: Vec<ManifestRow>,
        identifiers: Vec<IdentifierRow>,
        ref_graph: Vec<RefEdgeRow>,
        search_index: Vec<SearchIndexRow>,
        references: Vec<ReferenceRow>,
        meta: Vec<(String, Vec<u8>)>,
        codecs: CodecRegistry,
        stages: StageRegistry,
        limits: Limits,
    ) -> Result<Self, PackError> {
        let n_objs = objects.len();
        let mut obj_to_ref = HashMap::with_capacity(references.len());
        let mut max_eg = 0usize;
        for (ri, rf) in references.iter().enumerate() {
            if (rf.obj_id as usize) >= n_objs {
                return Err(PackError::OutOfRangeOrdinal("reference obj_id"));
            }
            obj_to_ref.insert(rf.obj_id, ri);
            if rf.group_id as usize > max_eg {
                max_eg = rf.group_id as usize;
            }
        }
        let mut ext_groups: Vec<Vec<usize>> = if references.is_empty() {
            Vec::new()
        } else {
            vec![Vec::new(); max_eg + 1]
        };
        for (ri, rf) in references.iter().enumerate() {
            ext_groups[rf.group_id as usize].push(ri);
        }

        let meta_lookup = |key: &str| -> Option<&[u8]> {
            meta.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_slice())
        };

        let (has_ident_encoding, has_wrt_encoding) = match meta_lookup("chunk_encoding") {
            Some(b) if b.len() >= 2 => (b[0] != 0, b[1] != 0),
            _ => (!identifiers.is_empty(), meta_lookup("wrt_dict").is_some()),
        };

        let ident_dict = if has_ident_encoding || !identifiers.is_empty() {
            // A back-reference (`objref/1`) needs full addresses. Without them it is an error.
            let all_shas = if address_len < FULL_ADDRESS_LEN {
                Vec::new()
            } else {
                objects.list_shas()
            };
            Some(IdentDict::from_rows(&identifiers, &all_shas, &limits)?)
        } else {
            None
        };

        let wrt_dict = match meta_lookup("wrt_dict") {
            Some(raw) => Some(WrtDict::deserialize(raw, &limits)?),
            None => None,
        };

        let meta_codec_id = meta_lookup("meta_codec")
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or(CODEC_ZSTD_1);

        let pack_search = match VocabFreeHybridIndex::from_rows(&search_index, "pack", &limits)? {
            Some(idx) => Some(idx),
            None => match meta_lookup("pack_search_index") {
                Some(framed) => {
                    let mc = codecs.get(meta_codec_id)?;
                    let raw = decompress_framed_meta(mc, framed, &limits)?;
                    Some(VocabFreeHybridIndex::deserialize(&raw, &limits)?)
                }
                None => None,
            },
        };

        let ext_search = match VocabFreeHybridIndex::from_rows(&search_index, "external", &limits)?
        {
            Some(idx) => Some(idx),
            None => match meta_lookup("ext_search_index") {
                Some(framed) => {
                    let mc = codecs.get(meta_codec_id)?;
                    let raw = decompress_framed_meta(mc, framed, &limits)?;
                    Some(VocabFreeHybridIndex::deserialize(&raw, &limits)?)
                }
                None => None,
            },
        };

        Ok(Self {
            pack_digest,
            blocks,
            chunks,
            objects,
            manifest,
            ref_graph,
            references,
            meta,
            codecs,
            stages,
            limits,
            sha_to_obj,
            address_len,
            obj_to_ref,
            ext_groups,
            ident_dict,
            wrt_dict,
            has_ident_encoding,
            has_wrt_encoding,
            pack_search,
            ext_search,
            block_cache: HashMap::new(),
            block_cache_order: VecDeque::new(),
            block_cache_bytes: 0,
            chunk_cache: HashMap::new(),
            chunk_cache_order: VecDeque::new(),
            pinned_chunks: HashSet::new(),
            chunk_cache_bytes: 0,
            object_page_cache: HashMap::new(),
            object_page_order: VecDeque::new(),
            object_page_bytes: 0,
            ext_cache: HashMap::new(),
            blocks_decoded: 0,
        })
    }

    /// Number of objects in this pack.
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Number of solid blocks in this pack.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Whether this pack stores short addresses ([`crate::pack::PackOptions::short_addresses`]).
    ///
    /// Then [`Self::list_objects`], the manifest rows, [`Self::search`] and [`Self::object_row`]
    /// carry the *listed* address: the first bytes of the SHA-256, then zeros. It names an object
    /// of this pack only and is no SHA-256. [`Self::get_listed`] takes it and gives the full one.
    /// Everything else takes and gives full addresses, which `get`, `get_many`, `read` and
    /// `read_range` compare in full: a listed address is not found there.
    pub fn has_short_addresses(&self) -> bool {
        self.address_len < FULL_ADDRESS_LEN
    }

    /// The address of this SHA-256 as this pack lists it.
    pub(crate) fn listed(&self, sha256: &[u8; 32]) -> [u8; 32] {
        shorten(sha256, self.address_len)
    }

    /// The object whose stored address fits this SHA-256. With short addresses it can be
    /// another one, so the caller has to compare the restored object.
    pub(crate) fn find(&self, sha256: &[u8; 32]) -> Option<usize> {
        self.sha_to_obj.get(&self.listed(sha256)).copied()
    }

    /// Return the metadata/recipe [`ObjectRow`] for an address as this pack lists it (paged on
    /// demand for flat packs). In a pack with short addresses a full one is not found here,
    /// because only restoring the object could confirm it.
    pub fn object_row(&mut self, sha256: &[u8; 32]) -> Result<ObjectRow, PackError> {
        let idx = *self
            .sha_to_obj
            .get(sha256)
            .ok_or(PackError::ObjectNotFound(*sha256))?;
        let lim = self.limits;
        self.load_object_row(idx, &lim, &mut AllocBudget::new(lim.max_decode_bytes))
    }

    /// Return the addresses of all objects in deterministic ordinal order: their SHA-256, or
    /// short addresses if the pack [has them](Self::has_short_addresses).
    pub fn list_objects(&self) -> Vec<[u8; 32]> {
        self.objects.list_shas()
    }

    /// Total number of block decompressions performed by this reader (excluding cache hits).
    pub fn blocks_decoded(&self) -> usize {
        self.blocks_decoded
    }

    /// Total bytes currently held in the bounded block, chunk, and object-page caches.
    pub fn cache_bytes(&self) -> usize {
        self.block_cache_bytes + self.chunk_cache_bytes + self.object_page_bytes
    }

    /// Reset the block decompression counter and clear decode caches (for measuring cold reads).
    pub fn reset_decode_cache(&mut self) {
        self.block_cache.clear();
        self.block_cache_order.clear();
        self.block_cache_bytes = 0;
        self.chunk_cache.clear();
        self.chunk_cache_order.clear();
        self.chunk_cache_bytes = 0;
        self.object_page_cache.clear();
        self.object_page_order.clear();
        self.object_page_bytes = 0;
        self.blocks_decoded = 0;
    }

    /// Look up a metadata entry by key.
    pub fn meta_get(&self, key: &str) -> Option<&[u8]> {
        self.meta
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_slice())
    }

    /// Canonical 32-byte digest of this pack (over everything indexed by [`crate::pack::IndexWeb`],
    /// excluding any embedded `meta["index_web/1"]` entry).
    pub fn pack_digest(&self) -> [u8; 32] {
        self.pack_digest
    }

    /// Load and verify an embedded `meta["index_web/1"]` against this pack's canonical digest
    /// and object table using this reader's [`Limits`].
    ///
    /// Returns `Ok(None)` when no embedded index is present, and
    /// `Err(PackError::IndexDigestMismatch { .. })` when the embedded index does not match this pack.
    pub fn load_index_web(&self) -> Result<Option<crate::pack::index_web::IndexWeb>, PackError> {
        self.load_index_web_with_limits(&self.limits)
    }

    /// Load and verify an embedded `meta["index_web/1"]` against this pack's canonical digest
    /// and object table under explicit `limits`.
    pub fn load_index_web_with_limits(
        &self,
        limits: &Limits,
    ) -> Result<Option<crate::pack::index_web::IndexWeb>, PackError> {
        let Some(blob) = self.meta_get(crate::pack::index_web::INDEX_WEB_META_KEY) else {
            return Ok(None);
        };
        let pack_shas = self.list_objects();
        crate::pack::index_web::IndexWeb::decode_compact(
            blob,
            &self.pack_digest,
            Some(&pack_shas),
            limits,
        )
        .map(Some)
    }

    /// Load a single [`ObjectRow`] by ordinal, decoding its page on demand for flat packs.
    pub(crate) fn load_object_row(
        &mut self,
        idx: usize,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<ObjectRow, PackError> {
        match &self.objects {
            ObjectTableBackend::InMemory(objs) => objs
                .get(idx)
                .cloned()
                .ok_or(PackError::OutOfRangeOrdinal("object_id")),
            ObjectTableBackend::Paged(_) => {
                let page_id = idx / OBJECT_PAGE_SIZE;
                let local = idx % OBJECT_PAGE_SIZE;
                let page = self.get_object_page(page_id, limits, budget)?;
                page.get(local)
                    .cloned()
                    .ok_or(PackError::OutOfRangeOrdinal("object_id"))
            }
        }
    }

    fn get_object_page(
        &mut self,
        page_id: usize,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Arc<[ObjectRow]>, PackError> {
        if let Some((rows, _)) = self.object_page_cache.get(&page_id) {
            return Ok(Arc::clone(rows));
        }
        let (rows_vec, est_bytes) = match &self.objects {
            ObjectTableBackend::Paged(paged) => paged.decode_page(page_id, &self.chunks, limits)?,
            ObjectTableBackend::InMemory(_) => {
                return Err(PackError::OutOfRangeOrdinal("object page"));
            }
        };
        // A page too large to cache is decoded again for every object in it.
        budget.charge(est_bytes, "max_decode_bytes")?;
        let arc: Arc<[ObjectRow]> = Arc::from(rows_vec);
        if est_bytes <= limits.max_cache_bytes {
            self.evict_caches_for(est_bytes, limits.max_cache_bytes);
            self.object_page_bytes += est_bytes;
            self.object_page_order.push_back(page_id);
            self.object_page_cache
                .insert(page_id, (Arc::clone(&arc), est_bytes));
        }
        Ok(arc)
    }

    /// Retrieve and SHA-256-verify a single object by digest.
    pub fn get(
        &mut self,
        sha256: &[u8; 32],
        source: Option<&dyn Source>,
    ) -> Result<Vec<u8>, PackError> {
        let idx = self
            .find(sha256)
            .ok_or(PackError::ObjectNotFound(*sha256))?;
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);
        self.restore_asked(idx, sha256, source, &lim, &mut budget)
    }

    /// Restore an object by its address as this pack lists it ([`Self::list_objects`], manifest
    /// rows, search hits), and give its full SHA-256 with the bytes. In a pack with full
    /// addresses this is [`Self::get`].
    pub fn get_listed(
        &mut self,
        address: &[u8; 32],
        source: Option<&dyn Source>,
    ) -> Result<VerifiedObject, PackError> {
        let idx = *self
            .sha_to_obj
            .get(address)
            .ok_or(PackError::ObjectNotFound(*address))?;
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);
        let row = self.load_object_row(idx, &lim, &mut budget)?;
        self.restore_row(&row, source, &lim, &mut budget)
    }

    /// Retrieve and SHA-256-verify multiple objects, batching external source fetches.
    pub fn get_many(
        &mut self,
        shas: &[[u8; 32]],
        source: Option<&dyn Source>,
    ) -> Result<Vec<VerifiedObject>, PackError> {
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);
        let mut obj_idxs = Vec::with_capacity(shas.len());
        let mut needed_ext: Vec<usize> = Vec::new();
        for sha in shas {
            let idx = self.find(sha).ok_or(PackError::ObjectNotFound(*sha))?;
            obj_idxs.push(idx);
            self.collect_needed_externals(idx, &mut needed_ext)?;
        }
        if !needed_ext.is_empty() {
            self.prefetch_externals(&needed_ext, source)?;
        }
        let mut out = Vec::with_capacity(shas.len());
        for (sha, idx) in shas.iter().zip(obj_idxs) {
            let bytes = self.restore_asked(idx, sha, source, &lim, &mut budget)?;
            out.push((*sha, bytes));
        }
        Ok(out)
    }

    /// Visit the objects that pass `keep`, block by block. In ordinal order a pack whose
    /// content exceeds the cache would decode the same blocks again for almost every object.
    ///
    /// Rows are loaded in ordinal order for a few blocks at a time, so object pages are not
    /// decoded again for every object either.
    pub(crate) fn scan_objects<K, F>(
        &mut self,
        limits: &Limits,
        budget: &mut AllocBudget,
        keep: K,
        visit: F,
    ) -> Result<(), PackError>
    where
        K: Fn(&Self, &ObjectRow) -> bool,
        F: FnMut(&mut Self, usize, ObjectRow, &mut AllocBudget) -> Result<(), PackError>,
    {
        let mut order: Vec<(u32, usize)> = Vec::new();
        // Chunks that an object in another block uses too, often a few shared bytes.
        let mut shared: BTreeSet<(u32, u32)> = BTreeSet::new();
        for idx in 0..self.objects.len() {
            let row = self.load_object_row(idx, limits, budget)?;
            if !keep(self, &row) {
                continue;
            }
            order.push((row.block, idx));
            for chunk in row.slice_chunks.iter().flatten() {
                if let ChunkRef::Local(cid) = *chunk
                    && let Some(loc) = self.chunks.get(cid as usize)
                    && loc.block_id != row.block
                    && shared.len() < SCAN_ROWS
                {
                    shared.insert((loc.block_id, cid));
                }
            }
        }
        order.sort_unstable();

        let result = self.scan_batches(limits, budget, order, &shared, visit);
        let pinned = std::mem::take(&mut self.pinned_chunks);
        for cid in &pinned {
            if let Some(chunk) = self.chunk_cache.remove(cid) {
                self.chunk_cache_bytes = self.chunk_cache_bytes.saturating_sub(chunk.len());
            }
        }
        self.chunk_cache_order.retain(|cid| !pinned.contains(cid));
        result
    }

    pub(crate) fn scan_batches<F>(
        &mut self,
        limits: &Limits,
        budget: &mut AllocBudget,
        mut order: Vec<(u32, usize)>,
        shared: &BTreeSet<(u32, u32)>,
        mut visit: F,
    ) -> Result<(), PackError>
    where
        F: FnMut(&mut Self, usize, ObjectRow, &mut AllocBudget) -> Result<(), PackError>,
    {
        let mut pinned_bytes = 0;
        let mut pinned_to = 0;

        let mut rest = order.as_mut_slice();
        while !rest.is_empty() {
            // Half of the cache for blocks leaves room for their chunks. A block with very
            // many small objects is split, so that the rows stay small too.
            let (mut end, mut raw) = (0, 0usize);
            while end < rest.len() && end < SCAN_ROWS {
                let block = rest[end].0;
                raw = raw.saturating_add(self.blocks.raw_len(block));
                if end > 0 && raw > limits.max_cache_bytes / 2 {
                    break;
                }
                end += rest[end..].partition_point(|entry| entry.0 == block);
            }
            let (batch, tail) = rest.split_at_mut(end.min(SCAN_ROWS));
            rest = tail;

            // Later batches need these chunks again. Keep them, so that a few bytes do not
            // decode their whole block again.
            let (first, last) = (batch[0].0.max(pinned_to), batch[batch.len() - 1].0);
            for &(_, cid) in shared.range((first, 0)..(last.saturating_add(1), 0)) {
                let fits = |len: usize| pinned_bytes + len <= limits.max_cache_bytes / 4;
                if !fits(self.chunks[cid as usize].decoded_len as usize) {
                    continue;
                }
                // Whoever needs this chunk reports the error, if anyone does.
                let Ok(chunk) = self.get_decoded_chunk_bounded(cid, limits, budget) else {
                    break;
                };
                if fits(chunk.len()) {
                    pinned_bytes += chunk.len();
                    self.pinned_chunks.insert(cid);
                }
            }
            pinned_to = last.saturating_add(1);

            batch.sort_unstable_by_key(|entry| entry.1);
            let mut rows = Vec::with_capacity(batch.len());
            for &mut (_, idx) in batch {
                rows.push((idx, self.load_object_row(idx, limits, budget)?));
            }
            rows.sort_by_key(|(_, row)| row.block);
            for (idx, row) in rows {
                visit(self, idx, row, budget)?;
            }
        }
        Ok(())
    }

    /// Stream and SHA-256-verify every object in the pack one at a time in bounded memory,
    /// with its full SHA-256, also in a pack with short addresses.
    /// The order follows the blocks, not the object ordinals.
    pub fn for_each_object<F>(
        &mut self,
        source: Option<&dyn Source>,
        mut f: F,
    ) -> Result<(), PackError>
    where
        F: FnMut([u8; 32], Vec<u8>) -> Result<(), PackError>,
    {
        let lim = self.limits;
        let mut budget = AllocBudget::new(lim.max_decode_bytes);
        let n_refs = self.references.len();
        if n_refs > 0 {
            let all_ext: Vec<usize> = (0..n_refs).collect();
            self.prefetch_externals(&all_ext, source)?;
        }
        self.scan_objects(
            &lim,
            &mut budget,
            |_, _| true,
            |reader, _, row, budget| {
                let (sha, bytes) = reader.restore_row(&row, source, &lim, budget)?;
                f(sha, bytes)
            },
        )
    }

    /// Unpack and SHA-256-verify every object in the pack, in ordinal order, with full addresses.
    pub fn unpack_all(
        &mut self,
        source: Option<&dyn Source>,
    ) -> Result<Vec<VerifiedObject>, PackError> {
        let mut out = Vec::with_capacity(self.objects.len().min(65_536));
        self.for_each_object(source, |sha, bytes| {
            out.push((sha, bytes));
            Ok(())
        })?;
        out.sort_by_key(|(sha, _)| self.find(sha));
        Ok(out)
    }

    /// Exact literal substring search across ALL objects (both packed and external). Gives
    /// addresses as [`Self::list_objects`] does.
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
        let mut budget = AllocBudget::new(self.limits.max_decode_bytes);
        let finder = Finder::new(literal);
        let mut hits: Vec<[u8; 32]> = Vec::new();
        let lim = self.limits;

        // 1. Packed objects, skipping blocks by the search index. The identifier table cannot
        //    skip any: it does not know a value that is part of a longer one.
        if !self.blocks.is_empty() {
            let num_blocks = self.blocks.len();
            let cand_blocks: Vec<u32> = match self.pack_search {
                Some(ref sidx) => sidx.query_groups(literal),
                None => (0..num_blocks as u32).collect(),
            };

            let mut cand_block_mask = vec![false; num_blocks];
            for b in cand_blocks {
                if let Some(slot) = cand_block_mask.get_mut(b as usize) {
                    *slot = true;
                }
            }

            let mut chunk_hit_cache: HashMap<u32, bool> = HashMap::new();
            let qlen = literal.len();
            let edge_len = qlen.saturating_sub(1);
            let mut seam_buf = Vec::with_capacity(qlen * 2);
            let keep = |reader: &Self, obj: &ObjectRow| {
                !reader.obj_to_ref.contains_key(&obj.id)
                    && !obj.stages.iter().any(|s| s == STAGE_DERIVE_1)
                    && cand_block_mask.get(obj.block as usize) == Some(&true)
            };
            self.scan_objects(&lim, &mut budget, keep, |reader, _, obj, budget| {
                let has_unwrap = obj.unwrap_tree.is_some();
                let has_borrow = obj.slice_chunks.iter().any(|sl| {
                    sl.iter()
                        .any(|c| matches!(c, ChunkRef::BorrowedExternal { .. }))
                });
                if has_unwrap || has_borrow {
                    let full = reader.reconstruct_row_bounded(&obj, source, &lim, budget)?;
                    if finder.find(&full).is_some() {
                        hits.push(obj.sha256);
                    }
                    return Ok(());
                }

                let Some(sl) = obj.slice_chunks.first() else {
                    return Ok(());
                };
                reader.stages.validate(&obj.stages)?;

                let mut matched = false;
                for cr in sl {
                    if let ChunkRef::Local(cid) = *cr {
                        if let Some(&h) = chunk_hit_cache.get(&cid) {
                            if h {
                                matched = true;
                                break;
                            }
                        } else {
                            let decoded = reader.get_decoded_chunk_bounded(cid, &lim, budget)?;
                            let h = finder.find(&decoded).is_some();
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
                    for cr in sl {
                        if let ChunkRef::Local(cid) = *cr {
                            let slice = reader.get_decoded_chunk_bounded(cid, &lim, budget)?;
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
                                tail.extend_from_slice(&slice);
                                if tail.len() > edge_len {
                                    let drop_n = tail.len() - edge_len;
                                    tail.drain(0..drop_n);
                                }
                            }
                        }
                    }
                }
                if matched {
                    hits.push(obj.sha256);
                }
                Ok(())
            })?;
        }

        // 2. External objects via ext_search index (or full batched fetch if disabled)
        if !self.references.is_empty() {
            let cand_ext_groups: Vec<u32> = match self.ext_search {
                Some(ref esidx) => esidx.query_groups(literal),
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
                    let oid = self.references[ri].obj_id as usize;
                    let expected_sha = self
                        .objects
                        .sha_at(oid)
                        .ok_or(PackError::OutOfRangeOrdinal("reference obj_id"))?;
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

    fn collect_needed_externals(
        &mut self,
        obj_idx: usize,
        out: &mut Vec<usize>,
    ) -> Result<(), PackError> {
        if let Some(&ri) = self.obj_to_ref.get(&(obj_idx as u32)) {
            out.push(ri);
        }
        let lim = self.limits;
        let obj =
            self.load_object_row(obj_idx, &lim, &mut AllocBudget::new(lim.max_decode_bytes))?;
        for sl in &obj.slice_chunks {
            for cr in sl {
                if let ChunkRef::BorrowedExternal { ext_obj_idx, .. } = *cr {
                    out.push(ext_obj_idx as usize);
                }
            }
        }
        Ok(())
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
                .references
                .get(missing[0])
                .map(|r| r.kind.as_str().to_string())
                .unwrap_or_else(|| "external".to_string());
            PackError::ExternalSourceMissing { kind }
        })?;

        let mut reqs: Vec<(&str, &[u8])> = Vec::with_capacity(missing.len());
        for &ri in &missing {
            let rf: &ReferenceRow = self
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
            let oid = self.references[ri].obj_id as usize;
            let expected = self
                .objects
                .sha_at(oid)
                .ok_or(PackError::OutOfRangeOrdinal("reference obj_id"))?;
            let actual = sha256_bytes(&blob);
            if actual != expected {
                return Err(PackError::ExternalDigestMismatch { expected, actual });
            }
            self.ext_cache.insert(ri, blob);
        }
        Ok(())
    }

    // Scans walk object pages in order, so older pages go first. The latest page
    // goes last: every following object in the scan still needs it.
    fn evict_caches_for(&mut self, incoming: usize, max_bytes: usize) {
        while self.cache_bytes() + incoming > max_bytes {
            if self.object_page_order.len() > 1 {
                self.evict_object_page();
            } else if let Some(old_cid) = self.chunk_cache_order.pop_front() {
                // A chunk that a scan keeps only leaves the queue.
                if !self.pinned_chunks.contains(&old_cid)
                    && let Some(v) = self.chunk_cache.remove(&old_cid)
                {
                    self.chunk_cache_bytes = self.chunk_cache_bytes.saturating_sub(v.len());
                }
            } else if let Some(old_bid) = self.block_cache_order.pop_front() {
                if let Some(v) = self.block_cache.remove(&old_bid) {
                    self.block_cache_bytes = self.block_cache_bytes.saturating_sub(v.len());
                }
            } else if !self.chunk_cache.is_empty() {
                // Only chunks that a scan keeps are left. The limit comes first.
                self.chunk_cache.clear();
                self.chunk_cache_bytes = 0;
                self.pinned_chunks.clear();
            } else if !self.evict_object_page() {
                break;
            }
        }
    }

    fn evict_object_page(&mut self) -> bool {
        let Some(page_id) = self.object_page_order.pop_front() else {
            return false;
        };
        if let Some((_, size)) = self.object_page_cache.remove(&page_id) {
            self.object_page_bytes = self.object_page_bytes.saturating_sub(size);
        }
        true
    }

    pub(crate) fn get_block_bounded(
        &mut self,
        block_id: u32,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Arc<[u8]>, PackError> {
        if let Some(cached) = self.block_cache.get(&block_id) {
            return Ok(Arc::clone(cached));
        }
        let dec = self
            .blocks
            .decompress_block(block_id, &self.codecs, limits, budget)?;
        self.blocks_decoded += 1;
        let len = dec.len();
        let arc: Arc<[u8]> = Arc::from(dec);
        if len <= limits.max_cache_bytes {
            self.evict_caches_for(len, limits.max_cache_bytes);
            self.block_cache_bytes += len;
            self.block_cache_order.push_back(block_id);
            self.block_cache.insert(block_id, Arc::clone(&arc));
        }
        Ok(arc)
    }

    pub(crate) fn get_decoded_chunk_bounded(
        &mut self,
        cid: u32,
        limits: &Limits,
        budget: &mut AllocBudget,
    ) -> Result<Arc<[u8]>, PackError> {
        if let Some(cached) = self.chunk_cache.get(&cid) {
            budget.charge(cached.len(), "max_decode_bytes")?;
            return Ok(Arc::clone(cached));
        }
        let loc = *self
            .chunks
            .get(cid as usize)
            .ok_or(PackError::OutOfRangeOrdinal("chunk_id"))?;
        let blk = self.get_block_bounded(loc.block_id, limits, budget)?;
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

        let len = decoded.len();
        budget.charge(len, "max_decode_bytes")?;
        let arc: Arc<[u8]> = Arc::from(decoded);
        if len <= limits.max_cache_bytes {
            self.evict_caches_for(len, limits.max_cache_bytes);
            self.chunk_cache_bytes += len;
            self.chunk_cache_order.push_back(cid);
            self.chunk_cache.insert(cid, Arc::clone(&arc));
        }
        Ok(arc)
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
