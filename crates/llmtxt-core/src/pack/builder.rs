//! Deterministic LTXP v2 [`PackBuilder`].
//!
//! Runs pluggable stages in spec order (`b64/1` + `zip/1` + `deflate/1` -> `chunk/1` with
//! optional external borrowing -> `objref/1` -> `ids/1` -> `wrt/1`), packs blocks via
//! [`CodecRegistry`], verifies every stage inverse at pack time, deduplicates duplicate
//! objects automatically, and produces either [`PackTables`] (SQL rows) or a flat file.

use crate::pack::chunk::{
    ChunkDedup, ChunkRef, DocKind, ExternalBorrowIndex, order_by_similarity, simhash64,
    split_structural,
};
use crate::pack::codec::{BlockCodec, CODEC_ZSTD_1, CodecRegistry};
use crate::pack::error::{Limits, PackError, SharedStr, sha256_bytes};
use crate::pack::history::plan_history_layout;
use crate::pack::ids::{IdentDict, escape_high_bytes, unescape_high_bytes};
use crate::pack::index_web::{INDEX_WEB_META_KEY, IndexBuildOptions, IndexProfile, IndexWeb};
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::search::{SearchIndexConfig, VocabFreeHybridIndex};
use crate::pack::stage::{
    STAGE_B64_1, STAGE_CHUNK_1, STAGE_DEFLATE_1, STAGE_DERIVE_1, STAGE_IDS_1, STAGE_OBJREF_1,
    STAGE_WRT_1, STAGE_ZIP_1,
};
use crate::pack::tables::{BlockRow, ChunkLoc, ObjectRow, PackTables, ReferenceRow};
use crate::pack::unwrap::{flatten_unwrap_layer, unwrap_recursive};
use crate::pack::wrt::WrtDict;
use std::collections::BTreeMap;

/// A pack whose objects are smaller than this in all carries no literal-search index. Below
/// this much different text it carries a word dictionary only if that saves more than it takes.
/// On real text the dictionary paid from 5 MB, not at 0.9 MB.
const SMALL_PACK_BYTES: usize = 1 << 20;

/// Target pack profile matching LTXP v2 spec §3.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackProfile {
    /// Small solid blocks (~4 MiB) for fast random reads.
    Live,
    /// Large solid blocks (~16–64 MiB) for maximum compression ratio.
    Archive,
}

/// Where the newest version of each document lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackLayout {
    /// The newest versions of all documents come first, in blocks of their own. Reading one
    /// takes as few blocks as the document is long, whatever its history.
    HeadsFirst,
    /// All versions of a document lie together. In public histories of files with many versions the
    /// archive was 10 to 18 percent smaller. The newest version may share its block with old ones, so the
    /// first read of it can take longer.
    Families,
    /// The versions lie in the order in which their manifest rows were added, whatever their
    /// document, after the objects without a row. For many short records that follow each
    /// other, such as mail or logs. Unlike the other two it depends on the order of the input.
    Sequence,
}

/// Configuration options for [`PackBuilder`].
#[derive(Debug, Clone)]
pub struct PackOptions {
    /// Profile hint (Live vs Archive).
    pub profile: PackProfile,
    /// Order of the versions (default heads first for Live, families for Archive).
    pub layout: PackLayout,
    /// Versioned block codec id (default `"zstd/1"`; `"xz/1"` when `pack-xz` feature is enabled).
    pub block_codec: String,
    /// Versioned codec id for metadata/tables blobs (defaults to `block_codec`).
    pub meta_codec: String,
    /// Target encoded bytes per solid block (default 4 MiB for Live, 16 MiB for Archive).
    pub block_target_bytes: usize,
    /// Enable `b64/1` + `zip/1` + `deflate/1` recursive unwrap stage.
    pub enable_unwrap: bool,
    /// Enable `chunk/1` structural chunking, deduplication, and external borrowing.
    pub enable_chunk: bool,
    /// Enable `objref/1` object-table SHA-256 back-references.
    pub enable_objref: bool,
    /// Enable `ids/1` binary identifier dictionary (SHA-256 / SHA-1 / UUID).
    pub enable_ids: bool,
    /// Enable `wrt/1` High-Bit Word-Replacement Transform stage.
    pub enable_wrt: bool,
    /// Search index configuration for packed solid blocks. A pack whose objects are
    /// smaller than 1 MiB in all gets no index, unless they borrow from an external source. `rebuild_search_index` still makes one.
    pub pack_search: SearchIndexConfig,
    /// Number of similarity-clustered search groups for external objects.
    pub external_groups: usize,
    /// Search index configuration covering external `Source` objects.
    pub external_search: SearchIndexConfig,
    /// Optionally build and embed a pack-digest-bound compact [`IndexWeb`] under
    /// `meta["index_web/1"]` at build time (default: `None`).
    pub embed_index_web: Option<IndexProfile>,
    /// Store only as many bytes of each address (SHA-256) as tell the objects of this pack
    /// apart, 4 at least, and no place or length that follows from another table (default: `false`).
    /// For many short records, where the addresses take a large part of the pack.
    ///
    /// Every read still compares the full SHA-256 that the caller asks for. Lists, manifest
    /// rows and search hits then carry short addresses, see
    /// [`crate::pack::PackReader::get_listed`]. Earlier readers refuse such a pack with
    /// [`PackError::UnsupportedVersion`]. `enable_objref` has no effect with it, and external
    /// objects and `embed_index_web` give [`PackError::Unsupported`].
    pub short_addresses: bool,
    /// Safety limits enforced during pack-time verification.
    pub limits: Limits,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self::live()
    }
}

