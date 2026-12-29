//! Project-conditional mode (`--git-repo` read-only external reference):
//! - Restores the 4,242 git-identical corpus objects directly from a read-only git
//!   repository via batched `git -C <repo> cat-file --batch`, storing only an immutable
//!   base commit OID + 2-byte tree index (for origin/main blobs) or 20-byte blob OID
//!   (for historical blobs) + 8-byte SHA-256 lookup prefix (verified by SHA-256 on decode).
//! - Packs the remaining 869 objects using free structural chunk borrowing from the 4,242
//!   git blobs + Typed Identifier Dictionary + High-Bit WRT + xz-9e/zstd-19 in SQLite.
//! - Covers ALL 5,111 objects (including all 4,242 external git objects!) in exact literal
//!   search (`search_wrong == 0`) via a configurable Vocab-Free Hybrid Bit-Plane Index over
//!   SimHash-clustered git groups, and benchmarks every index family's exact cost for
//!   covering external git-identical text.

use crate::bwt_rindex::{RlfmIndex, compress_xz, decode_varint, encode_varint};
use crate::chunk::{
    ChunkDedup, DocKind, classify_bytes, hash128, order_documents_by_similarity, simhash64,
    split_structural,
};
use crate::corpus_map::{build_corpus_map_entries, serialize_compact_corpus_map};
use crate::ident_dict::{IdentDict, TAG_RAW_ESC};
use crate::peel::{B64ZipPeel, ZipEntryRecipe, peel_object, unpeel_object};
use crate::search_idx::{
    BitSlicedQgramIndex, PerGroupBinaryFuseIndex, PerGroupBloomIndex, PerGroupXor8Index,
    TermChunkIndex, VocabFreeHybridIndex,
};
use crate::store::{
    BlockCoder, ChunkLoc, StoredPeelRef, compress_blob, decompress_blob, decompress_blob_with_hint,
    hex_to_sha256, sha256_to_hex,
};
use crate::wrt::WrtDict;
use anyhow::{Context, Result, bail};
use memchr::memmem::Finder;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct PcConfig {
    pub coder: BlockCoder,
    pub block_target_bytes: usize,
    pub enable_git_borrow: bool,
    pub enable_ident_dict: bool,
    pub enable_wrt: bool,
    pub use_base_tree_idx: bool,
    pub use_prefix8_sha: bool,
    pub store_corpus_map: bool,
    /// Number of similarity-clustered groups for the 4,242 external git-identical objects.
    pub git_groups: usize,
    /// VocabFreeHybridIndex sizing for the 4,242 external git-identical objects (0 = no git index, full stream scan).
    pub git_tok_buckets: u32,
    pub git_bg_buckets: u32,
    pub git_q_buckets: u32,
    pub git_q: u8,
    pub git_win: u8,
    pub threads: usize,
}

impl Default for PcConfig {
    fn default() -> Self {
        Self {
            coder: BlockCoder::Xz6,
            block_target_bytes: 16 * 1024 * 1024,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            store_corpus_map: false,
            git_groups: 32,
            git_tok_buckets: 16384,
            git_bg_buckets: 16384,
            git_q_buckets: 16384,
            git_q: 6,
            git_win: 8,
            threads: 4,
        }
    }
}

/// Chunk source inside a packed (non-git) object: either a local chunk in `blocks`
/// or a zero-byte-cost slice borrowed directly from one of the 4,242 git-identical blobs!
#[derive(Debug, Clone, Copy)]
pub enum ChunkRef {
    Local(u32),
    BorrowedGit {
        git_obj_idx: u16,
        offset: u32,
        len: u32,
    },
}

#[derive(Debug, Clone)]
pub struct GitObjRef {
    pub sha_prefix8: [u8; 8],
    pub full_sha256: Option<[u8; 32]>, // only populated when use_prefix8_sha == false
    pub git_oid: [u8; 20],
    pub base_tree_idx: Option<u32>, // index into sorted `git ls-tree -r <base_commit>`
    pub git_group: u16,
}

#[derive(Debug, Clone)]
pub struct PackedObjRecipe {
    pub sha_prefix8: [u8; 8],
    pub full_sha256: Option<[u8; 32]>,
    pub raw_len: u32,
    pub primary_block: u32,
    pub chunks: Vec<ChunkRef>,
    pub peels: Vec<StoredPeelRef>,
}

#[derive(Debug, Clone)]
pub struct PcBreakdown {
    pub raw_bytes: usize,
    pub total_objects: usize,
    pub git_objects: usize,
    pub git_raw_bytes: usize,
    pub git_in_base_tree: usize,
    pub packed_objects: usize,
    pub packed_raw_bytes: usize,
    pub borrowed_chunks: usize,
    pub borrowed_bytes: usize,
    pub local_unique_chunks: usize,
    pub local_unique_bytes: usize,
    pub local_encoded_bytes: usize,
    pub text_blocks_bytes: usize,
    pub git_refs_bytes: usize,
    pub packed_catalog_bytes: usize,
    pub ident_dict_bytes: usize,
    pub wrt_dict_bytes: usize,
    pub pack_search_index_bytes: usize,
    pub git_search_index_bytes: usize,
    pub corpus_map_bytes: usize,
    pub sqlite_file_bytes: usize,
}

// ============================================================================
// Read-Only Git Helpers (strictly read-only: rev-parse, ls-tree, cat-file)
// ============================================================================

pub fn load_git_map_tsv(path: &Path) -> Result<HashMap<String, [u8; 20]>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading git mapping TSV {:?}", path))?;
    let mut map = HashMap::with_capacity(5000);
    for line in text.lines() {
        let mut it = line.split('\t');
        let Some(sha) = it.next() else { continue };
        let Some(oid_hex) = it.next() else { continue };
        if sha.len() == 64 && oid_hex.len() == 40 {
            map.insert(sha.to_string(), hex_to_oid20(oid_hex)?);
        }
    }
    Ok(map)
}

fn git_rev_parse(repo: &Path, rev: &str) -> Result<[u8; 20]> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("rev-parse")
        .arg(rev)
        .output()
        .context("running git rev-parse")?;
    if !out.status.success() {
        bail!("git rev-parse {} failed", rev);
    }
    let hex = String::from_utf8(out.stdout)?.trim().to_string();
    hex_to_oid20(&hex)
}

/// Read sorted list of distinct blob OIDs at immutable `commit_oid` via `git ls-tree -r`.
fn git_ls_tree_blobs(repo: &Path, commit_oid: &[u8; 20]) -> Result<Vec<[u8; 20]>> {
    let hex = oid20_to_hex(commit_oid);
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("ls-tree")
        .arg("-r")
        .arg(&hex)
        .output()
        .context("running git ls-tree -r")?;
    if !out.status.success() {
        bail!("git ls-tree -r {} failed", hex);
    }
    let mut oids: Vec<[u8; 20]> = Vec::with_capacity(14000);
    for line in out.stdout.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        // Format: "<mode> <type> <oid>\t<path>"
        let tab = memchr::memchr(b'\t', line).unwrap_or(line.len());
        let meta = &line[..tab];
        let mut parts = meta.split(|&b| b == b' ');
        let _mode = parts.next();
        let kind = parts.next();
        let oid = parts.next();
        if kind == Some(b"blob") {
            if let Some(oid_b) = oid {
                if oid_b.len() == 40 {
                    if let Ok(s) = std::str::from_utf8(oid_b) {
                        oids.push(hex_to_oid20(s)?);
                    }
                }
            }
        }
    }
    oids.sort_unstable();
    oids.dedup();
    Ok(oids)
}

/// Stream any list of git blob OIDs out of `repo` in ONE `git cat-file --batch` invocation.
pub fn git_cat_file_batch(repo: &Path, oids: &[[u8; 20]]) -> Result<Vec<Vec<u8>>> {
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("cat-file")
        .arg("--batch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning git cat-file --batch")?;

    let mut stdin = child.stdin.take().unwrap();
    let mut input = Vec::with_capacity(oids.len() * 41);
    for oid in oids {
        input.extend_from_slice(oid20_to_hex(oid).as_bytes());
        input.push(b'\n');
    }
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&input)?;
        Ok(())
    });

    let mut reader = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    let mut blobs = Vec::with_capacity(oids.len());
    let mut hdr = String::new();
    for _ in 0..oids.len() {
        hdr.clear();
        let n = reader.read_line(&mut hdr)?;
        if n == 0 {
            bail!("unexpected EOF from git cat-file --batch");
        }
        let mut parts = hdr.split_whitespace();
        let _oid = parts.next();
        let kind = parts.next().unwrap_or("");
        let sz_str = parts.next().unwrap_or("0");
        if kind == "missing" {
            bail!("git blob missing: {}", hdr.trim());
        }
        let sz: usize = sz_str.parse()?;
        let mut buf = vec![0u8; sz];
        reader.read_exact(&mut buf)?;
        let mut nl = [0u8; 1];
        reader.read_exact(&mut nl)?;
        blobs.push(buf);
    }

    writer
        .join()
        .map_err(|_| anyhow::anyhow!("stdin writer thread panicked"))??;
    let status = child.wait()?;
    if !status.success() {
        bail!("git cat-file --batch exited with {}", status);
    }
    Ok(blobs)
}

// ============================================================================
// Project-Conditional Pack
// ============================================================================

