//! `self-index`: Deduplicated Chunk-Graph Self-Index, Corpus Map, Typed Identifier
//! Dictionary, Base64-ZIP Precomp, and High-Bit WRT Codec (T861).

mod bwt_rindex;
mod chunk;
mod corpus_map;
mod ident_dict;
mod peel;
mod project_cond;
mod search_idx;
mod store;
mod wrt;

use anyhow::{Result, bail};
use bwt_rindex::{RlfmIndex, compress_xz, compute_bwt_stats};
use chunk::{
    ChunkDedup, classify_bytes, order_documents_by_similarity, simhash64, split_structural,
};
use peel::peel_object;
use search_idx::{
    BitSlicedQgramIndex, PerGroupBinaryFuseIndex, PerGroupBloomIndex, PerGroupXor8Index,
    TermChunkIndex, VocabFreeHybridIndex,
};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;
use store::{BlockCoder, PackConfig, StoreBreakdown, StoreReader, pack_corpus};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: self-index <pack|unpack|getmany|get|search|analyze-bwt|bench-indexes|corpus-map|ablation> ...");
        std::process::exit(2);
    }
    let pc_repo = std::env::var("SELF_INDEX_GIT_REPO").ok().map(PathBuf::from);
    let pc_map = std::env::var("SELF_INDEX_GIT_MAP").ok().map(PathBuf::from);

    match args[1].as_str() {
        "pack" => {
            if args.len() < 4 {
                bail!("usage: pack <corpus_dir> <store> [--coder zstd|xz6|xz9] [--block-kb N]");
            }
            if let (Some(repo), Some(map_tsv)) = (pc_repo, pc_map) {
                let cfg = default_pc_config();
                let bd = project_cond::pack_project_conditional(
                    Path::new(&args[2]),
                    Path::new(&args[3]),
                    &repo,
                    &map_tsv,
                    &cfg,
                )?;
                if std::env::var("SELF_INDEX_VERBOSE").is_ok() {
                    print_pc_breakdown(&bd);
                }
            } else {
                let mut cfg = default_tuned_config();
                parse_pack_flags(&args[4..], &mut cfg)?;
                let bd = pack_corpus(Path::new(&args[2]), Path::new(&args[3]), &cfg)?;
                if std::env::var("SELF_INDEX_VERBOSE").is_ok() {
                    print_breakdown(&bd);
                }
            }
        }
        "unpack" => {
            if args.len() < 4 {
                bail!("usage: unpack <store> <out_dir>");
            }
            if let Some(repo) = pc_repo {
                let mut reader = project_cond::PcReader::open(Path::new(&args[2]), &repo)?;
                reader.unpack_all(Path::new(&args[3]))?;
            } else {
                let mut reader = StoreReader::open(Path::new(&args[2]))?;
                reader.unpack_all(Path::new(&args[3]))?;
            }
        }
        "getmany" => {
            if args.len() < 5 {
                bail!("usage: getmany <store> <hashes_file> <out_dir>");
            }
            let list = fs::read_to_string(&args[3])?;
            let hashes: Vec<String> = list.split_whitespace().map(|s| s.to_string()).collect();
            if let Some(repo) = pc_repo {
                let mut reader = project_cond::PcReader::open(Path::new(&args[2]), &repo)?;
                reader.get_many(&hashes, Path::new(&args[4]))?;
            } else {
                let mut reader = StoreReader::open(Path::new(&args[2]))?;
                reader.get_many(&hashes, Path::new(&args[4]))?;
            }
        }
        "get" => {
            if args.len() < 4 {
                bail!("usage: get <store> <sha256>");
            }
            let data = if let Some(repo) = pc_repo {
                let mut reader = project_cond::PcReader::open(Path::new(&args[2]), &repo)?;
                reader.get_by_sha(&args[3])?
            } else {
                let mut reader = StoreReader::open(Path::new(&args[2]))?;
                reader.get_by_sha(&args[3])?
            };
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&data)?;
        }
        "search" => {
            if args.len() < 4 {
                bail!("usage: search <store> <literal>");
            }
            let hits = if let Some(repo) = pc_repo {
                let mut reader = project_cond::PcReader::open(Path::new(&args[2]), &repo)?;
                let (h, _cands, _gbytes) = reader.search_exact(args[3].as_bytes())?;
                h
            } else {
                let mut reader = StoreReader::open(Path::new(&args[2]))?;
                let (h, _cands, _dec_bytes) = reader.search_exact(args[3].as_bytes())?;
                h
            };
            let mut stdout = std::io::stdout().lock();
            for h in hits {
                writeln!(stdout, "{}", h)?;
            }
        }
        "pc-bench-indexes" => {
            if args.len() < 5 {
                bail!("usage: pc-bench-indexes <corpus_dir> <git_repo> <git_map_tsv> [--queries-file <path>]");
            }
            let qfile = args
                .windows(2)
                .find(|w| w[0] == "--queries-file")
                .map(|w| PathBuf::from(&w[1]));
            project_cond::run_pc_bench_indexes(
                Path::new(&args[2]),
                Path::new(&args[3]),
                Path::new(&args[4]),
                qfile.as_deref(),
            )?;
        }
        "pc-ablation" => {
            if args.len() < 5 {
                bail!("usage: pc-ablation <corpus_dir> <git_repo> <git_map_tsv>");
            }
            project_cond::run_pc_ablation(
                Path::new(&args[2]),
                Path::new(&args[3]),
                Path::new(&args[4]),
            )?;
        }
        "corpus-map" => {
            if args.len() < 3 {
                bail!("usage: corpus-map <store> [--dump]");
            }
            let reader = StoreReader::open(Path::new(&args[2]))?;
            let t0 = Instant::now();
            let (raw, compact_comp) = reader.load_corpus_map_tsv()?;
            let render_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let dump = args.iter().any(|a| a == "--dump");
            if dump {
                std::io::stdout().lock().write_all(&raw)?;
            } else {
                let z19 = zstd::bulk::compress(&raw, 19)?.len();
                let xz6 = compress_xz(&raw, 6)?.len();
                let lines = raw.iter().filter(|&&b| b == b'\n').count();
                let doc_lines = raw
                    .split(|&b| b == b'\n')
                    .filter(|l| l.starts_with(b"D\t"))
                    .count();
                let sec_lines = raw
                    .split(|&b| b == b'\n')
                    .filter(|l| l.starts_with(b"S\t"))
                    .count();
                println!("Corpus Map stats:");
                println!("  doc_lines          : {}", doc_lines);
                println!("  section_lines      : {}", sec_lines);
                println!("  total_lines        : {}", lines);
                println!("  raw_tsv_bytes      : {}", raw.len());
                println!("  flat_tsv_zstd19    : {}", z19);
                println!("  flat_tsv_xz6       : {}", xz6);
                println!("  dedup_compact_comp : {} (stored in SQLite!)", compact_comp);
                println!("  render_tsv_ms      : {:.2} ms", render_ms);
            }
        }
        "analyze-bwt" => {
            if args.len() < 3 {
                bail!("usage: analyze-bwt <corpus_dir>");
            }
            run_analyze_bwt(Path::new(&args[2]))?;
        }
        "bench-indexes" => {
            if args.len() < 4 {
                bail!("usage: bench-indexes <corpus_dir> <store> [--queries-file <path>]");
            }
            let qfile = args
                .windows(2)
                .find(|w| w[0] == "--queries-file")
                .map(|w| PathBuf::from(&w[1]));
            run_bench_indexes(Path::new(&args[2]), Path::new(&args[3]), qfile.as_deref())?;
        }
        "ablation" => {
            if args.len() < 3 {
                bail!("usage: ablation <corpus_dir>");
            }
            run_ablation(Path::new(&args[2]))?;
        }
        other => bail!("unknown subcommand: {}", other),
    }
    Ok(())
}

