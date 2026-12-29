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
use crate::pack::codec::{CODEC_ZSTD_1, CodecRegistry};
use crate::pack::error::{Limits, PackError, sha256_bytes};
use crate::pack::ids::{IdentDict, escape_high_bytes};
use crate::pack::search::{SearchIndexConfig, VocabFreeHybridIndex};
use crate::pack::stage::{
    STAGE_B64_1, STAGE_CHUNK_1, STAGE_DEFLATE_1, STAGE_DERIVE_1, STAGE_IDS_1, STAGE_OBJREF_1,
    STAGE_WRT_1, STAGE_ZIP_1,
};
use crate::pack::tables::{BlockRow, ChunkLoc, ObjectRow, PackTables, ReferenceRow};
use crate::pack::unwrap::{flatten_unwrap_layer, unwrap_recursive};
use crate::pack::wrt::WrtDict;
use std::collections::BTreeMap;

/// Target pack profile matching LTXP v2 spec §3.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackProfile {
    /// Small solid blocks (~4 MiB) for fast random reads.
    Live,
    /// Large solid blocks (~16–64 MiB) for maximum compression ratio.
    Archive,
}

/// Configuration options for [`PackBuilder`].
#[derive(Debug, Clone)]
pub struct PackOptions {
    /// Profile hint (Live vs Archive).
    pub profile: PackProfile,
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
    /// Search index configuration for packed solid blocks.
    pub pack_search: SearchIndexConfig,
    /// Number of similarity-clustered search groups for external objects.
    pub external_groups: usize,
    /// Search index configuration covering external `Source` objects.
    pub external_search: SearchIndexConfig,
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

/// Pure in-memory LTXP v2 pack builder (bytes in, bytes/tables out; zero I/O).
pub struct PackBuilder {
    options: PackOptions,
    codecs: CodecRegistry,
    /// Deduplicated by SHA-256 (duplicates stored once; deterministic BTreeMap order).
    objects: BTreeMap<[u8; 32], PendingObject>,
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