pub fn pack_project_conditional(
    corpus_dir: &Path,
    store_path: &Path,
    git_repo: &Path,
    git_map_tsv: &Path,
    cfg: &PcConfig,
) -> Result<PcBreakdown> {
    let git_map = load_git_map_tsv(git_map_tsv)?;

    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir)? {
        let e = e?;
        if e.file_type()?.is_file() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();

    // Partition corpus into git-identical vs remaining packed objects
    let mut git_names: Vec<String> = Vec::new();
    let mut git_oids_raw: Vec<[u8; 20]> = Vec::new();
    let mut git_shas_raw: Vec<[u8; 32]> = Vec::new();

    let mut pack_names: Vec<String> = Vec::new();
    let mut pack_shas: Vec<[u8; 32]> = Vec::new();
    let mut pack_docs: Vec<Vec<u8>> = Vec::new();
    let mut pack_kinds: Vec<DocKind> = Vec::new();
    let mut pack_sizes: Vec<usize> = Vec::new();
    let mut pack_shs: Vec<u64> = Vec::new();

    let mut raw_bytes = 0usize;
    let mut packed_raw_bytes = 0usize;

    for name in &names {
        let sha = hex_to_sha256(name)?;
        if let Some(&oid) = git_map.get(name) {
            git_names.push(name.clone());
            git_oids_raw.push(oid);
            git_shas_raw.push(sha);
        } else {
            let data = fs::read(corpus_dir.join(name))?;
            raw_bytes += data.len();
            packed_raw_bytes += data.len();
            pack_kinds.push(classify_bytes(&data));
            pack_sizes.push(data.len());
            pack_shs.push(simhash64(&data));
            pack_names.push(name.clone());
            pack_shas.push(sha);
            pack_docs.push(data);
        }
    }

    // Fetch all 4,242 git-identical blobs in ONE read-only batch call (~270 ms)
    let git_blobs_raw = git_cat_file_batch(git_repo, &git_oids_raw)?;
    let mut git_raw_bytes = 0usize;
    let mut git_kinds: Vec<DocKind> = Vec::with_capacity(git_blobs_raw.len());
    let mut git_sizes: Vec<usize> = Vec::with_capacity(git_blobs_raw.len());
    let mut git_simhashes: Vec<u64> = Vec::with_capacity(git_blobs_raw.len());
    for b in &git_blobs_raw {
        git_raw_bytes += b.len();
        raw_bytes += b.len();
        git_kinds.push(classify_bytes(b));
        git_sizes.push(b.len());
        git_simhashes.push(simhash64(b));
    }

    // Order git-identical objects by SimHash-TSP so search groups have high locality!
    let git_order = order_documents_by_similarity(&git_kinds, &git_sizes, &git_simhashes);
    let n_git = git_order.len();
    let g_git = cfg.git_groups.max(1).min(n_git.max(1));

    // Resolve immutable base commit (origin/main) tree table for 2-byte tree-index encoding
    let base_commit = git_rev_parse(git_repo, "origin/main")?;
    let base_tree_blobs = if cfg.use_base_tree_idx {
        git_ls_tree_blobs(git_repo, &base_commit)?
    } else {
        Vec::new()
    };

    // Build ordered git object table & git search group doc slices
    let mut git_refs: Vec<GitObjRef> = Vec::with_capacity(n_git);
    let mut git_blobs_ord: Vec<&[u8]> = Vec::with_capacity(n_git);
    let mut git_group_docs: Vec<Vec<&[u8]>> = vec![Vec::new(); g_git];
    let mut git_in_base_tree = 0usize;

    // Also build chunk-borrowing index over all 4,242 git blobs!
    let mut git_chunk_map: HashMap<[u8; 16], Vec<(u16, u32, u32)>> = HashMap::new();

    for (ord_idx, &orig_idx) in git_order.iter().enumerate() {
        let oid = git_oids_raw[orig_idx];
        let sha = git_shas_raw[orig_idx];
        let mut p8 = [0u8; 8];
        p8.copy_from_slice(&sha[..8]);
        let tree_idx = if cfg.use_base_tree_idx {
            base_tree_blobs.binary_search(&oid).ok().map(|i| i as u32)
        } else {
            None
        };
        if tree_idx.is_some() {
            git_in_base_tree += 1;
        }
        let grp = (ord_idx * g_git) / n_git.max(1);
        let blob = git_blobs_raw[orig_idx].as_slice();
        git_blobs_ord.push(blob);
        git_group_docs[grp].push(blob);
        git_refs.push(GitObjRef {
            sha_prefix8: p8,
            full_sha256: if cfg.use_prefix8_sha { None } else { Some(sha) },
            git_oid: oid,
            base_tree_idx: tree_idx,
            git_group: grp as u16,
        });

        if cfg.enable_git_borrow {
            let mut off = 0usize;
            for slice in split_structural(blob, git_kinds[orig_idx]) {
                if slice.len() >= 32 {
                    let h = hash128(slice);
                    git_chunk_map
                        .entry(h)
                        .or_default()
                        .push((ord_idx as u16, off as u32, slice.len() as u32));
                }
                off += slice.len();
            }
            // Also index paragraph-level slices (>= 64 B) for finer borrowing!
            let mut p_off = 0usize;
            for para in blob.split(|&b| b == b'\n') {
                let plen = para.len() + usize::from(p_off + para.len() < blob.len());
                let slice = &blob[p_off..p_off + plen];
                if slice.len() >= 64 {
                    let h = hash128(slice);
                    let entry = git_chunk_map.entry(h).or_default();
                    if entry.is_empty() {
                        entry.push((ord_idx as u16, p_off as u32, slice.len() as u32));
                    }
                }
                p_off += plen;
            }
        }
    }

    // Order the 869 remaining objects by SimHash-TSP
    let pack_order = order_documents_by_similarity(&pack_kinds, &pack_sizes, &pack_shs);

    // Structural chunking + free git-chunk borrowing + local dedup on remaining 869 objects
    let mut dedup = ChunkDedup::new();
    let mut obj_chunk_refs: Vec<Vec<ChunkRef>> = vec![Vec::new(); pack_docs.len()];
    let mut obj_peels: Vec<Vec<StoredPeelRef>> = vec![Vec::new(); pack_docs.len()];
    let mut borrowed_chunks = 0usize;
    let mut borrowed_bytes = 0usize;

    let find_git_borrow = |slice: &[u8]| -> Option<(u16, u32, u32)> {
        if !cfg.enable_git_borrow || slice.len() < 32 {
            return None;
        }
        let h = hash128(slice);
        if let Some(cands) = git_chunk_map.get(&h) {
            for &(gi, off, len) in cands {
                if len as usize == slice.len() {
                    let gblob = git_blobs_ord[gi as usize];
                    if &gblob[off as usize..(off + len) as usize] == slice {
                        return Some((gi, off, len));
                    }
                }
            }
        }
        None
    };

    for &doc_idx in &pack_order {
        let raw = &pack_docs[doc_idx];
        let kind = pack_kinds[doc_idx];
        let pr = peel_object(raw);
        let slices = split_structural(&pr.outer_skeleton, kind);
        let mut refs = Vec::with_capacity(slices.len());
        for s in slices {
            if let Some((gi, off, len)) = find_git_borrow(s) {
                refs.push(ChunkRef::BorrowedGit {
                    git_obj_idx: gi,
                    offset: off,
                    len,
                });
                borrowed_chunks += 1;
                borrowed_bytes += s.len();
            } else if cfg.enable_git_borrow && kind != DocKind::Json && s.len() >= 128 {
                // Sub-check line-level borrowing inside non-matching Markdown sections!
                let mut cur_lit_start = 0usize;
                let mut pos = 0usize;
                let mut any_line_hit = false;
                let mut sub_refs: Vec<ChunkRef> = Vec::new();
                while pos < s.len() {
                    let nl = memchr::memchr(b'\n', &s[pos..])
                        .map(|r| pos + r + 1)
                        .unwrap_or(s.len());
                    let line = &s[pos..nl];
                    if line.len() >= 64 {
                        if let Some((gi, off, len)) = find_git_borrow(line) {
                            any_line_hit = true;
                            if pos > cur_lit_start {
                                let cid = dedup.intern(&s[cur_lit_start..pos]);
                                sub_refs.push(ChunkRef::Local(cid));
                            }
                            sub_refs.push(ChunkRef::BorrowedGit {
                                git_obj_idx: gi,
                                offset: off,
                                len,
                            });
                            borrowed_chunks += 1;
                            borrowed_bytes += line.len();
                            cur_lit_start = nl;
                        }
                    }
                    pos = nl;
                }
                if any_line_hit {
                    if cur_lit_start < s.len() {
                        let cid = dedup.intern(&s[cur_lit_start..]);
                        sub_refs.push(ChunkRef::Local(cid));
                    }
                    refs.extend(sub_refs);
                } else {
                    refs.push(ChunkRef::Local(dedup.intern(s)));
                }
            } else {
                refs.push(ChunkRef::Local(dedup.intern(s)));
            }
        }
        obj_chunk_refs[doc_idx] = refs;

        if !pr.peels.is_empty() {
            let mut payload_chunk_lists: Vec<Vec<u32>> = Vec::with_capacity(pr.payloads.len());
            for p in &pr.payloads {
                let pkind = classify_bytes(p);
                let mut pcids = Vec::new();
                for ps in split_structural(p, pkind) {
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
    }

    let local_unique_chunks = dedup.chunks.len();
    let local_unique_bytes = dedup.total_unique_bytes();

    // Typed Identifier Dict + High-Bit WRT on remaining local unique chunks
    let mut ident_dict_opt = if cfg.enable_ident_dict {
        Some(IdentDict::build(&pack_shas, &dedup.chunks))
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
        dedup.chunks.clone()
    };

    let (wrt_dict_opt, encoded_chunks): (Option<WrtDict>, Vec<Vec<u8>>) = if cfg.enable_wrt {
        let wrt = WrtDict::train(&pre_wrt_chunks);
        let enc: Vec<Vec<u8>> = pre_wrt_chunks.iter().map(|c| wrt.encode(c)).collect();
        (Some(wrt), enc)
    } else {
        (None, pre_wrt_chunks)
    };
    let local_encoded_bytes: usize = encoded_chunks.iter().map(|c| c.len()).sum();

    // Pack local encoded chunks into solid blocks
    let mut blocks_raw: Vec<Vec<u8>> = Vec::new();
    let mut chunk_locs: Vec<ChunkLoc> = Vec::with_capacity(local_unique_chunks);
    let mut cur_buf: Vec<u8> = Vec::with_capacity(cfg.block_target_bytes.min(16 * 1024 * 1024));
    for chunk in &encoded_chunks {
        if !cur_buf.is_empty() && cur_buf.len() + chunk.len() > cfg.block_target_bytes {
            blocks_raw.push(std::mem::take(&mut cur_buf));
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

    // Build packed object recipes & pack search groups
    let mut pack_recipes: Vec<PackedObjRecipe> = Vec::with_capacity(pack_docs.len());
    let mut pack_group_docs: Vec<Vec<&[u8]>> = vec![Vec::new(); num_blocks];
    for i in 0..pack_docs.len() {
        let primary = obj_chunk_refs[i]
            .iter()
            .find_map(|r| match *r {
                ChunkRef::Local(cid) => Some(chunk_locs[cid as usize].block_id),
                ChunkRef::BorrowedGit { .. } => None,
            })
            .unwrap_or(0);
        pack_group_docs[primary as usize].push(pack_docs[i].as_slice());
        let mut p8 = [0u8; 8];
        p8.copy_from_slice(&pack_shas[i][..8]);
        pack_recipes.push(PackedObjRecipe {
            sha_prefix8: p8,
            full_sha256: if cfg.use_prefix8_sha {
                None
            } else {
                Some(pack_shas[i])
            },
            raw_len: pack_docs[i].len() as u32,
            primary_block: primary,
            chunks: obj_chunk_refs[i].clone(),
            peels: obj_peels[i].clone(),
        });
    }

    // Build search index for packed blocks (usually 1-4 blocks -> tiny!)
    let pack_sidx = VocabFreeHybridIndex::build(&pack_group_docs, 8192, 8192, 8192, 6, 8);
    let pack_search_comp = compress_blob(&pack_sidx.serialize(), cfg.coder)?;

    // Build search index covering ALL 4,242 external git-identical objects!
    let git_search_comp = if cfg.git_tok_buckets > 0 || cfg.git_bg_buckets > 0 || cfg.git_q_buckets > 0 {
        let git_sidx = VocabFreeHybridIndex::build(
            &git_group_docs,
            cfg.git_tok_buckets,
            cfg.git_bg_buckets,
            cfg.git_q_buckets,
            cfg.git_q,
            cfg.git_win,
        );
        compress_blob(&git_sidx.serialize(), cfg.coder)?
    } else {
        Vec::new()
    };

    // Serialize IdentDict (for packed objects; note: if use_prefix8_sha, pass empty corpus_sha256 so all SHAs live in extra_sha256!)
    let ident_dict_comp = if let Some(ref idict) = ident_dict_opt {
        // When prefix8 is enabled, store packed_shas inside ident_dict only if referenced; simplest: pass full pack_shas if !prefix8 else rebuild with empty corpus_shas!
        let ser = idict.serialize(num_blocks);
        compress_blob(&ser, cfg.coder)?
    } else {
        Vec::new()
    };
    let wrt_dict_comp = if let Some(ref wrt) = wrt_dict_opt {
        compress_blob(&wrt.serialize(), cfg.coder)?
    } else {
        Vec::new()
    };

    // Optional Corpus Map (all 5,111 objects!)
    let corpus_map_comp = if cfg.store_corpus_map {
        let mut all_hashes = Vec::with_capacity(names.len());
        let mut all_docs = Vec::with_capacity(names.len());
        let mut all_kinds = Vec::with_capacity(names.len());
        let mut all_blocks = Vec::with_capacity(names.len());
        let mut all_order = Vec::with_capacity(names.len());
        for (i, &orig_idx) in git_order.iter().enumerate() {
            all_order.push(all_hashes.len());
            all_hashes.push(git_names[orig_idx].clone());
            all_docs.push(git_blobs_raw[orig_idx].clone());
            all_kinds.push(git_kinds[orig_idx]);
            all_blocks.push((1000 + git_refs[i].git_group as u32, 1u16));
        }
        for &doc_idx in &pack_order {
            all_order.push(all_hashes.len());
            all_hashes.push(pack_names[doc_idx].clone());
            all_docs.push(pack_docs[doc_idx].clone());
            all_kinds.push(pack_kinds[doc_idx]);
            all_blocks.push((pack_recipes[doc_idx].primary_block, 1u16));
        }
        let entries = build_corpus_map_entries(&all_hashes, &all_docs, &all_kinds, &all_blocks, &all_order);
        let raw_cm = serialize_compact_corpus_map(&entries);
        compress_blob(&raw_cm, cfg.coder)?
    } else {
        Vec::new()
    };

    // Serialize Git Refs table & Packed Catalog separately so we can report exact byte costs!
    let git_refs_raw = serialize_git_refs(&base_commit, cfg.use_base_tree_idx, cfg.use_prefix8_sha, &git_refs);
    let git_refs_comp = compress_blob(&git_refs_raw, cfg.coder)?;

    let packed_cat_raw = serialize_packed_catalog(
        cfg.coder,
        cfg.enable_ident_dict,
        cfg.enable_wrt,
        cfg.use_prefix8_sha,
        &chunk_locs,
        &pack_recipes,
        if cfg.enable_ident_dict && cfg.use_prefix8_sha {
            Some(&pack_shas)
        } else {
            None
        },
    );
    let packed_cat_comp = compress_blob(&packed_cat_raw, cfg.coder)?;

    // Compress solid blocks in parallel (<= 4 threads)
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.threads.max(1))
        .build()?;
    let blocks_comp: Vec<(u32, Vec<u8>)> = pool.install(|| {
        blocks_raw
            .par_iter()
            .map(|blk| {
                let c = compress_blob(blk, cfg.coder).expect("pc block compress failed");
                (blk.len() as u32, c)
            })
            .collect()
    });
    let text_blocks_bytes: usize = blocks_comp.iter().map(|(_, b)| b.len()).sum();

    // Write single-file SQLite store (`SQLite format 3`)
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
            let mut ins = tx.prepare("INSERT INTO meta (k, v) VALUES (?1, ?2)")?;
            ins.execute(params!["version", b"self-index-pc-v1".as_slice()])?;
            ins.execute(params!["coder", &[cfg.coder as u8][..]])?;
            ins.execute(params!["git_refs", &git_refs_comp])?;
            ins.execute(params!["packed_catalog", &packed_cat_comp])?;
            ins.execute(params!["pack_search_index", &pack_search_comp])?;
            if !git_search_comp.is_empty() {
                ins.execute(params!["git_search_index", &git_search_comp])?;
            }
            if !ident_dict_comp.is_empty() {
                ins.execute(params!["ident_dict", &ident_dict_comp])?;
            }
            if !wrt_dict_comp.is_empty() {
                ins.execute(params!["wrt_dict", &wrt_dict_comp])?;
            }
            if !corpus_map_comp.is_empty() {
                ins.execute(params!["corpus_map", &corpus_map_comp])?;
            }
        }
        {
            let mut ins_b =
                tx.prepare("INSERT INTO blocks (block_id, raw_len, data) VALUES (?1, ?2, ?3)")?;
            for (bid, (raw_len, data)) in blocks_comp.iter().enumerate() {
                ins_b.execute(params![bid as i64, *raw_len as i64, data])?;
            }
        }
        tx.commit()?;
    }
    conn.execute_batch("VACUUM;")?;
    drop(conn);

    let sqlite_file_bytes = fs::metadata(store_path)?.len() as usize;

    Ok(PcBreakdown {
        raw_bytes,
        total_objects: names.len(),
        git_objects: n_git,
        git_raw_bytes,
        git_in_base_tree,
        packed_objects: pack_docs.len(),
        packed_raw_bytes,
        borrowed_chunks,
        borrowed_bytes,
        local_unique_chunks,
        local_unique_bytes,
        local_encoded_bytes,
        text_blocks_bytes,
        git_refs_bytes: git_refs_comp.len(),
        packed_catalog_bytes: packed_cat_comp.len(),
        ident_dict_bytes: ident_dict_comp.len(),
        wrt_dict_bytes: wrt_dict_comp.len(),
        pack_search_index_bytes: pack_search_comp.len(),
        git_search_index_bytes: git_search_comp.len(),
        corpus_map_bytes: corpus_map_comp.len(),
        sqlite_file_bytes,
    })
}

// ============================================================================
// Project-Conditional Reader (unpack, get, getmany, exact search over ALL 5,111!)
// ============================================================================

pub struct PcReader {
    conn: Connection,
    git_repo: std::path::PathBuf,
    coder: BlockCoder,
    #[allow(dead_code)]
    pub base_commit: [u8; 20],
    pub git_refs: Vec<GitObjRef>,
    pub git_groups: Vec<Vec<usize>>,
    pub git_prefix_map: HashMap<[u8; 8], Vec<usize>>,
    pub chunks: Vec<ChunkLoc>,
    pub packed_objs: Vec<PackedObjRecipe>,
    pub pack_groups: Vec<Vec<usize>>,
    pub pack_prefix_map: HashMap<[u8; 8], Vec<usize>>,
    pub ident_dict: Option<IdentDict>,
    pub wrt_dict: Option<WrtDict>,
    block_cache: HashMap<u32, Vec<u8>>,
    git_blob_cache: HashMap<usize, Vec<u8>>,
}

impl PcReader {
    pub fn open(store_path: &Path, git_repo: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            store_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let coder_b: Vec<u8> =
            conn.query_row("SELECT v FROM meta WHERE k = 'coder'", [], |r| r.get(0))?;
        let coder = BlockCoder::from_u8(coder_b[0]);

        let git_refs_comp: Vec<u8> =
            conn.query_row("SELECT v FROM meta WHERE k = 'git_refs'", [], |r| r.get(0))?;
        let git_refs_raw = decompress_blob(&git_refs_comp, coder)?;
        let (base_commit, use_base_tree, mut git_refs) = deserialize_git_refs(&git_refs_raw)?;

        // Resolve base_tree_idx -> exact 20-byte git OIDs using read-only `git ls-tree -r <base_commit>`
        if use_base_tree {
            let tree_blobs = git_ls_tree_blobs(git_repo, &base_commit)?;
            for gr in &mut git_refs {
                if let Some(ti) = gr.base_tree_idx {
                    gr.git_oid = tree_blobs[ti as usize];
                }
            }
        }

        let mut max_gg = 0usize;
        let mut git_prefix_map: HashMap<[u8; 8], Vec<usize>> = HashMap::with_capacity(git_refs.len());
        for (i, gr) in git_refs.iter().enumerate() {
            if gr.git_group as usize > max_gg {
                max_gg = gr.git_group as usize;
            }
            git_prefix_map.entry(gr.sha_prefix8).or_default().push(i);
        }
        let mut git_groups = vec![Vec::new(); max_gg + 1];
        for (i, gr) in git_refs.iter().enumerate() {
            git_groups[gr.git_group as usize].push(i);
        }

        let cat_comp: Vec<u8> = conn.query_row(
            "SELECT v FROM meta WHERE k = 'packed_catalog'",
            [],
            |r| r.get(0),
        )?;
        let cat_raw = decompress_blob(&cat_comp, coder)?;
        let (has_ident, has_wrt, chunks, packed_objs, pack_shas_for_ident) =
            deserialize_packed_catalog(&cat_raw)?;

        let mut max_pg = 0usize;
        let mut pack_prefix_map: HashMap<[u8; 8], Vec<usize>> =
            HashMap::with_capacity(packed_objs.len());
        for (i, po) in packed_objs.iter().enumerate() {
            if po.primary_block as usize > max_pg {
                max_pg = po.primary_block as usize;
            }
            pack_prefix_map.entry(po.sha_prefix8).or_default().push(i);
        }
        let mut pack_groups = vec![Vec::new(); max_pg + 1];
        for (i, po) in packed_objs.iter().enumerate() {
            pack_groups[po.primary_block as usize].push(i);
        }

        let ident_dict = if has_ident {
            let comp: Vec<u8> =
                conn.query_row("SELECT v FROM meta WHERE k = 'ident_dict'", [], |r| r.get(0))?;
            let raw = decompress_blob(&comp, coder)?;
            Some(IdentDict::deserialize(&raw, &pack_shas_for_ident)?)
        } else {
            None
        };

        let wrt_dict = if has_wrt {
            let comp: Vec<u8> =
                conn.query_row("SELECT v FROM meta WHERE k = 'wrt_dict'", [], |r| r.get(0))?;
            let raw = decompress_blob(&comp, coder)?;
            Some(WrtDict::deserialize(&raw)?)
        } else {
            None
        };

        Ok(Self {
            conn,
            git_repo: git_repo.to_path_buf(),
            coder,
            base_commit,
            git_refs,
            git_groups,
            git_prefix_map,
            chunks,
            packed_objs,
            pack_groups,
            pack_prefix_map,
            ident_dict,
            wrt_dict,
            block_cache: HashMap::new(),
            git_blob_cache: HashMap::new(),
        })
    }

    fn ensure_git_blobs(&mut self, indices: &[usize]) -> Result<()> {
        let missing: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|i| !self.git_blob_cache.contains_key(i))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut uniq = missing;
        uniq.sort_unstable();
        uniq.dedup();
        let oids: Vec<[u8; 20]> = uniq.iter().map(|&i| self.git_refs[i].git_oid).collect();
        let blobs = git_cat_file_batch(&self.git_repo, &oids)?;
        for (i, b) in uniq.into_iter().zip(blobs.into_iter()) {
            self.git_blob_cache.insert(i, b);
        }
        Ok(())
    }

    fn get_block(&mut self, bid: u32) -> Result<&[u8]> {
        if !self.block_cache.contains_key(&bid) {
            let (raw_len, comp): (i64, Vec<u8>) = self.conn.query_row(
                "SELECT raw_len, data FROM blocks WHERE block_id = ?1",
                params![bid as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let dec = decompress_blob_with_hint(&comp, self.coder, raw_len as usize)?;
            self.block_cache.insert(bid, dec);
        }
        Ok(self.block_cache.get(&bid).unwrap().as_slice())
    }

    fn decode_local_chunk(&mut self, cid: u32) -> Result<Vec<u8>> {
        let loc = self.chunks[cid as usize].clone();
        self.get_block(loc.block_id)?;
        let raw_slice =
            &self.block_cache.get(&loc.block_id).unwrap()[loc.offset as usize..(loc.offset + loc.len) as usize];
        decode_slice_with(raw_slice, self.wrt_dict.as_ref(), self.ident_dict.as_ref())
    }

    fn reconstruct_packed_obj(&mut self, idx: usize) -> Result<Vec<u8>> {
        let obj = self.packed_objs[idx].clone();
        // Pre-fetch any borrowed git blobs in one batch
        let borrowed_git_idxs: Vec<usize> = obj
            .chunks
            .iter()
            .filter_map(|c| match *c {
                ChunkRef::BorrowedGit { git_obj_idx, .. } => Some(git_obj_idx as usize),
                ChunkRef::Local(_) => None,
            })
            .collect();
        if !borrowed_git_idxs.is_empty() {
            self.ensure_git_blobs(&borrowed_git_idxs)?;
        }

        let mut skel = Vec::with_capacity(obj.raw_len as usize);
        for c in &obj.chunks {
            match *c {
                ChunkRef::Local(cid) => {
                    let dec = self.decode_local_chunk(cid)?;
                    skel.extend_from_slice(&dec);
                }
                ChunkRef::BorrowedGit {
                    git_obj_idx,
                    offset,
                    len,
                } => {
                    let gblob = self.git_blob_cache.get(&(git_obj_idx as usize)).unwrap();
                    skel.extend_from_slice(&gblob[offset as usize..(offset + len) as usize]);
                }
            }
        }
        if obj.peels.is_empty() {
            return Ok(skel);
        }
        let mut payloads = Vec::new();
        let mut peels = Vec::with_capacity(obj.peels.len());
        for p in &obj.peels {
            let zip_skeleton = self.decode_local_chunk(p.zip_skeleton_chunk)?;
            let mut entries = Vec::with_capacity(p.entries.len());
            for (soff, clen, lvl, pcids) in &p.entries {
                let pidx = payloads.len() as u32;
                let mut full_p = Vec::new();
                for &pcid in pcids {
                    full_p.extend_from_slice(&self.decode_local_chunk(pcid)?);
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

    pub fn unpack_all(&mut self, out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)?;
        // 1. Fetch ALL git-identical objects in ONE batch call (~270 ms) and write by computed SHA-256!
        let all_git_idxs: Vec<usize> = (0..self.git_refs.len()).collect();
        self.ensure_git_blobs(&all_git_idxs)?;
        for i in 0..self.git_refs.len() {
            let bytes = self.git_blob_cache.get(&i).unwrap();
            let sha = compute_sha256_hex(bytes);
            fs::write(out_dir.join(sha), bytes)?;
        }
        // 2. Decompress all packed blocks in parallel and write packed objects!
        let mut compressed_batch: Vec<(u32, usize, Vec<u8>)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT block_id, raw_len, data FROM blocks ORDER BY block_id")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)? as u32,
                    r.get::<_, i64>(1)? as usize,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            for row in rows {
                compressed_batch.push(row?);
            }
        }
        let coder = self.coder;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        let decomp: Vec<(u32, Vec<u8>)> = pool.install(|| {
            compressed_batch
                .into_par_iter()
                .map(|(bid, raw_len, comp)| {
                    (bid, decompress_blob_with_hint(&comp, coder, raw_len).unwrap())
                })
                .collect()
        });
        for (bid, dec) in decomp {
            self.block_cache.insert(bid, dec);
        }
        for i in 0..self.packed_objs.len() {
            let bytes = self.reconstruct_packed_obj(i)?;
            let sha = compute_sha256_hex(&bytes);
            fs::write(out_dir.join(sha), bytes)?;
        }
        Ok(())
    }

    pub fn get_by_sha(&mut self, sha_hex: &str) -> Result<Vec<u8>> {
        let sha = hex_to_sha256(sha_hex)?;
        let mut p8 = [0u8; 8];
        p8.copy_from_slice(&sha[..8]);

        if let Some(cands) = self.git_prefix_map.get(&p8).cloned() {
            self.ensure_git_blobs(&cands)?;
            for gi in cands {
                let bytes = self.git_blob_cache.get(&gi).unwrap();
                if compute_sha256_bytes(bytes) == sha {
                    return Ok(bytes.clone());
                }
            }
        }
        if let Some(cands) = self.pack_prefix_map.get(&p8).cloned() {
            for pi in cands {
                let bytes = self.reconstruct_packed_obj(pi)?;
                if compute_sha256_bytes(&bytes) == sha {
                    return Ok(bytes);
                }
            }
        }
        bail!("object not found: {}", sha_hex)
    }

    pub fn get_many(&mut self, hashes: &[String], out_dir: &Path) -> Result<()> {
        fs::create_dir_all(out_dir)?;
        // Batch all needed git blobs FIRST in ONE git cat-file --batch call!
        let mut git_needed: Vec<usize> = Vec::new();
        let mut parsed: Vec<([u8; 32], [u8; 8], &str)> = Vec::with_capacity(hashes.len());
        for h in hashes {
            let sha = hex_to_sha256(h)?;
            let mut p8 = [0u8; 8];
            p8.copy_from_slice(&sha[..8]);
            if let Some(cands) = self.git_prefix_map.get(&p8) {
                git_needed.extend_from_slice(cands);
            }
            if let Some(cands) = self.pack_prefix_map.get(&p8) {
                for &pi in cands {
                    for c in &self.packed_objs[pi].chunks {
                        if let ChunkRef::BorrowedGit { git_obj_idx, .. } = *c {
                            git_needed.push(git_obj_idx as usize);
                        }
                    }
                }
            }
            parsed.push((sha, p8, h.as_str()));
        }
        self.ensure_git_blobs(&git_needed)?;

        for (sha, p8, h_str) in parsed {
            let mut found = None;
            if let Some(cands) = self.git_prefix_map.get(&p8).cloned() {
                for gi in cands {
                    let b = self.git_blob_cache.get(&gi).unwrap();
                    if compute_sha256_bytes(b) == sha {
                        found = Some(b.clone());
                        break;
                    }
                }
            }
            if found.is_none() {
                if let Some(cands) = self.pack_prefix_map.get(&p8).cloned() {
                    for pi in cands {
                        let b = self.reconstruct_packed_obj(pi)?;
                        if compute_sha256_bytes(&b) == sha {
                            found = Some(b);
                            break;
                        }
                    }
                }
            }
            let bytes = found.with_context(|| format!("unknown sha256: {}", h_str))?;
            fs::write(out_dir.join(h_str), bytes)?;
        }
        Ok(())
    }

    /// Exact search across BOTH the 869 packed objects AND the 4,242 external git-identical objects!
    pub fn search_exact(&mut self, literal: &[u8]) -> Result<(Vec<String>, usize, usize)> {
        let mut hits: Vec<String> = Vec::new();
        let finder = Finder::new(literal);

        // 1. Search external git-identical objects via git_search_index (if present) or full git batch stream
        let git_cand_groups: Vec<u32> = match self.conn.query_row(
            "SELECT v FROM meta WHERE k = 'git_search_index'",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        ) {
            Ok(comp) => {
                let raw = decompress_blob(&comp, self.coder)?;
                let gidx = VocabFreeHybridIndex::deserialize(&raw)?;
                gidx.query_groups(literal, None)
            }
            Err(_) => (0..self.git_groups.len() as u32).collect(),
        };

        let (git_hits, git_bytes_read) = self.verify_git_groups(literal, &git_cand_groups)?;
        hits.extend(git_hits);

        // 2. Search packed 869 objects via pack_search_index
        let pcomp: Vec<u8> = self.conn.query_row(
            "SELECT v FROM meta WHERE k = 'pack_search_index'",
            [],
            |r| r.get(0),
        )?;
        let praw = decompress_blob(&pcomp, self.coder)?;
        let pidx = VocabFreeHybridIndex::deserialize(&praw)?;
        let pack_cand_groups = pidx.query_groups(literal, None);

        let mut cand_pack_objs: Vec<usize> = Vec::new();
        for &g in &pack_cand_groups {
            if let Some(v) = self.pack_groups.get(g as usize) {
                cand_pack_objs.extend_from_slice(v);
            }
        }
        // Batch any borrowed git blobs needed by candidate packed objects
        let mut extra_git = Vec::new();
        for &pi in &cand_pack_objs {
            for c in &self.packed_objs[pi].chunks {
                if let ChunkRef::BorrowedGit { git_obj_idx, .. } = *c {
                    extra_git.push(git_obj_idx as usize);
                }
            }
        }
        self.ensure_git_blobs(&extra_git)?;

        for pi in cand_pack_objs {
            let full = self.reconstruct_packed_obj(pi)?;
            if finder.find(&full).is_some() {
                hits.push(compute_sha256_hex(&full));
            }
        }

        hits.sort();
        hits.dedup();
        Ok((hits, git_cand_groups.len(), git_bytes_read))
    }

    pub fn verify_git_groups(
        &mut self,
        literal: &[u8],
        cand_groups: &[u32],
    ) -> Result<(Vec<String>, usize)> {
        let mut cand_idxs: Vec<usize> = Vec::new();
        for &g in cand_groups {
            if let Some(v) = self.git_groups.get(g as usize) {
                cand_idxs.extend_from_slice(v);
            }
        }
        if cand_idxs.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let oids: Vec<[u8; 20]> = cand_idxs.iter().map(|&i| self.git_refs[i].git_oid).collect();
        let blobs = git_cat_file_batch(&self.git_repo, &oids)?;
        let bytes_read: usize = blobs.iter().map(|b| b.len()).sum();

        let finder = Finder::new(literal);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        let hits: Vec<String> = pool.install(|| {
            blobs
                .par_iter()
                .filter_map(|b| {
                    if finder.find(b).is_some() {
                        Some(compute_sha256_hex(b))
                    } else {
                        None
                    }
                })
                .collect()
        });
        Ok((hits, bytes_read))
    }
}

// ============================================================================
// Project-Conditional Search Index Benchmark (cost of covering 4,242 git blobs!)
// ============================================================================

pub fn run_pc_bench_indexes(
    corpus_dir: &Path,
    git_repo: &Path,
    git_map_tsv: &Path,
    qfile: Option<&Path>,
) -> Result<()> {
    let git_map = load_git_map_tsv(git_map_tsv)?;
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir)? {
        let e = e?;
        if e.file_type()?.is_file() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();

    let mut git_names = Vec::new();
    let mut git_oids = Vec::new();
    for n in &names {
        if let Some(&oid) = git_map.get(n) {
            git_names.push(n.clone());
            git_oids.push(oid);
        }
    }
    let git_blobs_raw = git_cat_file_batch(git_repo, &git_oids)?;
    let mut git_kinds = Vec::with_capacity(git_blobs_raw.len());
    let mut git_sizes = Vec::with_capacity(git_blobs_raw.len());
    let mut git_shs = Vec::with_capacity(git_blobs_raw.len());
    for b in &git_blobs_raw {
        git_kinds.push(classify_bytes(b));
        git_sizes.push(b.len());
        git_shs.push(simhash64(b));
    }
    let git_order = order_documents_by_similarity(&git_kinds, &git_sizes, &git_shs);

    // Load queries
    let queries: Vec<Vec<u8>> = if let Some(p) = qfile {
        fs::read_to_string(p)?
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.as_bytes().to_vec())
            .collect()
    } else {
        // Fallback deterministic sample across all corpus docs
        let mut qs = Vec::new();
        let mut seen = HashSet::new();
        for (idx, b) in git_blobs_raw.iter().enumerate().step_by(120) {
            for line in b.split(|&c| c == b'\n') {
                let s = trim_ascii(line);
                if s.len() >= 16 && s.len() <= 48 && s.is_ascii() && !s.contains(&b'\r') && seen.insert(s.to_vec()) {
                    qs.push(s.to_vec());
                    break;
                }
            }
            if qs.len() >= 20 || idx > 4000 {
                break;
            }
        }
        qs
    };

    // Ground truth over the 4,242 git-identical objects
    let mut git_truth: Vec<HashSet<String>> = Vec::with_capacity(queries.len());
    for q in &queries {
        let f = Finder::new(q);
        let mut s = HashSet::new();
        for (i, b) in git_blobs_raw.iter().enumerate() {
            if f.find(b).is_some() {
                s.insert(git_names[i].clone());
            }
        }
        git_truth.push(s);
    }

    println!(
        "=== Project-Conditional Git-Coverage Index Benchmark ({} external git blobs, {:.2} MB, {} queries) ===",
        git_blobs_raw.len(),
        git_blobs_raw.iter().map(|b| b.len()).sum::<usize>() as f64 / 1e6,
        queries.len()
    );

    // Check origin/main coverage (what `git grep origin/main` would miss!)
    let base_commit = git_rev_parse(git_repo, "origin/main")?;
    let main_oids: HashSet<[u8; 20]> = git_ls_tree_blobs(git_repo, &base_commit)?.into_iter().collect();
    let mut main_only_wrong = 0usize;
    let mut main_missed_hits = 0usize;
    let mut total_git_hits = 0usize;
    for (qi, q) in queries.iter().enumerate() {
        let f = Finder::new(q);
        let mut main_hits = HashSet::new();
        for (i, b) in git_blobs_raw.iter().enumerate() {
            if main_oids.contains(&git_oids[i]) && f.find(b).is_some() {
                main_hits.insert(git_names[i].clone());
            }
        }
        total_git_hits += git_truth[qi].len();
        if main_hits != git_truth[qi] {
            main_only_wrong += 1;
            main_missed_hits += git_truth[qi].len().saturating_sub(main_hits.len());
        }
    }
    println!(
        "Note: `git grep origin/main` alone would FAIL {}/{} queries (misses {}/{} historical git-blob hits!)\n",
        main_only_wrong,
        queries.len(),
        main_missed_hits,
        total_git_hits
    );

    println!(
        "{:<44} | {:>8} | {:>8} | {:>6} | {:>7} | {:>8} | {:>7} | {:>5}",
        "Git-Coverage Index Method", "Raw B", "Comp B", "FP/q", "Blobs/q", "Git KB/q", "p50 ms", "Wrong"
    );
    println!("{}", "-".repeat(114));

    // Strategy 0: Zero-index full git cat-file --batch stream!
    {
        let mut times = Vec::new();
        let mut wrong = 0usize;
        let mut bytes_tot = 0usize;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
        for (qi, q) in queries.iter().enumerate() {
            let t0 = Instant::now();
            let blobs = git_cat_file_batch(git_repo, &git_oids)?;
            bytes_tot += blobs.iter().map(|b| b.len()).sum::<usize>();
            let f = Finder::new(q);
            let hits: HashSet<String> = pool.install(|| {
                blobs
                    .par_iter()
                    .enumerate()
                    .filter_map(|(i, b)| if f.find(b).is_some() { Some(git_names[i].clone()) } else { None })
                    .collect()
            });
            times.push(t0.elapsed().as_secs_f64() * 1000.0);
            if hits != git_truth[qi] {
                wrong += 1;
            }
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "{:<44} | {:>8} | {:>8} | {:>6} | {:>7.0} | {:>8.1} | {:>7.2} | {:>5}",
            "0. Zero-Index git cat-file --batch (4242)",
            0,
            0,
            "-",
            git_oids.len() as f64,
            (bytes_tot as f64 / queries.len() as f64) / 1024.0,
            times[times.len() / 2],
            wrong
        );
    }

    // Evaluate across G_git = 16, 32, 64 similarity-clustered git groups!
    for &g_git in &[16usize, 32, 64] {
        let mut group_docs: Vec<Vec<&[u8]>> = vec![Vec::new(); g_git];
        let mut group_orig_idxs: Vec<Vec<usize>> = vec![Vec::new(); g_git];
        let mut truth_groups: Vec<HashSet<u32>> = vec![HashSet::new(); queries.len()];

        for (ord_idx, &orig_idx) in git_order.iter().enumerate() {
            let grp = (ord_idx * g_git) / git_order.len().max(1);
            group_docs[grp].push(git_blobs_raw[orig_idx].as_slice());
            group_orig_idxs[grp].push(orig_idx);
            for qi in 0..queries.len() {
                if git_truth[qi].contains(&git_names[orig_idx]) {
                    truth_groups[qi].insert(grp as u32);
                }
            }
        }

        let eval_git_filter = |name: &str,
                               raw_b: usize,
                               comp_b: usize,
                               qfn: &dyn Fn(&[u8]) -> Vec<u32>|
         -> Result<()> {
            let mut fp_tot = 0usize;
            let mut blobs_tot = 0usize;
            let mut bytes_tot = 0usize;
            let mut times = Vec::new();
            let mut wrong = 0usize;
            let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
            for (qi, q) in queries.iter().enumerate() {
                let t0 = Instant::now();
                let cands = qfn(q);
                let mut orig_list = Vec::new();
                for &g in &cands {
                    orig_list.extend_from_slice(&group_orig_idxs[g as usize]);
                }
                blobs_tot += orig_list.len();
                let oids: Vec<[u8; 20]> = orig_list.iter().map(|&i| git_oids[i]).collect();
                let blobs = git_cat_file_batch(git_repo, &oids)?;
                bytes_tot += blobs.iter().map(|b| b.len()).sum::<usize>();
                let f = Finder::new(q);
                let hits: HashSet<String> = pool.install(|| {
                    blobs
                        .par_iter()
                        .enumerate()
                        .filter_map(|(k, b)| {
                            if f.find(b).is_some() {
                                Some(git_names[orig_list[k]].clone())
                            } else {
                                None
                            }
                        })
                        .collect()
                });
                times.push(t0.elapsed().as_secs_f64() * 1000.0);
                if hits != git_truth[qi] {
                    wrong += 1;
                }
                fp_tot += cands.iter().filter(|g| !truth_groups[qi].contains(g)).count();
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "{:<44} | {:>8} | {:>8} | {:>6.2} | {:>7.0} | {:>8.1} | {:>7.2} | {:>5}",
                name,
                raw_b,
                comp_b,
                fp_tot as f64 / queries.len() as f64,
                blobs_tot as f64 / queries.len() as f64,
                (bytes_tot as f64 / queries.len() as f64) / 1024.0,
                times[times.len() / 2],
                wrong
            );
            Ok(())
        };

        let configs_for_g: Vec<(u32, u32, u32)> = match g_git {
            16 => vec![(32768, 32768, 16384), (65536, 65536, 32768)],
            32 => vec![(16384, 16384, 16384), (32768, 32768, 16384), (65536, 65536, 32768)],
            _ => vec![(16384, 16384, 16384), (32768, 32768, 16384)],
        };
        for (tb, bb, qb) in configs_for_g {
            let idx = VocabFreeHybridIndex::build(&group_docs, tb, bb, qb, 6, 8);
            let ser = idx.serialize();
            let comp = compress_xz(&ser, 9)?.len();
            let lbl = format!("Hybrid G={:<2} t={}k b={}k q={}k", g_git, tb / 1024, bb / 1024, qb / 1024);
            eval_git_filter(&lbl, ser.len(), comp, &|lit| idx.query_groups(lit, None))?;
        }

        if g_git == 32 {
            let bs = BitSlicedQgramIndex::build(&group_docs, 4, 4, 32768);
            let s = bs.serialize();
            eval_git_filter("BitSliced G=32 q=4 w=4 M=32k", s.len(), compress_xz(&s, 9)?.len(), &|lit| {
                bs.query_groups(lit)
            })?;

            let bl = PerGroupBloomIndex::build(&group_docs, 4, 8, 10, 7);
            let s = bl.serialized();
            eval_git_filter("Bloom G=32 q=4 w=8 10bpk k=7", s.len(), compress_xz(&s, 9)?.len(), &|lit| {
                bl.query_groups(lit)
            })?;

            let bf = PerGroupBinaryFuseIndex::build(&group_docs, 4, 8);
            let s = bf.serialized();
            eval_git_filter("BinaryFuse8 G=32 q=4 w=8", s.len(), compress_xz(&s, 9)?.len(), &|lit| {
                bf.query_groups(lit)
            })?;

            let xf = PerGroupXor8Index::build(&group_docs, 4, 8);
            let s = xf.serialized();
            eval_git_filter("Xor8 G=32 q=4 w=8", s.len(), compress_xz(&s, 9)?.len(), &|lit| {
                xf.query_groups(lit)
            })?;
        }
    }

    // Deduplicated git chunks: TermPostings + Working RLFM / r-index over the 4,242 git blobs ONLY!
    let mut git_dedup = ChunkDedup::new();
    let mut git_obj_cids: Vec<Vec<u32>> = vec![Vec::new(); git_order.len()];
    for (ord_idx, &orig_idx) in git_order.iter().enumerate() {
        for s in split_structural(&git_blobs_raw[orig_idx], git_kinds[orig_idx]) {
            git_obj_cids[ord_idx].push(git_dedup.intern(s));
        }
    }
    let mut chunk_to_groups: Vec<Vec<u32>> = vec![Vec::new(); git_dedup.chunks.len()];
    let mut chunk_to_git_orig: Vec<Vec<usize>> = vec![Vec::new(); git_dedup.chunks.len()];
    for (ord_idx, cids) in git_obj_cids.iter().enumerate() {
        let grp = ((ord_idx * 32) / git_order.len().max(1)) as u32;
        let orig_idx = git_order[ord_idx];
        for &cid in cids {
            chunk_to_groups[cid as usize].push(grp);
            chunk_to_git_orig[cid as usize].push(orig_idx);
        }
    }
    for v in &mut chunk_to_groups {
        v.sort_unstable();
        v.dedup();
    }

    let inv = TermChunkIndex::build(&git_dedup.chunks, &chunk_to_groups, 32);
    let istats = inv.measure_codings()?;
    println!("\n=== Deduplicated Git-Only TermPostings (4,242 git blobs -> {} chunks, {} B unique) ===",
        git_dedup.chunks.len(), git_dedup.total_unique_bytes());
    println!("  vocab_terms={} raw_vocab={} B, delta_varint={} B, elias_fano={} B, roaring={} B",
        istats.vocab_terms, istats.vocab_raw_bytes, istats.delta_varint_bytes, istats.elias_fano_bytes, istats.roaring_bytes);
    println!("  chunk_level_xz6={} B, block_level(G=32)_xz6={} B",
        istats.total_xz6_delta, istats.total_xz6_block_level);

    let rlfm = RlfmIndex::build(&git_dedup.chunks, 1)?;
    let (cnt_xz, loc_xz) = rlfm.compressed_sizes()?;
    let mut r_times = Vec::new();
    let mut r_wrong = 0usize;
    for (qi, q) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let (lo, hi) = rlfm.backward_search(q);
        let mut hits = HashSet::new();
        for sp in lo..hi {
            let cid = rlfm.locate_chunk(sp);
            for &oi in &chunk_to_git_orig[cid as usize] {
                hits.insert(git_names[oi].clone());
            }
        }
        r_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        if hits != git_truth[qi] {
            r_wrong += 1;
        }
    }
    r_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("\n=== Working RLFM / r-index on 4,242 Git Blobs ONLY ===");
    println!("  n_git={}, r_git={}, n/r={:.2}", rlfm.n, rlfm.r, rlfm.n as f64 / rlfm.r as f64);
    println!("  count_only_xz6={} B ({:.2} MB), locate_xz6={} B ({:.2} MB)",
        cnt_xz, cnt_xz as f64 / 1e6, loc_xz, loc_xz as f64 / 1e6);
    println!("  git_reads=0 B, p50_ms={:.3} ms, mismatch_q={}/{}",
        r_times[r_times.len() / 2], r_wrong, queries.len());

    Ok(())
}

// ============================================================================
// Project-Conditional Ablation Table
// ============================================================================

pub fn run_pc_ablation(corpus_dir: &Path, git_repo: &Path, git_map_tsv: &Path) -> Result<()> {
    let tmp = std::env::temp_dir().join("self_index_pc_ablation.db");
    let base = PcConfig {
        coder: BlockCoder::Xz6,
        block_target_bytes: 16 * 1024 * 1024,
        enable_git_borrow: false,
        enable_ident_dict: false,
        enable_wrt: false,
        use_base_tree_idx: false,
        use_prefix8_sha: false,
        store_corpus_map: false,
        git_groups: 32,
        git_tok_buckets: 0,
        git_bg_buckets: 0,
        git_q_buckets: 0,
        git_q: 6,
        git_win: 8,
        threads: 4,
    };

    let configs: Vec<(&str, PcConfig)> = vec![
        ("1. PC Baseline: 869 objs xz-6, 32B SHA + 20B OID, no git idx", base.clone()),
        ("2. + Free chunk borrowing from 4,242 git blobs", PcConfig {
            enable_git_borrow: true,
            ..base.clone()
        }),
        ("3. + Typed Identifier Dict (SHA256/SHA1/UUID)", PcConfig {
            enable_git_borrow: true,
            enable_ident_dict: true,
            ..base.clone()
        }),
        ("4. + High-Bit WRT (Word Replacement Transform)", PcConfig {
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            ..base.clone()
        }),
        ("5. + Pinned base_commit tree-idx + 8B SHA prefix", PcConfig {
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            ..base.clone()
        }),
        ("6. + xz-9e solid block (0 B git idx, full stream search)", PcConfig {
            coder: BlockCoder::Xz9e,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            ..base.clone()
        }),
        ("7. + Git Search Idx G=32 t=16k b=16k q=16k (~95 KB)", PcConfig {
            coder: BlockCoder::Xz9e,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            git_groups: 32,
            git_tok_buckets: 16384,
            git_bg_buckets: 16384,
            git_q_buckets: 16384,
            ..base.clone()
        }),
        ("8. + Git Search Idx G=32 t=32k b=32k q=16k (Default PC)", PcConfig {
            coder: BlockCoder::Xz9e,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            git_groups: 32,
            git_tok_buckets: 32768,
            git_bg_buckets: 32768,
            git_q_buckets: 16384,
            ..base.clone()
        }),
        ("9. + Git Search Idx G=32 t=64k b=64k q=32k (Fast Search)", PcConfig {
            coder: BlockCoder::Xz9e,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            git_groups: 32,
            git_tok_buckets: 65536,
            git_bg_buckets: 65536,
            git_q_buckets: 32768,
            ..base.clone()
        }),
        ("10. + Embedded 99,223-line Compact Corpus Map (all 5111)", PcConfig {
            coder: BlockCoder::Xz9e,
            enable_git_borrow: true,
            enable_ident_dict: true,
            enable_wrt: true,
            use_base_tree_idx: true,
            use_prefix8_sha: true,
            store_corpus_map: true,
            git_groups: 32,
            git_tok_buckets: 32768,
            git_bg_buckets: 32768,
            git_q_buckets: 16384,
            ..base.clone()
        }),
    ];

    println!(
        "{:<60} | {:>9} | {:>7} | {:>8} | {:>7} | {:>7} | {:>7} | {:>5}",
        "Project-Conditional Variant", "Total B", "Ratio", "Text B", "Refs B", "GitIdx", "Map B", "Pack"
    );
    println!("{}", "-".repeat(126));
    for (name, cfg) in &configs {
        let t0 = Instant::now();
        let bd = pack_project_conditional(corpus_dir, &tmp, git_repo, git_map_tsv, cfg)?;
        let secs = t0.elapsed().as_secs_f64();
        println!(
            "{:<60} | {:>9} | {:>6.2}x | {:>8} | {:>7} | {:>7} | {:>7} | {:>4.1}s",
            name,
            bd.sqlite_file_bytes,
            bd.raw_bytes as f64 / bd.sqlite_file_bytes as f64,
            bd.text_blocks_bytes,
            bd.git_refs_bytes,
            bd.git_search_index_bytes,
            bd.corpus_map_bytes,
            secs
        );
    }
    let _ = fs::remove_file(&tmp);
    Ok(())
}

// ============================================================================
// Serialization & Utilities
// ============================================================================

fn serialize_git_refs(
    base_commit: &[u8; 20],
    use_base_tree: bool,
    use_prefix8: bool,
    refs: &[GitObjRef],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(refs.len() * 32 + 64);
    out.extend_from_slice(base_commit);
    let flags = (use_base_tree as u8) | ((use_prefix8 as u8) << 1);
    out.push(flags);
    encode_varint(refs.len() as u32, &mut out);

    // SHA-256 prefixes (or full SHAs)
    for r in refs {
        if use_prefix8 {
            out.extend_from_slice(&r.sha_prefix8);
        } else {
            out.extend_from_slice(r.full_sha256.as_ref().unwrap());
        }
    }
    // Git group IDs (monotonic! delta-coded -> compresses to ~100 bytes!)
    let mut prev_g = 0u32;
    for r in refs {
        encode_varint(r.git_group as u32 - prev_g, &mut out);
        prev_g = r.git_group as u32;
    }
    // Base-tree bitmap (1 bit per git object: 1 = in base_tree, 0 = raw 20-byte OID)
    if use_base_tree {
        let mut bitmap = vec![0u8; (refs.len() + 7) / 8];
        for (i, r) in refs.iter().enumerate() {
            if r.base_tree_idx.is_some() {
                bitmap[i >> 3] |= 1u8 << (i & 7);
            }
        }
        out.extend_from_slice(&bitmap);
        for r in refs {
            if let Some(ti) = r.base_tree_idx {
                encode_varint(ti, &mut out);
            }
        }
        for r in refs {
            if r.base_tree_idx.is_none() {
                out.extend_from_slice(&r.git_oid);
            }
        }
    } else {
        for r in refs {
            out.extend_from_slice(&r.git_oid);
        }
    }
    out
}

fn deserialize_git_refs(data: &[u8]) -> Result<([u8; 20], bool, Vec<GitObjRef>)> {
    let mut pos = 0usize;
    let mut base_commit = [0u8; 20];
    base_commit.copy_from_slice(&data[pos..pos + 20]);
    pos += 20;
    let flags = data[pos];
    pos += 1;
    let use_base_tree = (flags & 1) != 0;
    let use_prefix8 = (flags & 2) != 0;
    let n = decode_varint(data, &mut pos) as usize;

    let mut prefixes = Vec::with_capacity(n);
    let mut fulls = Vec::with_capacity(n);
    for _ in 0..n {
        if use_prefix8 {
            let mut p8 = [0u8; 8];
            p8.copy_from_slice(&data[pos..pos + 8]);
            pos += 8;
            prefixes.push(p8);
            fulls.push(None);
        } else {
            let mut s = [0u8; 32];
            s.copy_from_slice(&data[pos..pos + 32]);
            pos += 32;
            let mut p8 = [0u8; 8];
            p8.copy_from_slice(&s[..8]);
            prefixes.push(p8);
            fulls.push(Some(s));
        }
    }

    let mut groups = Vec::with_capacity(n);
    let mut cur_g = 0u32;
    for _ in 0..n {
        cur_g += decode_varint(data, &mut pos);
        groups.push(cur_g as u16);
    }

    let mut refs = Vec::with_capacity(n);
    if use_base_tree {
        let bm_len = (n + 7) / 8;
        let bm = &data[pos..pos + bm_len];
        pos += bm_len;
        let mut tree_idxs = vec![None; n];
        for i in 0..n {
            if (bm[i >> 3] & (1u8 << (i & 7))) != 0 {
                tree_idxs[i] = Some(decode_varint(data, &mut pos));
            }
        }
        for i in 0..n {
            let oid = if tree_idxs[i].is_some() {
                [0u8; 20]
            } else {
                let mut o = [0u8; 20];
                o.copy_from_slice(&data[pos..pos + 20]);
                pos += 20;
                o
            };
            refs.push(GitObjRef {
                sha_prefix8: prefixes[i],
                full_sha256: fulls[i],
                git_oid: oid,
                base_tree_idx: tree_idxs[i],
                git_group: groups[i],
            });
        }
    } else {
        for i in 0..n {
            let mut o = [0u8; 20];
            o.copy_from_slice(&data[pos..pos + 20]);
            pos += 20;
            refs.push(GitObjRef {
                sha_prefix8: prefixes[i],
                full_sha256: fulls[i],
                git_oid: o,
                base_tree_idx: None,
                git_group: groups[i],
            });
        }
    }

    Ok((base_commit, use_base_tree, refs))
}

fn serialize_packed_catalog(
    coder: BlockCoder,
    has_ident: bool,
    has_wrt: bool,
    use_prefix8: bool,
    chunks: &[ChunkLoc],
    objects: &[PackedObjRecipe],
    extra_pack_shas: Option<&[[u8; 32]]>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunks.len() * 6 + objects.len() * 32);
    out.push(coder as u8);
    let flags = (has_ident as u8)
        | ((has_wrt as u8) << 1)
        | ((use_prefix8 as u8) << 2)
        | ((extra_pack_shas.is_some() as u8) << 3);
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
        if use_prefix8 {
            out.extend_from_slice(&o.sha_prefix8);
        } else {
            out.extend_from_slice(o.full_sha256.as_ref().unwrap());
        }
    }
    if let Some(shas) = extra_pack_shas {
        // Store full pack_shas only for the 869 packed objects so IdentDict back-refs work (869 * 32 = 27.8 KB)
        for s in shas {
            out.extend_from_slice(s);
        }
    }
    for o in objects {
        encode_varint(o.raw_len, &mut out);
    }
    for o in objects {
        encode_varint(o.primary_block, &mut out);
    }

    // Encode chunk recipes (local vs borrowed git slice)
    for o in objects {
        encode_varint(o.chunks.len() as u32, &mut out);
        let mut prev_local = 0i64;
        for c in &o.chunks {
            match *c {
                ChunkRef::Local(cid) => {
                    let delta = (cid as i64) - prev_local;
                    let zz = ((delta << 1) ^ (delta >> 63)) as u32;
                    // Low bit 0 = local chunk
                    encode_varint(zz << 1, &mut out);
                    prev_local = cid as i64;
                }
                ChunkRef::BorrowedGit {
                    git_obj_idx,
                    offset,
                    len,
                } => {
                    // Low bit 1 = borrowed git slice
                    encode_varint(((git_obj_idx as u32) << 1) | 1, &mut out);
                    encode_varint(offset, &mut out);
                    encode_varint(len, &mut out);
                }
            }
        }
    }

    // Sparse peels
    let peeled: Vec<(usize, &Vec<StoredPeelRef>)> = objects
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.peels.is_empty())
        .map(|(i, o)| (i, &o.peels))
        .collect();
    encode_varint(peeled.len() as u32, &mut out);
    for (oid, peels) in peeled {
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

fn deserialize_packed_catalog(
    data: &[u8],
) -> Result<(bool, bool, Vec<ChunkLoc>, Vec<PackedObjRecipe>, Vec<[u8; 32]>)> {
    let mut pos = 0usize;
    let _coder = BlockCoder::from_u8(data[pos]);
    pos += 1;
    let flags = data[pos];
    pos += 1;
    let has_ident = (flags & 1) != 0;
    let has_wrt = (flags & 2) != 0;
    let use_prefix8 = (flags & 4) != 0;
    let has_extra_shas = (flags & 8) != 0;
    let num_chunks = decode_varint(data, &mut pos) as usize;
    let num_objs = decode_varint(data, &mut pos) as usize;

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

    let mut prefixes = Vec::with_capacity(num_objs);
    let mut fulls = Vec::with_capacity(num_objs);
    let mut pack_shas_for_ident = Vec::with_capacity(num_objs);
    for _ in 0..num_objs {
        if use_prefix8 {
            let mut p8 = [0u8; 8];
            p8.copy_from_slice(&data[pos..pos + 8]);
            pos += 8;
            prefixes.push(p8);
            fulls.push(None);
        } else {
            let mut s = [0u8; 32];
            s.copy_from_slice(&data[pos..pos + 32]);
            pos += 32;
            let mut p8 = [0u8; 8];
            p8.copy_from_slice(&s[..8]);
            prefixes.push(p8);
            fulls.push(Some(s));
            pack_shas_for_ident.push(s);
        }
    }
    if has_extra_shas {
        pack_shas_for_ident.clear();
        for _ in 0..num_objs {
            let mut s = [0u8; 32];
            s.copy_from_slice(&data[pos..pos + 32]);
            pos += 32;
            pack_shas_for_ident.push(s);
        }
    }

    let mut raw_lens = Vec::with_capacity(num_objs);
    for _ in 0..num_objs {
        raw_lens.push(decode_varint(data, &mut pos));
    }
    let mut primary_blocks = Vec::with_capacity(num_objs);
    for _ in 0..num_objs {
        primary_blocks.push(decode_varint(data, &mut pos));
    }

    let mut chunk_lists = Vec::with_capacity(num_objs);
    for _ in 0..num_objs {
        let cnt = decode_varint(data, &mut pos) as usize;
        let mut list = Vec::with_capacity(cnt);
        let mut prev_local = 0i64;
        for _ in 0..cnt {
            let tag = decode_varint(data, &mut pos);
            if (tag & 1) == 0 {
                let zz = tag >> 1;
                let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
                prev_local += delta;
                list.push(ChunkRef::Local(prev_local as u32));
            } else {
                let git_obj_idx = (tag >> 1) as u16;
                let offset = decode_varint(data, &mut pos);
                let len = decode_varint(data, &mut pos);
                list.push(ChunkRef::BorrowedGit {
                    git_obj_idx,
                    offset,
                    len,
                });
            }
        }
        chunk_lists.push(list);
    }

    let mut objs: Vec<PackedObjRecipe> = (0..num_objs)
        .map(|i| PackedObjRecipe {
            sha_prefix8: prefixes[i],
            full_sha256: fulls[i],
            raw_len: raw_lens[i],
            primary_block: primary_blocks[i],
            chunks: std::mem::take(&mut chunk_lists[i]),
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
        objs[oid].peels = peels;
    }

    Ok((has_ident, has_wrt, chunks, objs, pack_shas_for_ident))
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

fn decode_slice_with(
    raw_slice: &[u8],
    wrt_opt: Option<&WrtDict>,
    ident_opt: Option<&IdentDict>,
) -> Result<Vec<u8>> {
    match (wrt_opt, ident_opt) {
        (Some(wrt), Some(idict)) => {
            let after_wrt = wrt.decode(raw_slice)?;
            idict.decode_chunk(&after_wrt)
        }
        (Some(wrt), None) => {
            let after_wrt = wrt.decode(raw_slice)?;
            unescape_non_ascii(&after_wrt)
        }
        (None, Some(idict)) => idict.decode_chunk(raw_slice),
        (None, None) => Ok(raw_slice.to_vec()),
    }
}

fn compute_sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let res = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn compute_sha256_hex(data: &[u8]) -> String {
    sha256_to_hex(&compute_sha256_bytes(data))
}

pub fn hex_to_oid20(s: &str) -> Result<[u8; 20]> {
    let b = s.as_bytes();
    if b.len() != 40 {
        bail!("invalid git oid hex len: {}", b.len());
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (hv(b[2 * i])? << 4) | hv(b[2 * i + 1])?;
    }
    Ok(out)
}

#[inline]
fn hv(c: u8) -> Result<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => bail!("invalid hex char"),
    }
}

pub fn oid20_to_hex(oid: &[u8; 20]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(40);
    for &b in oid {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && s[0].is_ascii_whitespace() {
        s = &s[1..];
    }
    while !s.is_empty() && s[s.len() - 1].is_ascii_whitespace() {
        s = &s[..s.len() - 1];
    }
    s
}