fn default_pc_config() -> project_cond::PcConfig {
    let mut cfg = project_cond::PcConfig::default();
    if let Ok(c) = std::env::var("SELF_INDEX_CODER") {
        cfg.coder = match c.as_str() {
            "zstd" | "zstd19" => BlockCoder::Zstd19,
            "xz6" => BlockCoder::Xz6,
            "xz9" => BlockCoder::Xz9,
            "xz9e" => BlockCoder::Xz9e,
            _ => cfg.coder,
        };
    }
    if let Ok(m) = std::env::var("SELF_INDEX_PC_GIT_IDX") {
        match m.as_str() {
            "none" | "0" => {
                cfg.git_tok_buckets = 0;
                cfg.git_bg_buckets = 0;
                cfg.git_q_buckets = 0;
            }
            "small" => {
                cfg.git_groups = 32;
                cfg.git_tok_buckets = 16384;
                cfg.git_bg_buckets = 16384;
                cfg.git_q_buckets = 16384;
            }
            "medium" => {
                cfg.git_groups = 32;
                cfg.git_tok_buckets = 32768;
                cfg.git_bg_buckets = 32768;
                cfg.git_q_buckets = 16384;
            }
            "large" => {
                cfg.git_groups = 32;
                cfg.git_tok_buckets = 65536;
                cfg.git_bg_buckets = 65536;
                cfg.git_q_buckets = 32768;
            }
            _ => {}
        }
    }
    if std::env::var("SELF_INDEX_PC_MAP").is_ok() {
        cfg.store_corpus_map = true;
    }
    cfg
}