impl PackOptions {
    /// Standard Live profile (`zstd/1`, 4 MiB blocks, all stages enabled).
    pub fn live() -> Self {
        Self {
            profile: PackProfile::Live,
            layout: PackLayout::HeadsFirst,
            block_codec: CODEC_ZSTD_1.to_string(),
            meta_codec: CODEC_ZSTD_1.to_string(),
            block_target_bytes: 4 * 1024 * 1024,
            enable_unwrap: true,
            enable_chunk: true,
            enable_objref: true,
            enable_ids: true,
            enable_wrt: true,
            pack_search: SearchIndexConfig::default(),
            external_groups: 32,
            external_search: SearchIndexConfig::compact(),
            embed_index_web: None,
            short_addresses: false,
            limits: Limits::default(),
        }
    }

    /// Archive profile (16 MiB blocks; uses `xz/1` when `pack-xz` is enabled, else `zstd/1`).
    pub fn archive() -> Self {
        #[cfg(feature = "pack-xz")]
        let codec = crate::pack::codec::CODEC_XZ_1.to_string();
        #[cfg(not(feature = "pack-xz"))]
        let codec = CODEC_ZSTD_1.to_string();
        Self {
            profile: PackProfile::Archive,
            layout: PackLayout::Families,
            block_codec: codec.clone(),
            meta_codec: codec,
            block_target_bytes: 16 * 1024 * 1024,
            enable_unwrap: true,
            enable_chunk: true,
            enable_objref: true,
            enable_ids: true,
            enable_wrt: true,
            pack_search: SearchIndexConfig::default(),
            external_groups: 32,
            external_search: SearchIndexConfig::compact(),
            embed_index_web: None,
            short_addresses: false,
            limits: Limits::default(),
        }
    }
}

/// Summary statistics returned alongside a built pack.
#[derive(Debug, Clone, Default)]
pub struct PackStats {
    pub raw_bytes: usize,
    pub total_objects: usize,
    pub packed_objects: usize,
    pub external_objects: usize,
    pub local_unique_chunks: usize,
    pub borrowed_external_chunks: usize,
    pub borrowed_external_bytes: usize,
    pub num_blocks: usize,
    pub text_blocks_bytes: usize,
}

struct PendingObject {
    sha256: [u8; 32],
    bytes: Vec<u8>,
    external: Option<(String, Vec<u8>)>, // (kind, locator)
}

/// Each thread needs its own compressor state, tens of megabytes at zstd level 19.
#[cfg(not(target_arch = "wasm32"))]
const MAX_COMPRESS_THREADS: usize = 8;

/// SHA-256 of the raw bytes, and the compressed bytes.
type CompressedBlock = ([u8; 32], Vec<u8>);

/// Compresses every block, in order. Blocks do not depend on each
/// other, so the result is the same for any number of threads.
fn compress_blocks(
    codec: &dyn BlockCodec,
    blocks: &[Vec<u8>],
) -> Result<Vec<CompressedBlock>, PackError> {
    let compress = |raw: &Vec<u8>| Ok((sha256_bytes(raw), codec.compress(raw)?));

    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(MAX_COMPRESS_THREADS))
            .min(blocks.len());
        if threads > 1 {
            let next = AtomicUsize::new(0);
            let work = || {
                let mut done = Vec::new();
                while let Some((i, raw)) = {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    blocks.get(i).map(|raw| (i, raw))
                } {
                    done.push((i, compress(raw)));
                }
                done
            };
            let mut done: Vec<_> = std::thread::scope(|scope| {
                // This thread works too, so a system that refuses more threads is only slower.
                let handles: Vec<_> = (1..threads)
                    .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
                    .collect();
                let mut done = work();
                for handle in handles {
                    match handle.join() {
                        Ok(part) => done.extend(part),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
                done
            });
            done.sort_unstable_by_key(|(i, _)| *i);
            return done.into_iter().map(|(_, result)| result).collect();
        }
    }
    blocks.iter().map(compress).collect()
}

/// Pure in-memory LTXP v2 pack builder (bytes in, bytes/tables out; zero I/O).
pub struct PackBuilder {
    options: PackOptions,
    codecs: CodecRegistry,
    /// Deduplicated by SHA-256 (duplicates stored once; deterministic BTreeMap order).
    objects: BTreeMap<[u8; 32], PendingObject>,
    manifest: Vec<ManifestRow>,
    ref_graph: Vec<RefEdgeRow>,
    extra_meta: BTreeMap<String, Vec<u8>>,
}

