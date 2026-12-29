//! Single-file SQLite store (`SQLite format 3`) for:
//! - Deduplicated chunk graph + SimHash-TSP ordering
//! - Base64-ZIP DEFLATE Peel-Back (Precomp)
//! - Typed Identifier Dictionary (SHA-256 / SHA-1 / UUID binary dedup + zero-vocab search)
//! - High-Bit Corpus-Adapted Word-Replacement Transform (WRT)
//! - Compact Deduplicated Corpus Map (1 line/doc + 1 line/section, no text expansion)
//! - Vocab-Free Hybrid Bit-Plane Search Index (interior tokens + bigrams + winnowed q-grams)

use crate::bwt_rindex::{compress_xz, compress_xz_extreme, decode_varint, decompress_xz, encode_varint};
use crate::chunk::{
    ChunkDedup, DocKind, classify_bytes, order_documents_by_similarity, simhash64, split_structural,
};
use crate::corpus_map::{
    build_corpus_map_entries_streaming, deserialize_compact_corpus_map, render_corpus_map_tsv,
    serialize_compact_corpus_map,
};
use crate::ident_dict::{IdentDict, TAG_RAW_ESC, TAG_SHA1, TAG_SHA256, TAG_UUID};
use crate::peel::{B64ZipPeel, ZipEntryRecipe, peel_object, unpeel_object};
use crate::search_idx::VocabFreeHybridIndex;
use crate::wrt::WrtDict;
use anyhow::{Context, Result, bail};
use memchr::memmem::Finder;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockCoder {
    Zstd19 = 1,
    Xz6 = 2,
    Xz9 = 3,
    Xz9e = 4,
}