fn print_pc_breakdown(bd: &project_cond::PcBreakdown) {
    let ratio = bd.raw_bytes as f64 / bd.sqlite_file_bytes as f64;
    let accounted = bd.text_blocks_bytes
        + bd.git_refs_bytes
        + bd.packed_catalog_bytes
        + bd.ident_dict_bytes
        + bd.wrt_dict_bytes
        + bd.pack_search_index_bytes
        + bd.git_search_index_bytes
        + bd.corpus_map_bytes;
    let sqlite_overhead = bd.sqlite_file_bytes.saturating_sub(accounted);
    println!("=== Project-Conditional Store Breakdown ===");
    println!("  raw_bytes                 : {:>12}", bd.raw_bytes);
    println!(
        "  objects                   : {:>12} (git={} [{} in base tree, {} B], packed={} [{} B])",
        bd.total_objects,
        bd.git_objects,
        bd.git_in_base_tree,
        bd.git_raw_bytes,
        bd.packed_objects,
        bd.packed_raw_bytes
    );
    println!(
        "  borrowed_git_chunks       : {:>12} ({} B borrowed for FREE)",
        bd.borrowed_chunks, bd.borrowed_bytes
    );
    println!(
        "  local_unique_chunks       : {:>12} ({} B -> encoded {} B)",
        bd.local_unique_chunks, bd.local_unique_bytes, bd.local_encoded_bytes
    );
    println!("  text_blocks_bytes         : {:>12}", bd.text_blocks_bytes);
    println!("  git_refs_bytes            : {:>12}", bd.git_refs_bytes);
    println!("  packed_catalog_bytes      : {:>12}", bd.packed_catalog_bytes);
    println!("  ident_dict_bytes          : {:>12}", bd.ident_dict_bytes);
    println!("  wrt_dict_bytes            : {:>12}", bd.wrt_dict_bytes);
    println!("  pack_search_index_bytes   : {:>12}", bd.pack_search_index_bytes);
    println!("  git_search_index_bytes    : {:>12}", bd.git_search_index_bytes);
    println!("  corpus_map_bytes          : {:>12}", bd.corpus_map_bytes);
    println!("  sqlite_overhead_bytes     : {:>12}", sqlite_overhead);
    println!(
        "  TOTAL sqlite_bytes        : {:>12} (ratio {:.2}x, project-conditional)",
        bd.sqlite_file_bytes, ratio
    );
}

fn default_tuned_config() -> PackConfig {
    let mut cfg = PackConfig::default();
    if let Ok(c) = std::env::var("SELF_INDEX_CODER") {
        cfg.coder = match c.as_str() {
            "zstd" | "zstd19" => BlockCoder::Zstd19,
            "xz6" => BlockCoder::Xz6,
            "xz9" => BlockCoder::Xz9,
            "xz9e" => BlockCoder::Xz9e,
            _ => cfg.coder,
        };
    }
    if let Ok(kb) = std::env::var("SELF_INDEX_BLOCK_KB") {
        if let Ok(v) = kb.parse::<usize>() {
            cfg.block_target_bytes = v * 1024;
        }
    }
    if std::env::var("SELF_INDEX_NO_MAP").is_ok() {
        cfg.store_corpus_map = false;
    }
    cfg
}

fn parse_pack_flags(flags: &[String], cfg: &mut PackConfig) -> Result<()> {
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--coder" => {
                i += 1;
                cfg.coder = match flags.get(i).map(|s| s.as_str()) {
                    Some("zstd") | Some("zstd19") => BlockCoder::Zstd19,
                    Some("xz6") => BlockCoder::Xz6,
                    Some("xz9") => BlockCoder::Xz9,
                    Some("xz9e") => BlockCoder::Xz9e,
                    _ => bail!("invalid --coder"),
                };
            }
            "--block-kb" => {
                i += 1;
                cfg.block_target_bytes = flags[i].parse::<usize>()? * 1024;
            }
            "--no-peel" => cfg.enable_peel = false,
            "--no-sim" => cfg.enable_similarity_order = false,
            "--no-chunk" => cfg.enable_structural_chunking = false,
            "--no-ident" => cfg.enable_ident_dict = false,
            "--no-wrt" => cfg.enable_wrt = false,
            "--no-map" => cfg.store_corpus_map = false,
            _ => bail!("unknown flag: {}", flags[i]),
        }
        i += 1;
    }
    Ok(())
}