    /// Build the SQL-portable [`PackTables`] representation and [`PackStats`].
    pub fn build_tables(&self) -> Result<(PackTables, PackStats), PackError> {
        let mut ext_objs: Vec<&PendingObject> = Vec::new();
        let mut pack_objs: Vec<&PendingObject> = Vec::new();
        let mut raw_bytes = 0usize;

        for obj in self.objects.values() {
            raw_bytes += obj.bytes.len();
            if obj.external.is_some() {
                ext_objs.push(obj);
            } else {
                pack_objs.push(obj);
            }
        }

        // Canonical object table ordering: all packed objects (by SHA-256), then all external objects (by SHA-256).
        // `self.objects` is a BTreeMap<[u8; 32], _>, so both vecs are ALREADY deterministically sorted by SHA-256!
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

        // 2. Order packed objects by SimHash-TSP so relatives share solid blocks!
        let pack_kinds: Vec<DocKind> = pack_objs
            .iter()
            .map(|o| DocKind::classify(&o.bytes))
            .collect();
        let pack_sizes: Vec<usize> = pack_objs.iter().map(|o| o.bytes.len()).collect();
        let pack_shs: Vec<u64> = pack_objs.iter().map(|o| simhash64(&o.bytes)).collect();
        let pack_shas: Vec<[u8; 32]> = pack_objs.iter().map(|o| o.sha256).collect();
        let pack_order = order_by_similarity(&pack_kinds, &pack_sizes, &pack_shs, &pack_shas);

        // 3. Stage 1 (Unwrap) + Stage 2 (Chunk + External Borrowing) in similarity order!
        let mut dedup = ChunkDedup::new();
        let mut per_pack_slices: Vec<Vec<Vec<ChunkRef>>> = vec![Vec::new(); pack_objs.len()];
        let mut per_pack_unwrap: Vec<Option<crate::pack::unwrap::StoredUnwrapTree>> =
            vec![None; pack_objs.len()];
        let mut per_pack_unwrap_flags: Vec<(bool, bool, bool)> =
            vec![(false, false, false); pack_objs.len()];
        let mut borrowed_chunks = 0usize;
        let mut borrowed_bytes = 0usize;

        for &pi in &pack_order {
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
                                if line.len() >= 64 {
                                    if let Some((ei, off, len)) = bidx.find(line) {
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

        // 4. Stage 3 & 4 (`objref/1` + `ids/1`) + Stage 5 (`wrt/1`) with pack-time inverse verification!
        let use_ident_layer = self.options.enable_ids || self.options.enable_objref;
        let mut ident_dict = if use_ident_layer {
            Some(IdentDict::build(
                &all_shas,
                &dedup.chunks,
                self.options.enable_objref,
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
                    idict.encode_chunk(raw_c, self.options.enable_objref, self.options.enable_ids);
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
            pre_wrt_chunks = dedup.chunks.clone();
        }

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
                    (Some(wrt), out_c)
                }
            } else {
                (None, pre_wrt_chunks)
            };

        let local_unique_chunks = encoded_chunks.len();

        // 5. Pack encoded chunks into solid blocks!
        let mut blocks_raw: Vec<Vec<u8>> = Vec::new();
        let mut chunk_locs: Vec<ChunkLoc> = Vec::with_capacity(local_unique_chunks);
        let target = self.options.block_target_bytes.max(4096);
        let mut cur_buf: Vec<u8> = Vec::with_capacity(target.min(16 * 1024 * 1024));

        for chunk in &encoded_chunks {
            if !cur_buf.is_empty() && cur_buf.len() + chunk.len() > target {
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
            });
        }
        if !cur_buf.is_empty() {
            blocks_raw.push(cur_buf);
        }

        // Compress blocks via CodecRegistry
        let bcodec = self.codecs.get(&self.options.block_codec)?;
        let mut blocks: Vec<BlockRow> = Vec::with_capacity(blocks_raw.len());
        let mut text_blocks_bytes = 0usize;
        for (bid, raw_blk) in blocks_raw.iter().enumerate() {
            let bsha = sha256_bytes(raw_blk);
            let comp = bcodec.compress(raw_blk)?;
            text_blocks_bytes += comp.len();
            blocks.push(BlockRow {
                id: bid as u32,
                method: self.options.block_codec.clone(),
                raw_len: raw_blk.len() as u32,
                sha256: bsha,
                data: comp,
            });
        }

        // 6. Build ObjectRows + ReferenceRows + Search Indexes + Ident block masks!
        let num_blocks = blocks.len();
        let mut objects_rows: Vec<ObjectRow> = Vec::with_capacity(total_objects);
        let mut chunk_group_masks = vec![0u64; local_unique_chunks];

        let mut pack_sidx = if num_blocks > 0 && !self.options.pack_search.is_empty() {
            Some(VocabFreeHybridIndex::new(
                num_blocks as u32,
                self.options.pack_search,
            ))
        } else {
            None
        };
        let mut q_scratch = Vec::new();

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
                stages.push(STAGE_B64_1.to_string());
            }
            if u_zip {
                stages.push(STAGE_ZIP_1.to_string());
            }
            if u_def {
                stages.push(STAGE_DEFLATE_1.to_string());
            }
            if self.options.enable_chunk {
                stages.push(STAGE_CHUNK_1.to_string());
            }
            if any_objref {
                stages.push(STAGE_OBJREF_1.to_string());
            }
            if any_ids {
                stages.push(STAGE_IDS_1.to_string());
            }
            if wrt_dict_opt.is_some() && any_local {
                stages.push(STAGE_WRT_1.to_string());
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
                stages: vec![STAGE_DERIVE_1.to_string()],
                slice_chunks: Vec::new(),
                unwrap_tree: None,
            });
            references.push(ReferenceRow {
                obj_id: oid,
                kind: kind.clone(),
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

        // Assemble meta key-value pairs
        let mcodec = self.codecs.get(&self.options.meta_codec)?;
        let mut meta: Vec<(String, Vec<u8>)> = Vec::new();
        meta.push(("format".to_string(), b"ltxp/2".to_vec()));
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
        if let Some(ref sidx) = pack_sidx {
            let raw = sidx.serialize();
            let mut framed = Vec::with_capacity(4 + raw.len());
            framed.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            framed.extend_from_slice(&mcodec.compress(&raw)?);
            meta.push(("pack_search_index".to_string(), framed));
        }
        if let Some(ref esidx) = ext_sidx {
            let raw = esidx.serialize();
            let mut framed = Vec::with_capacity(4 + raw.len());
            framed.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            framed.extend_from_slice(&mcodec.compress(&raw)?);
            meta.push(("ext_search_index".to_string(), framed));
        }
        for (k, v) in &self.extra_meta {
            meta.push((k.clone(), v.clone()));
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

        let tables = PackTables {
            blocks,
            chunks: chunk_locs,
            objects: objects_rows,
            identifiers,
            references,
            meta,
        };
        Ok((tables, stats))
    }

    /// Build a self-verifying flat-file LTXP v2 pack byte vector.
    pub fn build_flat(&self) -> Result<(Vec<u8>, PackStats), PackError> {
        let (tables, stats) = self.build_tables()?;
        let flat = tables.to_flat_bytes(&self.options.meta_codec, &self.codecs)?;
        Ok((flat, stats))
    }
}