impl PackBuilder {
    /// Create a builder with `options` and default [`CodecRegistry`].
    pub fn new(options: PackOptions) -> Self {
        Self::with_codecs(options, CodecRegistry::default())
    }

    /// Create a builder with custom [`CodecRegistry`] (e.g. tuned zstd/xz levels or custom codecs).
    pub fn with_codecs(options: PackOptions, codecs: CodecRegistry) -> Self {
        Self {
            options,
            codecs,
            objects: BTreeMap::new(),
            manifest: Vec::new(),
            ref_graph: Vec::new(),
            extra_meta: BTreeMap::new(),
        }
    }

    /// Add an object whose bytes will be stored in the pack. Duplicate bytes are stored once.
    pub fn add_object(&mut self, bytes: Vec<u8>) -> [u8; 32] {
        let sha = sha256_bytes(&bytes);
        self.objects.entry(sha).or_insert_with(|| PendingObject {
            sha256: sha,
            bytes,
            external: None,
        });
        sha
    }

    /// Add a versioned document body together with its logical manifest row.
    ///
    /// Multiple `(task, slug, version_uid)` aliases may name the same body bytes;
    /// the body is deduplicated and stored once while every manifest alias is preserved.
    pub fn add_version(
        &mut self,
        task: impl Into<String>,
        slug: impl Into<String>,
        version_uid: impl Into<String>,
        parent_version_uid: Option<String>,
        mime: impl Into<String>,
        bytes: Vec<u8>,
    ) -> [u8; 32] {
        let byte_size = bytes.len() as u64;
        let sha256 = self.add_object(bytes);
        self.manifest.push(ManifestRow {
            task: task.into().into(),
            slug: slug.into().into(),
            version_uid: version_uid.into(),
            parent_version_uid,
            mime: mime.into().into(),
            sha256,
            byte_size,
            cold: false,
        });
        sha256
    }

    /// Add a logical [`ManifestRow`] alias referencing an existing or newly added object.
    pub fn add_manifest_row(&mut self, row: ManifestRow) {
        self.manifest.push(row);
    }

    /// Add a host-supplied directed edge to the optional `ref_graph` index table.
    pub fn add_ref_edge(
        &mut self,
        from_id: impl Into<String>,
        to_id: impl Into<String>,
        kind: impl Into<String>,
    ) {
        self.ref_graph.push(RefEdgeRow {
            from_id: from_id.into(),
            to_id: to_id.into(),
            kind: kind.into().into(),
        });
    }

    /// Add an external object backed by a host [`crate::pack::Source`].
    ///
    /// Its bytes are inspected at pack time for SHA-256 verification, free `chunk/1`
    /// borrowing by packed objects, and external search indexing, but are NOT stored
    /// in the pack blocks.
    pub fn add_external_object(
        &mut self,
        kind: impl Into<String>,
        locator: Vec<u8>,
        bytes: Vec<u8>,
    ) -> [u8; 32] {
        let sha = sha256_bytes(&bytes);
        let kind_s = kind.into();
        // If added earlier as packed, upgrade to external reference (keeps single copy).
        self.objects.insert(
            sha,
            PendingObject {
                sha256: sha,
                bytes,
                external: Some((kind_s, locator)),
            },
        );
        sha
    }

    /// Attach a host-defined metadata key/value pair (e.g. `"git_base_commit"`).
    pub fn add_meta(&mut self, key: impl Into<String>, value: Vec<u8>) {
        self.extra_meta.insert(key.into(), value);
    }

    #[cfg(test)]
    pub(crate) fn remove_meta(&mut self, key: &str) {
        self.extra_meta.remove(key);
    }

    /// Whether a word dictionary saves more than it takes. Also true when the codecs cannot
    /// tell, because one may refuse all the text in one piece.
    fn pays_off(&self, dictionary: &WrtDict, plain: &[Vec<u8>], encoded: &[Vec<u8>]) -> bool {
        let size = |codec: &str, raw: &[u8]| -> Option<usize> {
            let packed = self.codecs.get(codec).ok()?.compress(raw).ok()?;
            Some(packed.len())
        };
        let sizes = || {
            let with = size(&self.options.block_codec, &encoded.concat())?
                + size(&self.options.meta_codec, &dictionary.serialize())?;
            Some((with, size(&self.options.block_codec, &plain.concat())?))
        };
        sizes().is_none_or(|(with, without)| with < without)
    }

    /// Build the SQL-portable [`PackTables`] representation and [`PackStats`].
    ///
    /// Enforces both `self.options.limits` and [`Limits::default()`] at write time so the
    /// builder never emits a pack that a default reader could not open and read completely.
    pub fn build_tables(&self) -> Result<(PackTables, PackStats), PackError> {
        let effective_limits = self.options.limits.min_with(&Limits::default());
        let (tables, stats) = self.build_tables_unchecked(&effective_limits)?;
        tables.validate_readable_under(&effective_limits)?;
        Ok((tables, stats))
    }