fn print_breakdown(bd: &StoreBreakdown) {
    let ratio = bd.raw_bytes as f64 / bd.sqlite_file_bytes as f64;
    let accounted = bd.text_blocks_bytes
        + bd.catalog_bytes
        + bd.ident_dict_bytes
        + bd.wrt_dict_bytes
        + bd.search_index_bytes
        + bd.corpus_map_compact_comp_bytes;
    let sqlite_overhead = bd.sqlite_file_bytes.saturating_sub(accounted);
    println!("=== Store Breakdown ===");
    println!("  raw_bytes                 : {:>12}", bd.raw_bytes);
    println!("  objects                   : {:>12}", bd.num_objects);
    println!(
        "  unique_chunks             : {:>12} ({} B -> encoded {} B)",
        bd.num_chunks, bd.unique_chunk_bytes, bd.encoded_chunk_bytes
    );
    println!("  solid_blocks              : {:>12}", bd.num_blocks);
    println!(
        "  text_blocks_bytes         : {:>12} ({:.2}%)",
        bd.text_blocks_bytes,
        100.0 * bd.text_blocks_bytes as f64 / bd.sqlite_file_bytes as f64
    );
    println!(
        "  catalog_bytes             : {:>12} ({:.2}%)",
        bd.catalog_bytes,
        100.0 * bd.catalog_bytes as f64 / bd.sqlite_file_bytes as f64
    );
    println!(
        "  ident_dict_bytes          : {:>12} ({:.2}%, +{} sha256, {} sha1, {} uuid)",
        bd.ident_dict_bytes,
        100.0 * bd.ident_dict_bytes as f64 / bd.sqlite_file_bytes as f64,
        bd.ident_sha256_extra,
        bd.ident_sha1,
        bd.ident_uuids
    );
    println!(
        "  wrt_dict_bytes            : {:>12} ({:.2}%)",
        bd.wrt_dict_bytes,
        100.0 * bd.wrt_dict_bytes as f64 / bd.sqlite_file_bytes as f64
    );
    println!(
        "  search_index_bytes        : {:>12} ({:.2}%, fills={:.2}/{:.2}/{:.2})",
        bd.search_index_bytes,
        100.0 * bd.search_index_bytes as f64 / bd.sqlite_file_bytes as f64,
        bd.search_fills.0,
        bd.search_fills.1,
        bd.search_fills.2
    );
    println!(
        "  corpus_map_compact_bytes  : {:>12} ({:.2}%, raw_tsv={}, flat_comp={})",
        bd.corpus_map_compact_comp_bytes,
        100.0 * bd.corpus_map_compact_comp_bytes as f64 / bd.sqlite_file_bytes as f64,
        bd.corpus_map_raw_tsv_bytes,
        bd.corpus_map_flat_comp_bytes
    );
    println!("  sqlite_overhead_bytes     : {:>12}", sqlite_overhead);
    println!(
        "  TOTAL sqlite_bytes        : {:>12} (ratio {:.2}x)",
        bd.sqlite_file_bytes, ratio
    );
    println!(
        "  peeled_b64_bytes          : {:>12} (deflate={}, entries={})",
        bd.peeled_b64_bytes, bd.peeled_deflate_bytes, bd.peeled_entries
    );
}

fn load_corpus_ordered(
    corpus_dir: &Path,
) -> Result<(Vec<String>, Vec<Vec<u8>>, Vec<chunk::DocKind>, Vec<usize>)> {
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir)? {
        let e = e?;
        if e.file_type()?.is_file() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    let mut docs = Vec::with_capacity(names.len());
    let mut kinds = Vec::with_capacity(names.len());
    let mut sizes = Vec::with_capacity(names.len());
    let mut shs = Vec::with_capacity(names.len());
    for n in &names {
        let d = fs::read(corpus_dir.join(n))?;
        kinds.push(classify_bytes(&d));
        sizes.push(d.len());
        shs.push(simhash64(&d));
        docs.push(d);
    }
    let order = order_documents_by_similarity(&kinds, &sizes, &shs);
    Ok((names, docs, kinds, order))
}

fn run_analyze_bwt(corpus_dir: &Path) -> Result<()> {
    println!("Loading corpus from {:?}...", corpus_dir);
    let (_names, docs, kinds, sim_order) = load_corpus_ordered(corpus_dir)?;
    let total_raw: usize = docs.iter().map(|d| d.len()).sum();

    let mut raw_hash = Vec::with_capacity(total_raw + docs.len());
    for d in &docs {
        raw_hash.extend_from_slice(d);
        raw_hash.push(0);
    }
    let st_hash = compute_bwt_stats("full_corpus_hash_order", &raw_hash, 4)?;
    drop(raw_hash);
    print_bwt(&st_hash);

    let mut raw_sim = Vec::with_capacity(total_raw + docs.len());
    for &i in &sim_order {
        raw_sim.extend_from_slice(&docs[i]);
        raw_sim.push(0);
    }
    let st_sim = compute_bwt_stats("full_corpus_similarity_order", &raw_sim, 4)?;
    drop(raw_sim);
    print_bwt(&st_sim);

    let mut dedup = ChunkDedup::new();
    for &i in &sim_order {
        let pr = peel_object(&docs[i]);
        for s in split_structural(&pr.outer_skeleton, kinds[i]) {
            dedup.intern(s);
        }
        for p in &pr.payloads {
            dedup.intern(p);
        }
    }
    let mut dedup_text = Vec::with_capacity(dedup.total_unique_bytes() + dedup.chunks.len());
    for c in &dedup.chunks {
        dedup_text.extend_from_slice(c);
        dedup_text.push(0);
    }
    let st_dedup = compute_bwt_stats("dedup_chunks_peeled", &dedup_text, 4)?;
    drop(dedup_text);
    print_bwt(&st_dedup);

    println!(
        "\nBuilding working RLFM-index over {} unique chunks...",
        dedup.chunks.len()
    );
    let t0 = Instant::now();
    let rlfm = RlfmIndex::build(&dedup.chunks, 4)?;
    let build_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (count_xz, loc_xz) = rlfm.compressed_sizes()?;
    println!(
        "Working RLFM-index: n={}, r={}, build={:.1} ms, count_only_xz6={} bytes, locate_xz6={} bytes",
        rlfm.n, rlfm.r, build_ms, count_xz, loc_xz
    );
    Ok(())
}