impl BlockCoder {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => BlockCoder::Zstd19,
            2 => BlockCoder::Xz6,
            3 => BlockCoder::Xz9,
            _ => BlockCoder::Xz9e,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackConfig {
    pub coder: BlockCoder,
    /// Target encoded bytes per solid block (note: with WRT, 2 MiB encoded ≈ 3.8 MiB raw text!).
    pub block_target_bytes: usize,
    pub enable_peel: bool,
    pub enable_similarity_order: bool,
    pub enable_structural_chunking: bool,
    pub enable_ident_dict: bool,
    pub enable_wrt: bool,
    pub store_corpus_map: bool,
    /// VocabFreeHybridIndex parameters
    pub idx_tok_buckets: u32,
    pub idx_bg_buckets: u32,
    pub idx_q_buckets: u32,
    pub idx_q: u8,
    pub idx_win: u8,
    pub threads: usize,
}

impl Default for PackConfig {
    fn default() -> Self {
        Self {
            coder: BlockCoder::Xz9e,
            block_target_bytes: 16 * 1024 * 1024, // 2 blocks on corpus-v1 -> ~1.3 ms warm read, >19.2x ratio!
            enable_peel: true,
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_ident_dict: true,
            enable_wrt: true,
            store_corpus_map: true,
            idx_tok_buckets: 32768,
            idx_bg_buckets: 32768,
            idx_q_buckets: 32768,
            idx_q: 6,
            idx_win: 8,
            threads: 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChunkLoc {
    pub block_id: u32,
    pub offset: u32,
    pub len: u32,
}

#[derive(Debug, Clone)]
pub struct StoredPeelRef {
    pub outer_offset: u32,
    pub zip_skeleton_chunk: u32,
    pub entries: Vec<(u32, u32, u8, Vec<u32>)>,
}

#[derive(Debug, Clone)]
pub struct ObjectRecipe {
    pub sha256: [u8; 32],
    pub raw_len: u32,
    pub kind: DocKind,
    pub primary_block: u32,
    pub chunk_ids: Vec<u32>,
    pub peels: Vec<StoredPeelRef>,
}

#[derive(Debug, Clone)]
pub struct StoreBreakdown {
    pub raw_bytes: usize,
    pub num_objects: usize,
    pub num_chunks: usize,
    pub unique_chunk_bytes: usize,
    pub encoded_chunk_bytes: usize,
    pub num_blocks: usize,
    pub text_blocks_bytes: usize,
    pub catalog_bytes: usize,
    pub ident_dict_bytes: usize,
    pub wrt_dict_bytes: usize,
    pub search_index_bytes: usize,
    pub corpus_map_raw_tsv_bytes: usize,
    pub corpus_map_flat_comp_bytes: usize,
    pub corpus_map_compact_comp_bytes: usize,
    pub sqlite_file_bytes: usize,
    pub peeled_b64_bytes: usize,
    pub peeled_deflate_bytes: usize,
    pub peeled_entries: usize,
    pub ident_sha256_extra: usize,
    pub ident_sha1: usize,
    pub ident_uuids: usize,
    pub search_fills: (f64, f64, f64),
}

pub struct Catalog {
    pub coder: BlockCoder,
    pub has_ident_dict: bool,
    pub has_wrt: bool,
    pub chunks: Vec<ChunkLoc>,
    pub objects: Vec<ObjectRecipe>,
    pub sha_to_obj: HashMap<[u8; 32], usize>,
    pub group_to_objs: Vec<Vec<usize>>,
}

fn escape_non_ascii(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    for &b in data {
        if b >= 0x80 {
            out.push(TAG_RAW_ESC);
        }
        out.push(b);
    }
    out
}

fn unescape_non_ascii(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0usize;
    while i < data.len() {
        if data[i] == TAG_RAW_ESC {
            if i + 1 >= data.len() {
                bail!("truncated TAG_RAW_ESC");
            }
            out.push(data[i + 1]);
            i += 2;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Record which groups reference each identifier by scanning already-encoded chunks.
fn populate_ident_group_masks(
    ident: &mut IdentDict,
    encoded_chunks: &[Vec<u8>],
    chunk_group_masks: &[u64],
) {
    for (cid, data) in encoded_chunks.iter().enumerate() {
        let gmask = chunk_group_masks[cid];
        if gmask == 0 {
            continue;
        }
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            if b == TAG_RAW_ESC {
                i += 2;
            } else if b == TAG_SHA256 {
                i += 1;
                let id = decode_varint(data, &mut i) as usize;
                if id < ident.sha256_blocks.len() {
                    ident.sha256_blocks[id] |= gmask;
                }
            } else if b == TAG_SHA1 {
                i += 1;
                let id = decode_varint(data, &mut i) as usize;
                if id < ident.sha1_blocks.len() {
                    ident.sha1_blocks[id] |= gmask;
                }
            } else if b == TAG_UUID {
                i += 1;
                let id = decode_varint(data, &mut i) as usize;
                if id < ident.uuid_blocks.len() {
                    ident.uuid_blocks[id] |= gmask;
                }
            } else if b >= 0xD0 && b <= 0xFA {
                // 2-byte WRT code
                i += 2;
            } else {
                i += 1;
            }
        }
    }
}

/// Pack a corpus directory into a single SQLite store file (streaming: never holds
/// all raw documents in RAM at once, keeping peak RAM well under 1 GB even on 766 MB+ corpora).
pub fn pack_corpus(corpus_dir: &Path, store_path: &Path, cfg: &PackConfig) -> Result<StoreBreakdown> {
    let mut entries: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir)? {
        let e = e?;
        if e.file_type()?.is_file() {
            entries.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    entries.sort();

    // Pass 1 (streaming): read each file once for kind, size, and SimHash64; drop immediately.
    let mut sha_bytes: Vec<[u8; 32]> = Vec::with_capacity(entries.len());
    let mut kinds: Vec<DocKind> = Vec::with_capacity(entries.len());
    let mut sizes: Vec<usize> = Vec::with_capacity(entries.len());
    let mut simhashes: Vec<u64> = Vec::with_capacity(entries.len());
    let mut raw_bytes = 0usize;

    for name in &entries {
        let data = fs::read(corpus_dir.join(name))?;
        raw_bytes += data.len();
        let kind = classify_bytes(&data);
        let sh = if cfg.enable_similarity_order {
            simhash64(&data)
        } else {
            0
        };
        sha_bytes.push(hex_to_sha256(name)?);
        sizes.push(data.len());
        kinds.push(kind);
        simhashes.push(sh);
    }

    let doc_order: Vec<usize> = if cfg.enable_similarity_order {
        order_documents_by_similarity(&kinds, &sizes, &simhashes)
    } else {
        (0..entries.len()).collect()
    };

    // Pass 2 (streaming in similarity order): peel Base64-ZIPs + structural chunking + global exact dedup.
    let mut dedup = ChunkDedup::new();
    let mut obj_chunks: Vec<Vec<u32>> = vec![Vec::new(); entries.len()];
    let mut obj_peels: Vec<Vec<StoredPeelRef>> = vec![Vec::new(); entries.len()];

    let mut peeled_b64_bytes = 0usize;
    let mut peeled_deflate_bytes = 0usize;
    let mut peeled_entries = 0usize;

    for &doc_idx in &doc_order {
        let raw = fs::read(corpus_dir.join(&entries[doc_idx]))?;
        let kind = kinds[doc_idx];
        if cfg.enable_peel {
            let pr = peel_object(&raw);
            peeled_b64_bytes += pr.peeled_b64_bytes;
            peeled_deflate_bytes += pr.peeled_deflate_bytes;
            peeled_entries += pr.matched_entries;

            let slices = if cfg.enable_structural_chunking {
                split_structural(&pr.outer_skeleton, kind)
            } else if pr.outer_skeleton.is_empty() {
                Vec::new()
            } else {
                vec![pr.outer_skeleton.as_slice()]
            };
            let mut cids = Vec::with_capacity(slices.len());
            for s in slices {
                cids.push(dedup.intern(s));
            }
            obj_chunks[doc_idx] = cids;

            if !pr.peels.is_empty() {
                let mut payload_chunk_lists: Vec<Vec<u32>> = Vec::with_capacity(pr.payloads.len());
                for p in &pr.payloads {
                    let pkind = classify_bytes(p);
                    let pslices = if cfg.enable_structural_chunking {
                        split_structural(p, pkind)
                    } else if p.is_empty() {
                        Vec::new()
                    } else {
                        vec![p.as_slice()]
                    };
                    let mut pcids = Vec::with_capacity(pslices.len());
                    for ps in pslices {
                        pcids.push(dedup.intern(ps));
                    }
                    payload_chunk_lists.push(pcids);
                }
                let mut stored_peels = Vec::with_capacity(pr.peels.len());
                for peel in pr.peels {
                    let skel_cid = dedup.intern(&peel.zip_skeleton);
                    let e_refs = peel
                        .entries
                        .into_iter()
                        .map(|e| {
                            (
                                e.skeleton_offset,
                                e.comp_len,
                                e.zlib_level,
                                payload_chunk_lists[e.payload_idx as usize].clone(),
                            )
                        })
                        .collect();
                    stored_peels.push(StoredPeelRef {
                        outer_offset: peel.outer_offset,
                        zip_skeleton_chunk: skel_cid,
                        entries: e_refs,
                    });
                }
                obj_peels[doc_idx] = stored_peels;
            }
        } else {
            let slices = if cfg.enable_structural_chunking {
                split_structural(&raw, kind)
            } else if raw.is_empty() {
                Vec::new()
            } else {
                vec![raw.as_slice()]
            };
            let mut cids = Vec::with_capacity(slices.len());
            for s in slices {
                cids.push(dedup.intern(s));
            }
            obj_chunks[doc_idx] = cids;
        }
    }

    let unique_chunk_bytes = dedup.total_unique_bytes();
    let num_chunks = dedup.chunks.len();

    // 2. Typed Identifier Dictionary + High-Bit WRT transforms (release intermediate vecs promptly!)
    let mut ident_dict_opt: Option<IdentDict> = if cfg.enable_ident_dict {
        Some(IdentDict::build(&sha_bytes, &dedup.chunks))
    } else {
        None
    };

    let pre_wrt_chunks: Vec<Vec<u8>> = if let Some(ref mut idict) = ident_dict_opt {
        dedup
            .chunks
            .iter()
            .map(|c| idict.encode_chunk_and_track(c, 0))
            .collect()
    } else if cfg.enable_wrt {
        dedup.chunks.iter().map(|c| escape_non_ascii(c)).collect()
    } else {
        std::mem::take(&mut dedup.chunks)
    };
    drop(dedup);

    let (wrt_dict_opt, encoded_chunks): (Option<WrtDict>, Vec<Vec<u8>>) = if cfg.enable_wrt {
        let wrt = WrtDict::train(&pre_wrt_chunks);
        let enc: Vec<Vec<u8>> = pre_wrt_chunks.iter().map(|c| wrt.encode(c)).collect();
        drop(pre_wrt_chunks);
        (Some(wrt), enc)
    } else {
        (None, pre_wrt_chunks)
    };
    let encoded_chunk_bytes: usize = encoded_chunks.iter().map(|c| c.len()).sum();

    // 3. Pack encoded chunks into solid blocks (preserving first-seen similarity order!)
    let mut blocks_raw: Vec<Vec<u8>> = Vec::new();
    let mut chunk_locs: Vec<ChunkLoc> = Vec::with_capacity(num_chunks);
    let mut cur_buf: Vec<u8> = Vec::with_capacity(cfg.block_target_bytes.min(32 * 1024 * 1024));

    for chunk in &encoded_chunks {
        if !cur_buf.is_empty() && cur_buf.len() + chunk.len() > cfg.block_target_bytes {
            blocks_raw.push(std::mem::take(&mut cur_buf));
            cur_buf = Vec::with_capacity(cfg.block_target_bytes.min(32 * 1024 * 1024));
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
    if !cur_buf.is_empty() || blocks_raw.is_empty() {
        blocks_raw.push(cur_buf);
    }
    let num_blocks = blocks_raw.len();

    // 4. Build object recipes & assign each object to its primary block group
    let mut doc_blocks: Vec<(u32, u16)> = Vec::with_capacity(entries.len());
    let mut recipes: Vec<ObjectRecipe> = Vec::with_capacity(entries.len());
    let mut chunk_group_masks: Vec<u64> = vec![0u64; num_chunks];

    for i in 0..entries.len() {
        let cids = &obj_chunks[i];
        let mut blk_set: HashSet<u32> = HashSet::new();
        for &cid in cids {
            blk_set.insert(chunk_locs[cid as usize].block_id);
        }
        for p in &obj_peels[i] {
            blk_set.insert(chunk_locs[p.zip_skeleton_chunk as usize].block_id);
            for (_, _, _, pcids) in &p.entries {
                for &pcid in pcids {
                    blk_set.insert(chunk_locs[pcid as usize].block_id);
                }
            }
        }
        let primary = cids
            .first()
            .map(|&cid| chunk_locs[cid as usize].block_id)
            .unwrap_or(0);
        doc_blocks.push((primary, blk_set.len() as u16));

        if primary < 64 {
            let gbit = 1u64 << primary;
            for &cid in cids {
                chunk_group_masks[cid as usize] |= gbit;
            }
            for p in &obj_peels[i] {
                chunk_group_masks[p.zip_skeleton_chunk as usize] |= gbit;
                for (_, _, _, pcids) in &p.entries {
                    for &pcid in pcids {
                        chunk_group_masks[pcid as usize] |= gbit;
                    }
                }
            }
        }

        recipes.push(ObjectRecipe {
            sha256: sha_bytes[i],
            raw_len: sizes[i] as u32,
            kind: kinds[i],
            primary_block: primary,
            chunk_ids: std::mem::take(&mut obj_chunks[i]),
            peels: std::mem::take(&mut obj_peels[i]),
        });
    }

    // Populate exact identifier -> group bitmasks in IdentDict (zero extra vocab bytes!)
    let (ident_dict_comp, ident_sha256_extra, ident_sha1, ident_uuids) =
        if let Some(ref mut idict) = ident_dict_opt {
            populate_ident_group_masks(idict, &encoded_chunks, &chunk_group_masks);
            let ser = idict.serialize(num_blocks);
            let comp = compress_blob(&ser, cfg.coder)?;
            (comp, idict.extra_sha256.len(), idict.sha1.len(), idict.uuids.len())
        } else {
            (Vec::new(), 0, 0, 0)
        };
    drop(encoded_chunks);

    let wrt_dict_comp = if let Some(ref wrt) = wrt_dict_opt {
        compress_blob(&wrt.serialize(), cfg.coder)?
    } else {
        Vec::new()
    };

    // 5. Pass 3 (streaming): build Vocab-Free Hybrid Bit-Plane Search Index without holding raw_docs!
    let mut search_idx = VocabFreeHybridIndex::new_empty(
        num_blocks as u32,
        cfg.idx_tok_buckets,
        cfg.idx_bg_buckets,
        cfg.idx_q_buckets,
        cfg.idx_q,
        cfg.idx_win,
    );
    let mut qhashes_scratch = Vec::new();
    for i in 0..entries.len() {
        let raw = fs::read(corpus_dir.join(&entries[i]))?;
        search_idx.add_doc(doc_blocks[i].0 as usize, &raw, &mut qhashes_scratch);
    }
    let search_fills = search_idx.fill_ratios();
    let search_comp = compress_blob(&search_idx.serialize(), cfg.coder)?;

    // 6. Build Compact Deduplicated Corpus Map (streaming, similarity-ordered!)
    let (corpus_map_raw_tsv_bytes, corpus_map_flat_comp_bytes, corpus_map_compact_comp) =
        if cfg.store_corpus_map {
            let map_entries =
                build_corpus_map_entries_streaming(corpus_dir, &entries, &kinds, &doc_blocks, &doc_order)?;
            let flat_tsv = render_corpus_map_tsv(&map_entries);
            let flat_comp = compress_blob(&flat_tsv, cfg.coder)?;
            let compact_raw = serialize_compact_corpus_map(&map_entries);
            let compact_comp = compress_blob(&compact_raw, cfg.coder)?;
            (flat_tsv.len(), flat_comp.len(), compact_comp)
        } else {
            (0, 0, Vec::new())
        };

    // 7. Serialize compact Catalog
    let catalog_raw = serialize_catalog(
        cfg.coder,
        cfg.enable_ident_dict,
        cfg.enable_wrt,
        &chunk_locs,
        &recipes,
    );
    let catalog_comp = compress_blob(&catalog_raw, cfg.coder)?;

    // 8. Compress all solid blocks in parallel (bounded to cfg.threads <= 4)
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.threads.max(1))
        .build()?;
    let blocks_comp: Vec<(u32, Vec<u8>)> = pool.install(|| {
        blocks_raw
            .par_iter()
            .map(|blk| {
                let c = compress_blob(blk, cfg.coder).expect("block compression failed");
                (blk.len() as u32, c)
            })
            .collect()
    });
    let text_blocks_bytes: usize = blocks_comp.iter().map(|(_, b)| b.len()).sum();

    // 9. Write single-file SQLite store (`SQLite format 3`)
    if store_path.exists() {
        fs::remove_file(store_path)?;
    }
    let mut conn = Connection::open(store_path)?;
    conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE meta (
             k TEXT PRIMARY KEY,
             v BLOB NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE blocks (
             block_id INTEGER PRIMARY KEY,
             raw_len INTEGER NOT NULL,
             data BLOB NOT NULL
         );",
    )?;
    {
        let tx = conn.transaction()?;
        {
            let mut ins_meta = tx.prepare("INSERT INTO meta (k, v) VALUES (?1, ?2)")?;
            ins_meta.execute(params!["version", b"self-index-v2".as_slice()])?;
            ins_meta.execute(params!["coder", &[cfg.coder as u8][..]])?;
            ins_meta.execute(params!["catalog", &catalog_comp])?;
            ins_meta.execute(params!["search_index", &search_comp])?;
            if !ident_dict_comp.is_empty() {
                ins_meta.execute(params!["ident_dict", &ident_dict_comp])?;
            }
            if !wrt_dict_comp.is_empty() {
                ins_meta.execute(params!["wrt_dict", &wrt_dict_comp])?;
            }
            if !corpus_map_compact_comp.is_empty() {
                ins_meta.execute(params!["corpus_map", &corpus_map_compact_comp])?;
            }
        }
        {
            let mut ins_blk =
                tx.prepare("INSERT INTO blocks (block_id, raw_len, data) VALUES (?1, ?2, ?3)")?;
            for (bid, (raw_len, data)) in blocks_comp.iter().enumerate() {
                ins_blk.execute(params![bid as i64, *raw_len as i64, data])?;
            }
        }
        tx.commit()?;
    }
    conn.execute_batch("VACUUM;")?;
    drop(conn);

    let sqlite_file_bytes = fs::metadata(store_path)?.len() as usize;

    Ok(StoreBreakdown {
        raw_bytes,
        num_objects: entries.len(),
        num_chunks,
        unique_chunk_bytes,
        encoded_chunk_bytes,
        num_blocks,
        text_blocks_bytes,
        catalog_bytes: catalog_comp.len(),
        ident_dict_bytes: ident_dict_comp.len(),
        wrt_dict_bytes: wrt_dict_comp.len(),
        search_index_bytes: search_comp.len(),
        corpus_map_raw_tsv_bytes,
        corpus_map_flat_comp_bytes,
        corpus_map_compact_comp_bytes: corpus_map_compact_comp.len(),
        sqlite_file_bytes,
        peeled_b64_bytes,
        peeled_deflate_bytes,
        peeled_entries,
        ident_sha256_extra,
        ident_sha1,
        ident_uuids,
        search_fills,
    })
}

pub struct StoreReader {
    conn: Connection,
    pub catalog: Catalog,
    pub ident_dict: Option<IdentDict>,
    pub wrt_dict: Option<WrtDict>,
    block_cache: HashMap<u32, Vec<u8>>,
    decoded_chunk_cache: HashMap<u32, Vec<u8>>,
}

impl StoreReader {
    pub fn open(store_path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            store_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let coder_blob: Vec<u8> =
            conn.query_row("SELECT v FROM meta WHERE k = 'coder'", [], |r| r.get(0))?;
        let coder = BlockCoder::from_u8(coder_blob[0]);
        let catalog_comp: Vec<u8> =
            conn.query_row("SELECT v FROM meta WHERE k = 'catalog'", [], |r| r.get(0))?;
        let catalog_raw = decompress_blob(&catalog_comp, coder)?;
        let catalog = deserialize_catalog(&catalog_raw)?;

        let ident_dict = if catalog.has_ident_dict {
            let comp: Vec<u8> =
                conn.query_row("SELECT v FROM meta WHERE k = 'ident_dict'", [], |r| r.get(0))?;
            let raw = decompress_blob(&comp, coder)?;
            let corpus_shas: Vec<[u8; 32]> = catalog.objects.iter().map(|o| o.sha256).collect();
            Some(IdentDict::deserialize(&raw, &corpus_shas)?)
        } else {
            None
        };

        let wrt_dict = if catalog.has_wrt {
            let comp: Vec<u8> =
                conn.query_row("SELECT v FROM meta WHERE k = 'wrt_dict'", [], |r| r.get(0))?;
            let raw = decompress_blob(&comp, coder)?;
            Some(WrtDict::deserialize(&raw)?)
        } else {
            None
        };

        Ok(Self {
            conn,
            catalog,
            ident_dict,
            wrt_dict,
            block_cache: HashMap::new(),
            decoded_chunk_cache: HashMap::new(),
        })
    }

    pub fn load_search_index(&self) -> Result<VocabFreeHybridIndex> {
        let comp: Vec<u8> =
            self.conn.query_row("SELECT v FROM meta WHERE k = 'search_index'", [], |r| r.get(0))?;
        let raw = decompress_blob(&comp, self.catalog.coder)?;
        VocabFreeHybridIndex::deserialize(&raw)
    }

    pub fn load_corpus_map_tsv(&self) -> Result<(Vec<u8>, usize)> {
        let comp: Vec<u8> =
            self.conn.query_row("SELECT v FROM meta WHERE k = 'corpus_map'", [], |r| r.get(0))?;
        let comp_len = comp.len();
        let raw = decompress_blob(&comp, self.catalog.coder)?;
        let entries = deserialize_compact_corpus_map(&raw)?;
        Ok((render_corpus_map_tsv(&entries), comp_len))
    }

    pub fn get_block(&mut self, block_id: u32) -> Result<&[u8]> {
        if !self.block_cache.contains_key(&block_id) {
            let (raw_len, comp): (i64, Vec<u8>) = self.conn.query_row(
                "SELECT raw_len, data FROM blocks WHERE block_id = ?1",
                params![block_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let dec = decompress_blob_with_hint(&comp, self.catalog.coder, raw_len as usize)?;
            self.block_cache.insert(block_id, dec);
        }
        Ok(self.block_cache.get(&block_id).unwrap().as_slice())
    }

    /// Decode a single chunk `cid` through WRT -> IdentDict (caching decoded bytes per chunk!).
    pub fn get_decoded_chunk(&mut self, cid: u32) -> Result<&[u8]> {
        if !self.decoded_chunk_cache.contains_key(&cid) {
            let loc = self.catalog.chunks[cid as usize].clone();
            self.get_block(loc.block_id)?;
            let raw_slice =
                &self.block_cache.get(&loc.block_id).unwrap()[loc.offset as usize..(loc.offset + loc.len) as usize];

            let decoded = match (&self.wrt_dict, &self.ident_dict) {
                (Some(wrt), Some(idict)) => {
                    let after_wrt = wrt.decode(raw_slice)?;
                    idict.decode_chunk(&after_wrt)?
                }
                (Some(wrt), None) => {
                    let after_wrt = wrt.decode(raw_slice)?;
                    unescape_non_ascii(&after_wrt)?
                }
                (None, Some(idict)) => idict.decode_chunk(raw_slice)?,
                (None, None) => raw_slice.to_vec(),
            };
            self.decoded_chunk_cache.insert(cid, decoded);
        }
        Ok(self.decoded_chunk_cache.get(&cid).unwrap().as_slice())
    }

    pub fn reconstruct_object_by_idx(&mut self, idx: usize) -> Result<Vec<u8>> {
        let obj = self.catalog.objects[idx].clone();
        let mut skel = Vec::with_capacity(obj.raw_len as usize);
        for &cid in &obj.chunk_ids {
            let slice = self.get_decoded_chunk(cid)?;
            skel.extend_from_slice(slice);
        }
        if obj.peels.is_empty() {
            return Ok(skel);
        }
        let mut payloads = Vec::new();
        let mut peels = Vec::with_capacity(obj.peels.len());
        for p in &obj.peels {
            let zip_skeleton = self.get_decoded_chunk(p.zip_skeleton_chunk)?.to_vec();
            let mut entries = Vec::with_capacity(p.entries.len());
            for (soff, clen, lvl, pcids) in &p.entries {
                let pidx = payloads.len() as u32;
                let mut full_p = Vec::new();
                for &pcid in pcids {
                    full_p.extend_from_slice(self.get_decoded_chunk(pcid)?);
                }
                payloads.push(full_p);
                entries.push(ZipEntryRecipe {
                    skeleton_offset: *soff,
                    comp_len: *clen,
                    zlib_level: *lvl,
                    payload_idx: pidx,
                });
            }
            peels.push(B64ZipPeel {
                outer_offset: p.outer_offset,
                zip_skeleton,
                entries,
            });
        }
        unpeel_object(&skel, &peels, &payloads)
    }

    pub fn get_by_sha(&mut self, sha_hex: &str) -> Result<Vec<u8>> {
        let sha = hex_to_sha256(sha_hex)?;
        let idx = *self
            .catalog
            .sha_to_obj
            .get(&sha)
            .with_context(|| format!("unknown sha256: {}", sha_hex))?;
        self.reconstruct_object_by_idx(idx)
    }

    pub fn unpack_all(&mut self, out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)?;
        let mut compressed_batch: Vec<(u32, usize, Vec<u8>)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT block_id, raw_len, data FROM blocks ORDER BY block_id")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as usize, r.get::<_, Vec<u8>>(2)?))
            })?;
            for row in rows {
                compressed_batch.push(row?);
            }
        }
        let coder = self.catalog.coder;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        let decompressed: Vec<(u32, Vec<u8>)> = pool.install(|| {
            compressed_batch
                .into_par_iter()
                .map(|(bid, raw_len, comp)| {
                    let dec = decompress_blob_with_hint(&comp, coder, raw_len)
                        .expect("block decompress failed");
                    (bid, dec)
                })
                .collect()
        });
        for (bid, dec) in decompressed {
            self.block_cache.insert(bid, dec);
        }
        let n = self.catalog.objects.len();
        for idx in 0..n {
            let sha_hex = sha256_to_hex(&self.catalog.objects[idx].sha256);
            let bytes = self.reconstruct_object_by_idx(idx)?;
            fs::write(out_dir.join(sha_hex), bytes)?;
        }
        Ok(())
    }

    pub fn get_many(&mut self, hashes: &[String], out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)?;
        let mut reqs: Vec<(u32, usize, &str)> = Vec::with_capacity(hashes.len());
        for h in hashes {
            let sha = hex_to_sha256(h)?;
            let idx = *self
                .catalog
                .sha_to_obj
                .get(&sha)
                .with_context(|| format!("unknown sha256: {}", h))?;
            reqs.push((self.catalog.objects[idx].primary_block, idx, h.as_str()));
        }
        reqs.sort_unstable_by_key(|r| r.0);
        for (_, idx, h) in reqs {
            let bytes = self.reconstruct_object_by_idx(idx)?;
            fs::write(out_dir.join(h), bytes)?;
        }
        Ok(())
    }

    /// Exact literal search combining:
    /// 1. Typed Identifier Dictionary fast-path (0 extra vocab bytes, 0 FP for SHA-256/SHA-1/UUID)
    /// 2. Vocab-Free Hybrid Bit-Plane Index (interior tokens + bigrams + winnowed q-grams)
    /// 3. Minimal block decompression + exact chunk/seam verification!
    pub fn search_exact(&mut self, literal: &[u8]) -> Result<(Vec<String>, usize, usize)> {
        let sidx = self.load_search_index()?;
        let ident_mask = if self.catalog.group_to_objs.len() <= 64 {
            self.ident_dict
                .as_ref()
                .and_then(|d| d.query_group_mask(literal))
        } else {
            None
        };
        let cand_groups = sidx.query_groups(literal, ident_mask);
        self.verify_candidate_groups(literal, &cand_groups)
    }

    pub fn verify_candidate_groups(
        &mut self,
        literal: &[u8],
        cand_groups: &[u32],
    ) -> Result<(Vec<String>, usize, usize)> {
        if literal.is_empty() {
            let all = self
                .catalog
                .objects
                .iter()
                .map(|o| sha256_to_hex(&o.sha256))
                .collect();
            return Ok((all, cand_groups.len(), 0));
        }

        let finder = Finder::new(literal);
        // Pre-fetch & decompress all candidate blocks in parallel (up to 4 threads) for fast search!
        let mut needed_blocks: Vec<u32> = Vec::new();
        let mut seen_b: HashSet<u32> = HashSet::new();
        for &g in cand_groups {
            if let Some(objs) = self.catalog.group_to_objs.get(g as usize) {
                for &obj_idx in objs {
                    for &cid in &self.catalog.objects[obj_idx].chunk_ids {
                        let bid = self.catalog.chunks[cid as usize].block_id;
                        if !self.block_cache.contains_key(&bid) && seen_b.insert(bid) {
                            needed_blocks.push(bid);
                        }
                    }
                    for p in &self.catalog.objects[obj_idx].peels {
                        let sbid = self.catalog.chunks[p.zip_skeleton_chunk as usize].block_id;
                        if !self.block_cache.contains_key(&sbid) && seen_b.insert(sbid) {
                            needed_blocks.push(sbid);
                        }
                        for (_, _, _, pcids) in &p.entries {
                            for &pcid in pcids {
                                let pbid = self.catalog.chunks[pcid as usize].block_id;
                                if !self.block_cache.contains_key(&pbid) && seen_b.insert(pbid) {
                                    needed_blocks.push(pbid);
                                }
                            }
                        }
                    }
                }
            }
        }
        if needed_blocks.len() >= 2 {
            let mut compressed_batch: Vec<(u32, usize, Vec<u8>)> = Vec::with_capacity(needed_blocks.len());
            {
                let mut stmt = self.conn.prepare_cached("SELECT raw_len, data FROM blocks WHERE block_id = ?1")?;
                for &bid in &needed_blocks {
                    let (raw_len, comp): (i64, Vec<u8>) = stmt.query_row(params![bid as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    compressed_batch.push((bid, raw_len as usize, comp));
                }
            }
            let coder = self.catalog.coder;
            let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
            let decompressed: Vec<(u32, Vec<u8>)> = pool.install(|| {
                compressed_batch
                    .into_par_iter()
                    .map(|(bid, raw_len, comp)| {
                        let dec = decompress_blob_with_hint(&comp, coder, raw_len)
                            .expect("parallel block decompress failed");
                        (bid, dec)
                    })
                    .collect()
            });
            for (bid, dec) in decompressed {
                self.block_cache.insert(bid, dec);
            }
        }

        let mut decoded_blocks: HashSet<u32> = HashSet::new();
        let mut decoded_bytes = 0usize;
        for &bid in &seen_b {
            if let Some(blk) = self.block_cache.get(&bid) {
                if decoded_blocks.insert(bid) {
                    decoded_bytes += blk.len();
                }
            }
        }

        // Gather all unique candidate non-peel chunk IDs and scan them in parallel (4 threads)!
        let mut cand_objs: Vec<usize> = Vec::new();
        let mut cand_cids_set: HashSet<u32> = HashSet::new();
        for &g in cand_groups {
            if let Some(objs) = self.catalog.group_to_objs.get(g as usize) {
                for &obj_idx in objs {
                    cand_objs.push(obj_idx);
                    if self.catalog.objects[obj_idx].peels.is_empty() {
                        for &cid in &self.catalog.objects[obj_idx].chunk_ids {
                            cand_cids_set.insert(cid);
                        }
                    }
                }
            }
        }
        // Make sure any single needed block (if needed_blocks.len() == 1) is loaded
        for &bid in &needed_blocks {
            let len = self.get_block(bid)?.len();
            if decoded_blocks.insert(bid) {
                decoded_bytes += len;
            }
        }

        let cand_cids: Vec<u32> = cand_cids_set.into_iter().collect();
        let block_cache = &self.block_cache;
        let chunks_meta = &self.catalog.chunks;
        let wrt_opt = &self.wrt_dict;
        let ident_opt = &self.ident_dict;
        let qlen = literal.len();
        let edge_len = qlen.saturating_sub(1);

        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        // Parallel scan: decode each unique candidate chunk ONCE, return (cid, matched, head_edge, tail_edge)
        let scan_results: Vec<(u32, bool, Vec<u8>, Vec<u8>)> = pool.install(|| {
            cand_cids
                .par_iter()
                .filter_map(|&cid| {
                    let loc = &chunks_meta[cid as usize];
                    let blk = block_cache.get(&loc.block_id)?;
                    let raw_slice = &blk[loc.offset as usize..(loc.offset + loc.len) as usize];
                    let mut scratch = Vec::with_capacity(raw_slice.len() * 2);
                    decode_chunk_into(raw_slice, wrt_opt.as_ref(), ident_opt.as_ref(), &mut scratch).ok()?;
                    if finder.find(&scratch).is_some() {
                        Some((cid, true, Vec::new(), Vec::new()))
                    } else if edge_len > 0 {
                        let h = scratch[..edge_len.min(scratch.len())].to_vec();
                        let t_start = scratch.len().saturating_sub(edge_len);
                        let t = scratch[t_start..].to_vec();
                        Some((cid, false, h, t))
                    } else {
                        Some((cid, false, Vec::new(), Vec::new()))
                    }
                })
                .collect()
        });

        let mut matched_cids: HashSet<u32> = HashSet::new();
        let mut chunk_edges: HashMap<u32, (Vec<u8>, Vec<u8>)> = HashMap::with_capacity(scan_results.len());
        for (cid, hit, h, t) in scan_results {
            if hit {
                matched_cids.insert(cid);
            } else if edge_len > 0 {
                chunk_edges.insert(cid, (h, t));
            }
        }

        let mut seam_buf: Vec<u8> = Vec::with_capacity(qlen * 2);
        let mut hits: Vec<String> = Vec::new();

        for obj_idx in cand_objs {
            let has_peels = !self.catalog.objects[obj_idx].peels.is_empty();
            if has_peels {
                let full = self.reconstruct_object_by_idx(obj_idx)?;
                if finder.find(&full).is_some() {
                    hits.push(sha256_to_hex(&self.catalog.objects[obj_idx].sha256));
                }
                continue;
            }

            let cids = &self.catalog.objects[obj_idx].chunk_ids;
            let mut matched = cids.iter().any(|cid| matched_cids.contains(cid));

            if !matched && cids.len() >= 2 && edge_len > 0 {
                let mut tail: Vec<u8> = Vec::with_capacity(qlen);
                for &cid in cids {
                    let Some((head_e, tail_e)) = chunk_edges.get(&cid) else {
                        tail.clear();
                        continue;
                    };
                    if !tail.is_empty() {
                        seam_buf.clear();
                        seam_buf.extend_from_slice(&tail);
                        seam_buf.extend_from_slice(head_e);
                        if finder.find(&seam_buf).is_some() {
                            matched = true;
                            break;
                        }
                    }
                    if tail_e.len() >= edge_len {
                        tail.clear();
                        tail.extend_from_slice(tail_e);
                    } else {
                        tail.extend_from_slice(tail_e);
                        if tail.len() > edge_len {
                            let drop_n = tail.len() - edge_len;
                            tail.drain(0..drop_n);
                        }
                    }
                }
            }

            if matched {
                hits.push(sha256_to_hex(&self.catalog.objects[obj_idx].sha256));
            }
        }

        hits.sort();
        Ok((hits, cand_groups.len(), decoded_bytes))
    }
}

pub fn compress_blob(data: &[u8], coder: BlockCoder) -> Result<Vec<u8>> {
    match coder {
        BlockCoder::Zstd19 => Ok(zstd::bulk::compress(data, 19)?),
        BlockCoder::Xz6 => compress_xz(data, 6),
        BlockCoder::Xz9 => compress_xz(data, 9),
        BlockCoder::Xz9e => compress_xz_extreme(data, 9),
    }
}

pub fn decompress_blob(data: &[u8], coder: BlockCoder) -> Result<Vec<u8>> {
    match coder {
        BlockCoder::Zstd19 => Ok(zstd::stream::decode_all(data)?),
        BlockCoder::Xz6 | BlockCoder::Xz9 | BlockCoder::Xz9e => decompress_xz(data),
    }
}

pub fn decompress_blob_with_hint(data: &[u8], coder: BlockCoder, raw_len: usize) -> Result<Vec<u8>> {
    match coder {
        BlockCoder::Zstd19 => Ok(zstd::bulk::decompress(data, raw_len + 64)?),
        BlockCoder::Xz6 | BlockCoder::Xz9 | BlockCoder::Xz9e => decompress_xz(data),
    }
}

/// Fused single-pass WRT + IdentDict chunk decoder writing directly into `out`.
fn decode_chunk_into(
    raw_slice: &[u8],
    wrt_opt: Option<&WrtDict>,
    ident_opt: Option<&IdentDict>,
    out: &mut Vec<u8>,
) -> Result<()> {
    match (wrt_opt, ident_opt) {
        (Some(wrt), Some(idict)) => {
            let after_wrt = wrt.decode(raw_slice)?;
            let dec = idict.decode_chunk(&after_wrt)?;
            out.extend_from_slice(&dec);
        }
        (Some(wrt), None) => {
            let after_wrt = wrt.decode(raw_slice)?;
            let dec = unescape_non_ascii(&after_wrt)?;
            out.extend_from_slice(&dec);
        }
        (None, Some(idict)) => {
            let dec = idict.decode_chunk(raw_slice)?;
            out.extend_from_slice(&dec);
        }
        (None, None) => {
            out.extend_from_slice(raw_slice);
        }
    }
    Ok(())
}

fn serialize_catalog(
    coder: BlockCoder,
    has_ident_dict: bool,
    has_wrt: bool,
    chunks: &[ChunkLoc],
    objects: &[ObjectRecipe],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunks.len() * 6 + objects.len() * 48);
    out.push(coder as u8);
    let flags = (has_ident_dict as u8) | ((has_wrt as u8) << 1);
    out.push(flags);
    encode_varint(chunks.len() as u32, &mut out);
    encode_varint(objects.len() as u32, &mut out);

    let mut prev_bid = 0u32;
    for c in chunks {
        encode_varint(c.block_id - prev_bid, &mut out);
        prev_bid = c.block_id;
    }
    for c in chunks {
        encode_varint(c.len, &mut out);
    }
    for o in objects {
        out.extend_from_slice(&o.sha256);
    }
    for o in objects {
        encode_varint(o.raw_len, &mut out);
    }
    for o in objects {
        out.push(o.kind as u8);
    }
    for o in objects {
        encode_varint(o.primary_block, &mut out);
    }
    for o in objects {
        encode_varint(o.chunk_ids.len() as u32, &mut out);
        let mut prev = 0i64;
        for &cid in &o.chunk_ids {
            let delta = (cid as i64) - prev;
            let zz = ((delta << 1) ^ (delta >> 63)) as u32;
            encode_varint(zz, &mut out);
            prev = cid as i64;
        }
    }
    let peeled_objs: Vec<(usize, &Vec<StoredPeelRef>)> = objects
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.peels.is_empty())
        .map(|(i, o)| (i, &o.peels))
        .collect();
    encode_varint(peeled_objs.len() as u32, &mut out);
    for (oid, peels) in peeled_objs {
        encode_varint(oid as u32, &mut out);
        encode_varint(peels.len() as u32, &mut out);
        for p in peels {
            encode_varint(p.outer_offset, &mut out);
            encode_varint(p.zip_skeleton_chunk, &mut out);
            encode_varint(p.entries.len() as u32, &mut out);
            for (soff, clen, lvl, pcids) in &p.entries {
                encode_varint(*soff, &mut out);
                encode_varint(*clen, &mut out);
                out.push(*lvl);
                encode_varint(pcids.len() as u32, &mut out);
                for &pcid in pcids {
                    encode_varint(pcid, &mut out);
                }
            }
        }
    }
    out
}

fn deserialize_catalog(data: &[u8]) -> Result<Catalog> {
    let mut pos = 0usize;
    let coder = BlockCoder::from_u8(data[pos]);
    pos += 1;
    let flags = data[pos];
    pos += 1;
    let has_ident_dict = (flags & 1) != 0;
    let has_wrt = (flags & 2) != 0;
    let num_chunks = decode_varint(data, &mut pos) as usize;
    let num_objects = decode_varint(data, &mut pos) as usize;

    let mut bids = Vec::with_capacity(num_chunks);
    let mut cur_bid = 0u32;
    for _ in 0..num_chunks {
        cur_bid += decode_varint(data, &mut pos);
        bids.push(cur_bid);
    }
    let mut chunks = Vec::with_capacity(num_chunks);
    let mut blk_off = 0u32;
    let mut last_bid = u32::MAX;
    for i in 0..num_chunks {
        let len = decode_varint(data, &mut pos);
        let bid = bids[i];
        if bid != last_bid {
            blk_off = 0;
            last_bid = bid;
        }
        chunks.push(ChunkLoc {
            block_id: bid,
            offset: blk_off,
            len,
        });
        blk_off += len;
    }

    let mut shas = Vec::with_capacity(num_objects);
    for _ in 0..num_objects {
        let mut s = [0u8; 32];
        s.copy_from_slice(&data[pos..pos + 32]);
        pos += 32;
        shas.push(s);
    }
    let mut raw_lens = Vec::with_capacity(num_objects);
    for _ in 0..num_objects {
        raw_lens.push(decode_varint(data, &mut pos));
    }
    let mut kinds = Vec::with_capacity(num_objects);
    for _ in 0..num_objects {
        kinds.push(DocKind::from_u8(data[pos]));
        pos += 1;
    }
    let mut primary_blocks = Vec::with_capacity(num_objects);
    let mut max_blk = 0u32;
    for _ in 0..num_objects {
        let pb = decode_varint(data, &mut pos);
        if pb > max_blk {
            max_blk = pb;
        }
        primary_blocks.push(pb);
    }
    let mut chunk_lists = Vec::with_capacity(num_objects);
    for _ in 0..num_objects {
        let cnt = decode_varint(data, &mut pos) as usize;
        let mut list = Vec::with_capacity(cnt);
        let mut prev = 0i64;
        for _ in 0..cnt {
            let zz = decode_varint(data, &mut pos);
            let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
            prev += delta;
            list.push(prev as u32);
        }
        chunk_lists.push(list);
    }

    let mut objects: Vec<ObjectRecipe> = (0..num_objects)
        .map(|i| ObjectRecipe {
            sha256: shas[i],
            raw_len: raw_lens[i],
            kind: kinds[i],
            primary_block: primary_blocks[i],
            chunk_ids: std::mem::take(&mut chunk_lists[i]),
            peels: Vec::new(),
        })
        .collect();

    let num_peeled = decode_varint(data, &mut pos) as usize;
    for _ in 0..num_peeled {
        let oid = decode_varint(data, &mut pos) as usize;
        let pcnt = decode_varint(data, &mut pos) as usize;
        let mut peels = Vec::with_capacity(pcnt);
        for _ in 0..pcnt {
            let outer_offset = decode_varint(data, &mut pos);
            let zip_skeleton_chunk = decode_varint(data, &mut pos);
            let ecnt = decode_varint(data, &mut pos) as usize;
            let mut entries = Vec::with_capacity(ecnt);
            for _ in 0..ecnt {
                let soff = decode_varint(data, &mut pos);
                let clen = decode_varint(data, &mut pos);
                let lvl = data[pos];
                pos += 1;
                let n_pc = decode_varint(data, &mut pos) as usize;
                let mut pcids = Vec::with_capacity(n_pc);
                for _ in 0..n_pc {
                    pcids.push(decode_varint(data, &mut pos));
                }
                entries.push((soff, clen, lvl, pcids));
            }
            peels.push(StoredPeelRef {
                outer_offset,
                zip_skeleton_chunk,
                entries,
            });
        }
        objects[oid].peels = peels;
    }

    let mut sha_to_obj = HashMap::with_capacity(num_objects);
    let mut group_to_objs: Vec<Vec<usize>> = vec![Vec::new(); (max_blk as usize) + 1];
    for (i, o) in objects.iter().enumerate() {
        sha_to_obj.insert(o.sha256, i);
        group_to_objs[o.primary_block as usize].push(i);
    }

    Ok(Catalog {
        coder,
        has_ident_dict,
        has_wrt,
        chunks,
        objects,
        sha_to_obj,
        group_to_objs,
    })
}

pub fn hex_to_sha256(s: &str) -> Result<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        bail!("invalid sha256 hex length: {}", b.len());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = (hex_val(b[2 * i])? << 4) | hex_val(b[2 * i + 1])?;
    }
    Ok(out)
}

#[inline]
fn hex_val(c: u8) -> Result<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => bail!("invalid hex char"),
    }
}

pub fn sha256_to_hex(sha: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in sha {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}