    pub(crate) fn build_tables_unchecked(
        &self,
        effective_limits: &Limits,
    ) -> Result<(PackTables, PackStats), PackError> {
        if self.objects.len() > effective_limits.max_objects {
            return Err(PackError::AllocationLimitExceeded("objects"));
        }
        let mut ext_objs: Vec<&PendingObject> = Vec::new();
        let mut raw_pack_objs: Vec<&PendingObject> = Vec::new();
        let mut raw_bytes = 0usize;

        for obj in self.objects.values() {
            if obj.bytes.len() > effective_limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("object raw_len"));
            }
            raw_bytes += obj.bytes.len();
            if obj.external.is_some() {
                ext_objs.push(obj);
            } else {
                raw_pack_objs.push(obj);
            }
        }

        let short = self.options.short_addresses;
        if short && (!ext_objs.is_empty() || self.options.embed_index_web.is_some()) {
            return Err(PackError::Unsupported(
                "short addresses with external objects or an index web",
            ));
        }
        // Decoding a back-reference needs the full address of the other object.
        let enable_objref = self.options.enable_objref && !short;

        // Canonicalize manifest & ref_graph deterministically
        let mut manifest = self.manifest.clone();
        manifest.sort();
        manifest.dedup();
        let mut ref_graph = self.ref_graph.clone();
        ref_graph.sort();
        ref_graph.dedup();

        // Order of the objects, see `PackLayout`:
        // - heads first: newest versions and standalone objects, then the older versions of
        //   each document, newest to oldest
        // - families: standalone objects, then all versions of each document
        // - sequence: standalone objects, then the versions as their rows were added
        // - Table order: families contiguous newest-to-oldest for compact slice_chunks encoding
        let raw_pack_shas: Vec<[u8; 32]> = raw_pack_objs.iter().map(|o| o.sha256).collect();
        let raw_pack_bodies: Vec<&[u8]> =
            raw_pack_objs.iter().map(|o| o.bytes.as_slice()).collect();
        let history_plan = plan_history_layout(
            &raw_pack_shas,
            &raw_pack_bodies,
            match self.options.layout {
                PackLayout::Sequence => &self.manifest,
                PackLayout::HeadsFirst | PackLayout::Families => &manifest,
            },
            self.options.layout,
        );

        let pack_objs: Vec<&PendingObject> = history_plan
            .table_order
            .iter()
            .map(|&old_i| raw_pack_objs[old_i])
            .collect();
        let mut old_to_new = vec![0usize; pack_objs.len()];
        for (new_i, &old_i) in history_plan.table_order.iter().enumerate() {
            old_to_new[old_i] = new_i;
        }
        let pack_order: Vec<usize> = history_plan
            .chunk_order
            .iter()
            .map(|&old_i| old_to_new[old_i])
            .collect();
        let head_tier_obj_count = history_plan.head_count;

        let total_objects = pack_objs.len() + ext_objs.len();
        let mut all_shas: Vec<[u8; 32]> = Vec::with_capacity(total_objects);
        for o in &pack_objs {
            all_shas.push(o.sha256);
        }
        for o in &ext_objs {
            all_shas.push(o.sha256);
        }

        // 1. Order external objects by SimHash-TSP for high-locality search groups + build borrow index!
        let ext_kinds: Vec<DocKind> = ext_objs
            .iter()
            .map(|o| DocKind::classify(&o.bytes))
            .collect();
        let ext_sizes: Vec<usize> = ext_objs.iter().map(|o| o.bytes.len()).collect();
        let ext_shs: Vec<u64> = ext_objs.iter().map(|o| simhash64(&o.bytes)).collect();
        let ext_shas: Vec<[u8; 32]> = ext_objs.iter().map(|o| o.sha256).collect();
        let ext_order = order_by_similarity(&ext_kinds, &ext_sizes, &ext_shs, &ext_shas);

        let n_ext = ext_objs.len();
        let n_ext_groups = if n_ext == 0 {
            0
        } else {
            self.options.external_groups.max(1).min(n_ext)
        };
        let mut ext_group_of = vec![0u16; n_ext];
        for (ord_pos, &ext_i) in ext_order.iter().enumerate() {
            ext_group_of[ext_i] = ((ord_pos * n_ext_groups) / n_ext.max(1)) as u16;
        }

        let borrow_index = if self.options.enable_chunk && !ext_objs.is_empty() {
            let ext_slices: Vec<&[u8]> = ext_objs.iter().map(|o| o.bytes.as_slice()).collect();
            Some(ExternalBorrowIndex::build(ext_slices, &ext_kinds))
        } else {
            None
        };

        // 2. Classify packed objects (order already computed by two-tier head-first planner!)
        let pack_kinds: Vec<DocKind> = pack_objs
            .iter()
            .map(|o| DocKind::classify(&o.bytes))
            .collect();

        // 3. Stage 1 (Unwrap) + Stage 2 (Chunk + External Borrowing) in head-first order!
        let mut dedup = ChunkDedup::new();
        let mut head_chunk_boundary = 0usize;
        let mut per_pack_slices: Vec<Vec<Vec<ChunkRef>>> = vec![Vec::new(); pack_objs.len()];
        let mut per_pack_unwrap: Vec<Option<crate::pack::unwrap::StoredUnwrapTree>> =
            vec![None; pack_objs.len()];
        let mut per_pack_unwrap_flags: Vec<(bool, bool, bool)> =
            vec![(false, false, false); pack_objs.len()];
        let mut borrowed_chunks = 0usize;
        let mut borrowed_bytes = 0usize;

        for (step_idx, &pi) in pack_order.iter().enumerate() {
            if step_idx == head_tier_obj_count {
                head_chunk_boundary = dedup.chunks.len();
            }
            let obj = pack_objs[pi];
            let kind = pack_kinds[pi];

            let (raw_slices, tree_opt, unwrap_flags) = if self.options.enable_unwrap {
                let layer = unwrap_recursive(&obj.bytes, &self.options.limits);
                if layer.has_unwraps() {
                    let mut flags = (false, false, false);
                    layer.used_stages(&mut flags.0, &mut flags.1, &mut flags.2);
                    let mut flat_slices = Vec::new();
                    let tree = flatten_unwrap_layer(&layer, &mut flat_slices);
                    (flat_slices, Some(tree), flags)
                } else {
                    (vec![obj.bytes.clone()], None, (false, false, false))
                }
            } else {
                (vec![obj.bytes.clone()], None, (false, false, false))
            };

            per_pack_unwrap[pi] = tree_opt;
            per_pack_unwrap_flags[pi] = unwrap_flags;

            let mut slice_chunk_lists = Vec::with_capacity(raw_slices.len());
            for (s_idx, slice_bytes) in raw_slices.iter().enumerate() {
                let skind = if s_idx == 0 {
                    kind
                } else {
                    DocKind::classify(slice_bytes)
                };
                let sub_slices: Vec<&[u8]> = if self.options.enable_chunk {
                    split_structural(slice_bytes, skind)
                } else if slice_bytes.is_empty() {
                    Vec::new()
                } else {
                    vec![slice_bytes.as_slice()]
                };

                let mut refs = Vec::with_capacity(sub_slices.len());
                for sub in sub_slices {
                    if let Some(ref bidx) = borrow_index {
                        if let Some((ei, off, len)) = bidx.find(sub) {
                            refs.push(ChunkRef::BorrowedExternal {
                                ext_obj_idx: ei,
                                offset: off,
                                len,
                            });
                            borrowed_chunks += 1;
                            borrowed_bytes += sub.len();
                            continue;
                        }
                        // Line-level external borrowing for non-JSON Markdown sections
                        if skind != DocKind::Json && sub.len() >= 128 {
                            let mut lit_start = 0usize;
                            let mut pos = 0usize;
                            let mut any_hit = false;
                            let mut line_refs = Vec::new();
                            while pos < sub.len() {
                                let nl = memchr::memchr(b'\n', &sub[pos..])
                                    .map(|r| pos + r + 1)
                                    .unwrap_or(sub.len());
                                let line = &sub[pos..nl];
                                if line.len() >= 64
                                    && let Some((ei, off, len)) = bidx.find(line)
                                {
                                    any_hit = true;
                                    if pos > lit_start {
                                        line_refs.push(ChunkRef::Local(
                                            dedup.intern(&sub[lit_start..pos]),
                                        ));
                                    }
                                    line_refs.push(ChunkRef::BorrowedExternal {
                                        ext_obj_idx: ei,
                                        offset: off,
                                        len,
                                    });
                                    borrowed_chunks += 1;
                                    borrowed_bytes += line.len();
                                    lit_start = nl;
                                }
                                pos = nl;
                            }
                            if any_hit {
                                if lit_start < sub.len() {
                                    line_refs
                                        .push(ChunkRef::Local(dedup.intern(&sub[lit_start..])));
                                }
                                refs.extend(line_refs);
                                continue;
                            }
                        }
                    }
                    refs.push(ChunkRef::Local(dedup.intern(sub)));
                }
                slice_chunk_lists.push(refs);
            }
            per_pack_slices[pi] = slice_chunk_lists;
        }

        if head_tier_obj_count >= pack_order.len() {
            head_chunk_boundary = dedup.chunks.len();
        }
        let raw_chunk_lens: Vec<u32> = dedup.chunks.iter().map(|c| c.len() as u32).collect();

        // 4. Stage 3 & 4 (`objref/1` + `ids/1`) + Stage 5 (`wrt/1`) with pack-time inverse verification!
        let use_ident_layer = self.options.enable_ids || enable_objref;
        let mut ident_dict = if use_ident_layer {
            Some(IdentDict::build(
                &all_shas,
                &dedup.chunks,
                enable_objref,
                self.options.enable_ids,
            ))
        } else {
            None
        };

        let mut chunk_used_objref = vec![false; dedup.chunks.len()];
        let mut chunk_used_ids = vec![false; dedup.chunks.len()];
        let mut pre_wrt_chunks: Vec<Vec<u8>> = Vec::with_capacity(dedup.chunks.len());

        if let Some(ref idict) = ident_dict {
            for (cid, raw_c) in dedup.chunks.iter().enumerate() {
                let (enc, uo, ui) =
                    idict.encode_chunk(raw_c, enable_objref, self.options.enable_ids);
                // Pack-time self-verification invariant!
                match idict.decode_chunk(&enc, &self.options.limits) {
                    Ok(dec) if dec == *raw_c => {
                        chunk_used_objref[cid] = uo;
                        chunk_used_ids[cid] = ui;
                        pre_wrt_chunks.push(enc);
                    }
                    _ => {
                        pre_wrt_chunks.push(escape_high_bytes(raw_c));
                    }
                }
            }
        } else if self.options.enable_wrt {
            for raw_c in &dedup.chunks {
                pre_wrt_chunks.push(escape_high_bytes(raw_c));
            }
        } else {
            pre_wrt_chunks = std::mem::take(&mut dedup.chunks);
        }
        drop(dedup);

        let (wrt_dict_opt, encoded_chunks): (Option<WrtDict>, Vec<Vec<u8>>) =
            if self.options.enable_wrt && !pre_wrt_chunks.is_empty() {
                let wrt = WrtDict::train(&pre_wrt_chunks);
                if wrt.words1.is_empty() && wrt.words2.is_empty() {
                    (None, pre_wrt_chunks)
                } else {
                    let mut out_c = Vec::with_capacity(pre_wrt_chunks.len());
                    for raw_e in &pre_wrt_chunks {
                        let enc = wrt.encode(raw_e);
                        // Pack-time self-verification invariant!
                        match wrt.decode(&enc, &self.options.limits) {
                            Ok(dec) if dec == *raw_e => out_c.push(enc),
                            _ => out_c.push(raw_e.clone()),
                        }
                    }
                    let text: usize = raw_chunk_lens.iter().map(|&len| len as usize).sum();
                    // The trial joins all text, so it tells nothing about a pack of several blocks.
                    let one_block = text < SMALL_PACK_BYTES.min(self.options.block_target_bytes);
                    if !one_block || self.pays_off(&wrt, &pre_wrt_chunks, &out_c) {
                        (Some(wrt), out_c)
                    } else {
                        (None, pre_wrt_chunks)
                    }
                }
            } else {
                (None, pre_wrt_chunks)
            };
        // Readers undo the escape only for a pack with identifiers or a word dictionary.
        let encoded_chunks =
            if self.options.enable_wrt && !use_ident_layer && wrt_dict_opt.is_none() {
                encoded_chunks
                    .iter()
                    .map(|chunk| unescape_high_bytes(chunk, &self.options.limits))
                    .collect::<Result<_, _>>()?
            } else {
                encoded_chunks
            };

        let local_unique_chunks = encoded_chunks.len();

        // 5. Pack encoded chunks into solid blocks (flushing a clean tier boundary between
        //    Tier 0 Head chunks and Tier 1 Family-History chunks so HEAD reads stay O(1) blocks!).
        let mut blocks_raw: Vec<Vec<u8>> = Vec::new();
        let mut chunk_locs: Vec<ChunkLoc> = Vec::with_capacity(local_unique_chunks);
        let target = self.options.block_target_bytes.max(4096);
        let mut cur_buf: Vec<u8> = Vec::with_capacity(target.min(16 * 1024 * 1024));

        for (cid, chunk) in encoded_chunks.iter().enumerate() {
            let crossing_history_tier = cid == head_chunk_boundary && head_chunk_boundary > 0;
            if !cur_buf.is_empty()
                && (crossing_history_tier || cur_buf.len() + chunk.len() > target)
            {
                blocks_raw.push(std::mem::take(&mut cur_buf));
                cur_buf = Vec::with_capacity(target.min(16 * 1024 * 1024));
            }
            let bid = blocks_raw.len() as u32;
            let off = cur_buf.len() as u32;
            cur_buf.extend_from_slice(chunk);
            chunk_locs.push(ChunkLoc {
                block_id: bid,
                offset: off,
                len: chunk.len() as u32,
                decoded_len: raw_chunk_lens[cid],
            });
        }
        if !cur_buf.is_empty() {
            blocks_raw.push(cur_buf);
        }

        // Compress blocks via CodecRegistry
        let bcodec = self.codecs.get(&self.options.block_codec)?;
        let block_method = SharedStr::from(self.options.block_codec.as_str());
        let mut blocks: Vec<BlockRow> = Vec::with_capacity(blocks_raw.len());
        let mut text_blocks_bytes = 0usize;
        if blocks_raw
            .iter()
            .any(|raw| raw.len() > effective_limits.max_block_raw_len)
        {
            return Err(PackError::AllocationLimitExceeded("block len"));
        }
        let compressed = compress_blocks(bcodec, &blocks_raw)?;
        for (bid, (raw_blk, (bsha, comp))) in blocks_raw.iter().zip(compressed).enumerate() {
            text_blocks_bytes += comp.len();
            blocks.push(BlockRow {
                id: bid as u32,
                method: block_method.clone(),
                raw_len: raw_blk.len() as u32,
                sha256: bsha,
                data: comp,
            });
        }

        // 6. Build ObjectRows + ReferenceRows + Search Indexes + Ident block masks!
        let num_blocks = blocks.len();
        let mut objects_rows: Vec<ObjectRow> = Vec::with_capacity(total_objects);
        let mut chunk_group_masks = vec![0u64; local_unique_chunks];

        // The index tells which blocks to skip. Without it a scan visits every object, so all
        // versions count here, not only their different parts. Objects that borrow from an
        // external source keep it, because only the index can skip them without the source. So do
        // archives, which a scan would have to unpack.
        let scanned: usize = pack_objs.iter().map(|object| object.bytes.len()).sum();
        let unpacks = per_pack_unwrap.iter().any(Option::is_some);
        let small = scanned < SMALL_PACK_BYTES && borrowed_chunks == 0 && !unpacks;
        let mut pack_sidx = if num_blocks > 0 && !small && !self.options.pack_search.is_empty() {
            Some(VocabFreeHybridIndex::new(
                num_blocks as u32,
                self.options.pack_search,
            ))
        } else {
            None
        };
        let mut q_scratch = Vec::new();

        let st_b64 = SharedStr::from(STAGE_B64_1);
        let st_zip = SharedStr::from(STAGE_ZIP_1);
        let st_def = SharedStr::from(STAGE_DEFLATE_1);
        let st_chunk = SharedStr::from(STAGE_CHUNK_1);
        let st_objref = SharedStr::from(STAGE_OBJREF_1);
        let st_ids = SharedStr::from(STAGE_IDS_1);
        let st_wrt = SharedStr::from(STAGE_WRT_1);
        let st_derive = SharedStr::from(STAGE_DERIVE_1);

        for (pi, obj) in pack_objs.iter().enumerate() {
            let slices = std::mem::take(&mut per_pack_slices[pi]);
            let unwrap_tree = per_pack_unwrap[pi].take();
            let (u_b64, u_zip, u_def) = per_pack_unwrap_flags[pi];

            let mut primary_block = 0u32;
            let mut found_primary = false;
            let mut any_objref = false;
            let mut any_ids = false;
            let mut any_local = false;

            for sl in &slices {
                for cr in sl {
                    if let ChunkRef::Local(cid) = *cr {
                        any_local = true;
                        let bid = chunk_locs[cid as usize].block_id;
                        if !found_primary {
                            primary_block = bid;
                            found_primary = true;
                        }
                        if chunk_used_objref[cid as usize] {
                            any_objref = true;
                        }
                        if chunk_used_ids[cid as usize] {
                            any_ids = true;
                        }
                    }
                }
            }

            if primary_block < 64 && found_primary {
                let gbit = 1u64 << primary_block;
                for sl in &slices {
                    for cr in sl {
                        if let ChunkRef::Local(cid) = *cr {
                            chunk_group_masks[cid as usize] |= gbit;
                        }
                    }
                }
            }

            if let Some(ref mut sidx) = pack_sidx {
                sidx.add_doc(primary_block as usize, &obj.bytes, &mut q_scratch);
            }

            let mut stages = Vec::new();
            if u_b64 {
                stages.push(st_b64.clone());
            }
            if u_zip {
                stages.push(st_zip.clone());
            }
            if u_def {
                stages.push(st_def.clone());
            }
            if self.options.enable_chunk {
                stages.push(st_chunk.clone());
            }
            if any_objref {
                stages.push(st_objref.clone());
            }
            if any_ids {
                stages.push(st_ids.clone());
            }
            if wrt_dict_opt.is_some() && any_local {
                stages.push(st_wrt.clone());
            }

            // Record contiguous (block, start, len) when object is a single local chunk with no unwrap!
            let (start, len) = if unwrap_tree.is_none() && slices.len() == 1 && slices[0].len() == 1
            {
                if let ChunkRef::Local(cid) = slices[0][0] {
                    let loc = chunk_locs[cid as usize];
                    (loc.offset, loc.len)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };

            objects_rows.push(ObjectRow {
                id: pi as u32,
                sha256: obj.sha256,
                raw_len: obj.bytes.len() as u32,
                block: primary_block,
                start,
                len,
                stages,
                slice_chunks: slices,
                unwrap_tree,
            });
        }

        // External objects + external search index
        let mut ext_sidx = if n_ext_groups > 0 && !self.options.external_search.is_empty() {
            Some(VocabFreeHybridIndex::new(
                n_ext_groups as u32,
                self.options.external_search,
            ))
        } else {
            None
        };
        let mut references: Vec<ReferenceRow> = Vec::with_capacity(ext_objs.len());
        for (ei, obj) in ext_objs.iter().enumerate() {
            let oid = (pack_objs.len() + ei) as u32;
            let (kind, locator) = obj.external.as_ref().unwrap();
            let grp = ext_group_of[ei];
            if let Some(ref mut esidx) = ext_sidx {
                esidx.add_doc(grp as usize, &obj.bytes, &mut q_scratch);
            }
            objects_rows.push(ObjectRow {
                id: oid,
                sha256: obj.sha256,
                raw_len: obj.bytes.len() as u32,
                block: 0,
                start: 0,
                len: 0,
                stages: vec![st_derive.clone()],
                slice_chunks: Vec::new(),
                unwrap_tree: None,
            });
            references.push(ReferenceRow {
                obj_id: oid,
                kind: SharedStr::from(kind.as_str()),
                locator: locator.clone(),
                group_id: grp,
            });
        }

        // Finalize identifiers rows with block bitmasks
        let identifiers = if let Some(ref mut idict) = ident_dict {
            idict.record_block_masks(&encoded_chunks, &chunk_group_masks);
            idict.to_rows(num_blocks)
        } else {
            Vec::new()
        };

        // Assemble optional, rebuildable search_index rows (SQL table)
        let mut search_index: Vec<SearchIndexRow> = Vec::new();
        if let Some(ref sidx) = pack_sidx {
            search_index.extend(sidx.to_rows("pack"));
        }
        if let Some(ref esidx) = ext_sidx {
            search_index.extend(esidx.to_rows("external"));
        }

        // Assemble meta key-value pairs
        let mut meta: Vec<(String, Vec<u8>)> = Vec::new();
        let format = if short { b"ltxp/3" } else { b"ltxp/2" };
        meta.push(("format".to_string(), format.to_vec()));
        meta.push((
            "meta_codec".to_string(),
            self.options.meta_codec.as_bytes().to_vec(),
        ));
        meta.push((
            "chunk_encoding".to_string(),
            vec![u8::from(use_ident_layer), u8::from(wrt_dict_opt.is_some())],
        ));
        if let Some(ref wrt) = wrt_dict_opt {
            meta.push(("wrt_dict".to_string(), wrt.serialize()));
        }
        for (k, v) in &self.extra_meta {
            if k.as_str() != INDEX_WEB_META_KEY {
                meta.push((k.clone(), v.clone()));
            }
        }

        let stats = PackStats {
            raw_bytes,
            total_objects,
            packed_objects: pack_objs.len(),
            external_objects: ext_objs.len(),
            local_unique_chunks,
            borrowed_external_chunks: borrowed_chunks,
            borrowed_external_bytes: borrowed_bytes,
            num_blocks,
            text_blocks_bytes,
        };

        let mut tables = PackTables {
            blocks,
            chunks: chunk_locs,
            objects: objects_rows,
            manifest,
            identifiers,
            ref_graph,
            search_index,
            references,
            meta,
            address_len: 32,
        };
        if short {
            tables.shorten_addresses();
            tables.check_row_lengths()?;
        }
        if let Some(profile) = self.options.embed_index_web {
            let web = IndexWeb::rebuild_with_options(
                &tables,
                &[],
                None,
                effective_limits,
                IndexBuildOptions {
                    profile,
                    strict: false,
                },
            )?;
            tables.attach_index_web(&web)?;
        }
        Ok((tables, stats))
    }

    /// Build a self-verifying flat-file LTXP v2 pack byte vector.
    ///
    /// Refuses at write time if the output could not be opened and read under default reader limits.
    pub fn build_flat(&self) -> Result<(Vec<u8>, PackStats), PackError> {
        let effective_limits = self.options.limits.min_with(&Limits::default());
        let (tables, stats) = self.build_tables_unchecked(&effective_limits)?;
        let flat = tables.to_flat_bytes_checked(
            &self.options.meta_codec,
            &self.codecs,
            &effective_limits,
        )?;
        Ok((flat, stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails on blocks that start with 0xFF, naming their second byte.
    struct Picky;

    impl BlockCodec for Picky {
        fn id(&self) -> &str {
            "picky/1"
        }
        fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError> {
            if raw[0] == 0xFF {
                return Err(PackError::CorruptData(format!("block {}", raw[1])));
            }
            Ok(raw.iter().rev().copied().collect())
        }
        fn decompress(&self, _: &[u8], _: usize, _: &Limits) -> Result<Vec<u8>, PackError> {
            unreachable!()
        }
    }

    #[test]
    fn blocks_keep_their_order_and_the_first_error_wins() {
        let mut blocks: Vec<Vec<u8>> = (0..100u8).map(|i| vec![i; 1 + i as usize * 50]).collect();
        let done = compress_blocks(&Picky, &blocks).unwrap();
        assert_eq!(done.len(), blocks.len());
        for (raw, (digest, data)) in blocks.iter().zip(&done) {
            assert_eq!(*digest, sha256_bytes(raw));
            assert_eq!(*data, Picky.compress(raw).unwrap());
        }
        for bad in [90, 40, 41] {
            blocks[bad] = vec![0xFF, bad as u8];
        }
        for _ in 0..20 {
            let error = compress_blocks(&Picky, &blocks).unwrap_err().to_string();
            assert!(error.contains("block 40"), "{error}");
        }
        assert!(compress_blocks(&Picky, &[]).unwrap().is_empty());
    }
}