fn print_bwt(s: &bwt_rindex::BwtStats) {
    println!("\n=== BWT Analysis: {} ===", s.label);
    println!("  n (bytes)                : {:>12}", s.n);
    println!("  r (BWT runs)             : {:>12}", s.r);
    println!("  n / r (avg run len)      : {:>12.2}", s.avg_run_len);
    println!("  runs of len 1            : {:>11.2}%", s.runs_len_1_pct);
    println!("  max run length           : {:>12}", s.max_run_len);
    println!("  H0(run heads) bits/run   : {:>12.3}", s.h0_heads_bits);
    println!("  H0(run lengths) bits/run : {:>12.3}", s.h0_lens_bits);
    println!("  RLE(heads+varint) zstd19 : {:>12} bytes", s.rle_zstd19_bytes);
    println!("  RLE(heads+varint) xz6    : {:>12} bytes", s.rle_xz6_bytes);
    println!(
        "  Est. RLFM (count-only)   : {:>12} bytes ({:.2} MB)",
        s.est_rlfm_count_bytes,
        s.est_rlfm_count_bytes as f64 / 1e6
    );
    println!(
        "  Est. r-index (locate)    : {:>12} bytes ({:.2} MB)",
        s.est_rindex_locate_bytes,
        s.est_rindex_locate_bytes as f64 / 1e6
    );
    println!("  BWT build time (4 thr)   : {:>11.1} ms", s.build_ms);
}

fn run_bench_indexes(corpus_dir: &Path, store_path: &Path, qfile: Option<&Path>) -> Result<()> {
    let mut reader = StoreReader::open(store_path)?;
    let num_groups = reader.catalog.group_to_objs.len();
    println!(
        "Benchmarking search indexes on store ({} objects, {} chunks, {} groups)...",
        reader.catalog.objects.len(),
        reader.catalog.chunks.len(),
        num_groups
    );

    let mut raw_docs: Vec<Vec<u8>> = Vec::with_capacity(reader.catalog.objects.len());
    let mut sha_strs: Vec<String> = Vec::with_capacity(reader.catalog.objects.len());
    for o in &reader.catalog.objects {
        let sh = store::sha256_to_hex(&o.sha256);
        raw_docs.push(fs::read(corpus_dir.join(&sh))?);
        sha_strs.push(sh);
    }

    let queries: Vec<Vec<u8>> = if let Some(p) = qfile {
        fs::read_to_string(p)?
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.as_bytes().to_vec())
            .collect()
    } else {
        pick_deterministic_queries(&raw_docs, 40)
    };
    println!(
        "Evaluating {} literal queries (lengths {}..{} bytes)...",
        queries.len(),
        queries.iter().map(|q| q.len()).min().unwrap_or(0),
        queries.iter().map(|q| q.len()).max().unwrap_or(0),
    );

    let mut truth: Vec<HashSet<String>> = Vec::with_capacity(queries.len());
    let mut truth_groups: Vec<HashSet<u32>> = Vec::with_capacity(queries.len());
    for q in &queries {
        let f = memchr::memmem::Finder::new(q);
        let mut s = HashSet::new();
        let mut gs = HashSet::new();
        for (i, d) in raw_docs.iter().enumerate() {
            if f.find(d).is_some() {
                s.insert(sha_strs[i].clone());
                gs.insert(reader.catalog.objects[i].primary_block);
            }
        }
        truth.push(s);
        truth_groups.push(gs);
    }

    let mut group_docs: Vec<Vec<&[u8]>> = vec![Vec::new(); num_groups];
    for (i, o) in reader.catalog.objects.iter().enumerate() {
        group_docs[o.primary_block as usize].push(raw_docs[i].as_slice());
    }

    // Reconstruct unique decoded chunks for TermChunkIndex + RLFM
    let num_chunks = reader.catalog.chunks.len();
    let mut unique_chunks: Vec<Vec<u8>> = Vec::with_capacity(num_chunks);
    for cid in 0..num_chunks as u32 {
        unique_chunks.push(reader.get_decoded_chunk(cid)?.to_vec());
    }
    let mut chunk_to_groups: Vec<Vec<u32>> = vec![Vec::new(); num_chunks];
    let mut chunk_to_objs: Vec<Vec<usize>> = vec![Vec::new(); num_chunks];
    for (oid, o) in reader.catalog.objects.iter().enumerate() {
        for &cid in &o.chunk_ids {
            chunk_to_groups[cid as usize].push(o.primary_block);
            chunk_to_objs[cid as usize].push(oid);
        }
    }
    for v in &mut chunk_to_groups {
        v.sort_unstable();
        v.dedup();
    }

    println!(
        "\n{:<42} | {:>9} | {:>9} | {:>7} | {:>9} | {:>8} | {:>5}",
        "Index Method", "Raw B", "Comp B", "FP/qry", "Dec KB/q", "p50 ms", "Wrong"
    );
    println!("{}", "-".repeat(108));

    let eval_filter = |name: &str,
                       raw_b: usize,
                       comp_b: usize,
                       query_fn: &dyn Fn(&[u8]) -> Vec<u32>|
     -> Result<()> {
        let mut fp_total = 0usize;
        let mut dec_total = 0usize;
        let mut times = Vec::with_capacity(queries.len());
        let mut wrong = 0usize;
        for (qi, q) in queries.iter().enumerate() {
            let mut r = StoreReader::open(store_path)?;
            let t0 = Instant::now();
            let cands = query_fn(q);
            let (hits, _nc, dec_b) = r.verify_candidate_groups(q, &cands)?;
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            times.push(dt);
            dec_total += dec_b;
            let hit_set: HashSet<String> = hits.into_iter().collect();
            if hit_set != truth[qi] {
                wrong += 1;
            }
            let fp = cands.iter().filter(|g| !truth_groups[qi].contains(g)).count();
            fp_total += fp;
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = times[times.len() / 2];
        println!(
            "{:<42} | {:>9} | {:>9} | {:>7.2} | {:>9.1} | {:>8.2} | {:>5}",
            name,
            raw_b,
            comp_b,
            fp_total as f64 / queries.len() as f64,
            (dec_total as f64 / queries.len() as f64) / 1024.0,
            p50,
            wrong
        );
        Ok(())
    };

    // 1. Vocab-Free Hybrid Bit-Plane Index sweep (our flagship!)
    for &(tb, bb, qb, q, win) in &[
        (16384u32, 16384u32, 0u32, 6u8, 8u8),
        (32768, 32768, 0, 6, 8),
        (32768, 32768, 32768, 6, 8),
        (65536, 65536, 32768, 6, 8),
        (65536, 131072, 65536, 6, 8),
        (0, 0, 65536, 6, 8),
        (0, 0, 131072, 6, 8),
    ] {
        let idx = VocabFreeHybridIndex::build(&group_docs, tb, bb, qb, q, win);
        let ser = idx.serialize();
        let comp = compress_xz(&ser, 6)?.len();
        let (ft, fb, fq) = idx.fill_ratios();
        let label = format!(
            "Hybrid t={}k b={}k q={}k ({:.2}/{:.2}/{:.2})",
            tb / 1024,
            bb / 1024,
            qb / 1024,
            ft,
            fb,
            fq
        );
        eval_filter(&label, ser.len(), comp, &|lit| idx.query_groups(lit, None))?;
    }

    // 2. Classic BitSliced q=4, Bloom, BinaryFuse8, Xor8
    let bs = BitSlicedQgramIndex::build(&group_docs, 4, 4, 32768);
    let bs_ser = bs.serialize();
    eval_filter(
        "BitSliced q=4 w=4 M=32k",
        bs_ser.len(),
        compress_xz(&bs_ser, 6)?.len(),
        &|lit| bs.query_groups(lit),
    )?;

    let bl = PerGroupBloomIndex::build(&group_docs, 4, 8, 10, 7);
    let bl_ser = bl.serialized();
    eval_filter(
        "Bloom q=4 w=8 10bpk k=7",
        bl_ser.len(),
        compress_xz(&bl_ser, 6)?.len(),
        &|lit| bl.query_groups(lit),
    )?;

    let bf = PerGroupBinaryFuseIndex::build(&group_docs, 4, 8);
    let bf_ser = bf.serialized();
    eval_filter(
        "BinaryFuse8 q=4 w=8",
        bf_ser.len(),
        compress_xz(&bf_ser, 6)?.len(),
        &|lit| bf.query_groups(lit),
    )?;

    let xf = PerGroupXor8Index::build(&group_docs, 4, 8);
    let xf_ser = xf.serialized();
    eval_filter(
        "Xor8 q=4 w=8",
        xf_ser.len(),
        compress_xz(&xf_ser, 6)?.len(),
        &|lit| xf.query_groups(lit),
    )?;

    // 3. Term-to-Chunk Inverted Index
    let inv = TermChunkIndex::build(&unique_chunks, &chunk_to_groups, num_groups as u32);
    let istats = inv.measure_codings()?;
    eval_filter(
        "TermPostings (block-level, xz6)",
        istats.vocab_raw_bytes + istats.delta_varint_bytes,
        istats.total_xz6_block_level,
        &|lit| inv.query_groups(lit).unwrap_or_else(|| (0..num_groups as u32).collect()),
    )?;

    // 4. Typed Identifier Dictionary exact-ID query benchmark (0 extra vocab bytes!)
    if let Some(ref idict) = reader.ident_dict {
        let mut sample_ids: Vec<Vec<u8>> = Vec::new();
        for s in idict.extra_sha256.iter().step_by((idict.extra_sha256.len() / 10).max(1)).take(10) {
            let mut h = Vec::with_capacity(64);
            ident_dict::format_hex(s, &mut h);
            sample_ids.push(h);
        }
        for u in idict.uuids.iter().step_by((idict.uuids.len() / 10).max(1)).take(10) {
            let mut h = Vec::with_capacity(36);
            ident_dict::format_uuid(u, &mut h);
            sample_ids.push(h);
        }
        let mut id_fp = 0usize;
        let mut id_dec = 0usize;
        let mut id_times = Vec::new();
        let mut id_wrong = 0usize;
        for q in &sample_ids {
            let f = memchr::memmem::Finder::new(q);
            let mut exp: HashSet<String> = HashSet::new();
            let mut exp_g: HashSet<u32> = HashSet::new();
            for (i, d) in raw_docs.iter().enumerate() {
                if f.find(d).is_some() {
                    exp.insert(sha_strs[i].clone());
                    exp_g.insert(reader.catalog.objects[i].primary_block);
                }
            }
            let mut r = StoreReader::open(store_path)?;
            let t0 = Instant::now();
            let mask = r.ident_dict.as_ref().and_then(|d| d.query_group_mask(q)).unwrap_or(0);
            let cands: Vec<u32> = (0..num_groups as u32).filter(|&g| g < 64 && ((mask >> g) & 1) == 1).collect();
            let (hits, _nc, dec_b) = r.verify_candidate_groups(q, &cands)?;
            id_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            id_dec += dec_b;
            let hit_set: HashSet<String> = hits.into_iter().collect();
            if hit_set != exp {
                id_wrong += 1;
            }
            id_fp += cands.iter().filter(|g| !exp_g.contains(g)).count();
        }
        id_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "\n=== Typed Identifier Dictionary Queries ({} SHA-256 + UUID queries, 0 extra vocab bytes) ===",
            sample_ids.len()
        );
        println!(
            "  avg_fp_groups={:.2}, avg_dec_KB={:.1}, p50_ms={:.2}, wrong={}",
            id_fp as f64 / sample_ids.len().max(1) as f64,
            (id_dec as f64 / sample_ids.len().max(1) as f64) / 1024.0,
            id_times[id_times.len() / 2],
            id_wrong
        );
    }

    // 5. Working RLFM-index over deduplicated chunks (now with exact unique EOF sentinel!)
    let rlfm = RlfmIndex::build(&unique_chunks, 4)?;
    let (count_xz, loc_xz) = rlfm.compressed_sizes()?;
    let mut rlfm_times = Vec::with_capacity(queries.len());
    let mut rlfm_wrong = 0usize;
    let mut rlfm_cands = 0usize;
    let mut rlfm_missing_tot = 0usize;
    let mut rlfm_extra_tot = 0usize;
    for (qi, q) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let (lo, hi) = rlfm.backward_search(q);
        let mut obj_hits: HashSet<String> = HashSet::new();
        for sa_pos in lo..hi {
            let cid = rlfm.locate_chunk(sa_pos);
            if let Some(oids) = chunk_to_objs.get(cid as usize) {
                for &oid in oids {
                    obj_hits.insert(sha_strs[oid].clone());
                }
            }
        }
        rlfm_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        rlfm_cands += hi - lo;
        if obj_hits != truth[qi] {
            rlfm_wrong += 1;
            rlfm_missing_tot += truth[qi].difference(&obj_hits).count();
            rlfm_extra_tot += obj_hits.difference(&truth[qi]).count();
        }
    }
    rlfm_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("\n=== Working RLFM / r-index over Deduplicated Chunks ===");
    println!("  n={}, r={}, n/r={:.2}", rlfm.n, rlfm.r, rlfm.n as f64 / rlfm.r as f64);
    println!("  count_only_xz6 : {} bytes", count_xz);
    println!("  locate_xz6     : {} bytes", loc_xz);
    println!(
        "  avg_sa_hits    : {:.1}, decode_bytes: 0 (self-index!), p50_ms: {:.3}, mismatch_q: {}/{} (missing_objs={}, extra_objs={})",
        rlfm_cands as f64 / queries.len() as f64,
        rlfm_times[rlfm_times.len() / 2],
        rlfm_wrong,
        queries.len(),
        rlfm_missing_tot,
        rlfm_extra_tot
    );

    Ok(())
}

fn pick_deterministic_queries(raw_docs: &[Vec<u8>], count: usize) -> Vec<Vec<u8>> {
    let mut queries = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let step = (raw_docs.len() / count.max(1)).max(1);
    let mut idx = 7usize;
    let mut tries = 0usize;
    while queries.len() < count && tries < raw_docs.len() * 2 {
        tries += 1;
        let doc = &raw_docs[idx % raw_docs.len()];
        idx = idx.wrapping_add(step).wrapping_add(13);
        for line in doc.split(|&b| b == b'\n') {
            let trimmed = trim_ascii(line);
            if trimmed.len() >= 16
                && trimmed.len() <= 48
                && trimmed.is_ascii()
                && !trimmed.contains(&b'\r')
                && seen.insert(trimmed.to_vec())
            {
                queries.push(trimmed.to_vec());
                break;
            }
        }
    }
    queries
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

fn run_ablation(corpus_dir: &Path) -> Result<()> {
    let tmp = std::env::temp_dir().join("self_index_ablation.db");
    let base = PackConfig {
        coder: BlockCoder::Zstd19,
        block_target_bytes: 2 * 1024 * 1024,
        enable_peel: false,
        enable_similarity_order: false,
        enable_structural_chunking: false,
        enable_ident_dict: false,
        enable_wrt: false,
        store_corpus_map: false,
        ..PackConfig::default()
    };

    let configs: Vec<(&str, PackConfig)> = vec![
        ("1. Baseline: raw hash-order, 2MiB zstd19", base.clone()),
        ("2. + SimHash-TSP similarity order", PackConfig {
            enable_similarity_order: true,
            ..base.clone()
        }),
        ("3. + Structural chunking & exact dedup", PackConfig {
            enable_similarity_order: true,
            enable_structural_chunking: true,
            ..base.clone()
        }),
        ("4. + Base64-ZIP DEFLATE Peel-Back (Precomp)", PackConfig {
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            ..base.clone()
        }),
        ("5. + Typed Identifier Dict (SHA256/SHA1/UUID)", PackConfig {
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            ..base.clone()
        }),
        ("6. + High-Bit WRT (Word Replacement Transform)", PackConfig {
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            enable_wrt: true,
            ..base.clone()
        }),
        ("7. + Compact Deduplicated Corpus Map (2MiB zstd19)", PackConfig {
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            enable_wrt: true,
            store_corpus_map: true,
            ..base.clone()
        }),
        ("8. Coder swap -> xz-6 (2MiB enc blocks, live)", PackConfig {
            coder: BlockCoder::Xz6,
            block_target_bytes: 2 * 1024 * 1024,
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            enable_wrt: true,
            store_corpus_map: true,
            ..base.clone()
        }),
        ("9. Coder swap -> xz-6 (4MiB enc blocks, live)", PackConfig {
            coder: BlockCoder::Xz6,
            block_target_bytes: 4 * 1024 * 1024,
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            enable_wrt: true,
            store_corpus_map: true,
            ..base.clone()
        }),
        ("10. Coder swap -> xz-9 (16MiB enc blocks, archive)", PackConfig {
            coder: BlockCoder::Xz9,
            block_target_bytes: 16 * 1024 * 1024,
            enable_similarity_order: true,
            enable_structural_chunking: true,
            enable_peel: true,
            enable_ident_dict: true,
            enable_wrt: true,
            store_corpus_map: true,
            ..base.clone()
        }),
    ];

    println!(
        "{:<50} | {:>10} | {:>6} | {:>9} | {:>8} | {:>8} | {:>8} | {:>6}",
        "Variant", "Total B", "Ratio", "Text B", "Ident B", "Idx B", "Map B", "Pack"
    );
    println!("{}", "-".repeat(122));
    for (name, cfg) in &configs {
        let t0 = Instant::now();
        let bd = pack_corpus(corpus_dir, &tmp, cfg)?;
        let secs = t0.elapsed().as_secs_f64();
        println!(
            "{:<50} | {:>10} | {:>5.2}x | {:>9} | {:>8} | {:>8} | {:>8} | {:>5.1}s",
            name,
            bd.sqlite_file_bytes,
            bd.raw_bytes as f64 / bd.sqlite_file_bytes as f64,
            bd.text_blocks_bytes,
            bd.ident_dict_bytes,
            bd.search_index_bytes,
            bd.corpus_map_compact_comp_bytes,
            secs
        );
    }
    let _ = fs::remove_file(&tmp);
    Ok(())
}
