//! Standalone LTXP v2 CLI example built purely on `llmtxt_core::pack` (T853 / T868).
//!
//! Implements the `bench/compression-challenge/harness.py` codec contract plus a built-in
//! `bench <corpus_dir>` command reporting compression ratio and read latency:
//!   ltxp pack    <corpus_dir> <store>
//!   ltxp unpack  <store> <out_dir>
//!   ltxp getmany <store> <hashes_file> <out_dir>
//!   ltxp get     <store> <sha256>
//!   ltxp search  <store> <literal>
//!   ltxp bench   <corpus_dir>
//!
//! Standalone only (Cleo Docs source of truth; zero git dependencies):
//! - Default store format: single-file SQLite database (`LTXP_FORMAT=flat` writes raw
//!   `LTXPACK2 ... LTXPEND2` bytes).
//! - Default codec: `zstd/1` (always available); `xz/1` is available when compiled with `pack-xz`.

use llmtxt_core::pack::{
    BlockRow, CODEC_XZ_1, CODEC_ZSTD_1, CodecRegistry, Limits, PackBuilder, PackByteSource,
    PackError, PackOptions, PackProfile, PackReader, PackTables, StageRegistry, sha256_bytes,
};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

struct FileByteSource {
    file: Mutex<fs::File>,
    len: u64,
}

impl FileByteSource {
    fn open(path: &Path) -> Result<Self, String> {
        let f = fs::File::open(path).map_err(|e| e.to_string())?;
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        Ok(Self {
            file: Mutex::new(f),
            len,
        })
    }
}

impl PackByteSource for FileByteSource {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), PackError> {
        let mut f = self
            .file
            .lock()
            .map_err(|_| PackError::CorruptData("file lock poisoned".into()))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| PackError::Truncated)?;
        f.read_exact(buf).map_err(|_| PackError::Truncated)
    }
}

// ============================================================================
// SQLite Glue (host-side only — never in llmtxt-core library!)
// ============================================================================

fn write_sqlite_store(
    path: &Path,
    tables: &PackTables,
    tables_codec_id: &str,
    codecs: &CodecRegistry,
) -> Result<(), String> {
    if path.exists() {
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    let tables_raw = tables.encode_tables_blob();
    let tables_sha = sha256_bytes(&tables_raw);
    let tcodec = codecs.get(tables_codec_id).map_err(|e| e.to_string())?;
    let tables_comp = tcodec.compress(&tables_raw).map_err(|e| e.to_string())?;

    let mut conn = Connection::open(path).map_err(|e| e.to_string())?;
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
             id INTEGER PRIMARY KEY,
             method TEXT NOT NULL,
             raw_len INTEGER NOT NULL,
             sha256 BLOB NOT NULL,
             data BLOB NOT NULL
         );",
    )
    .map_err(|e| e.to_string())?;

    {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut ins_m = tx
                .prepare("INSERT INTO meta (k, v) VALUES (?1, ?2)")
                .map_err(|e| e.to_string())?;
            ins_m
                .execute(params!["format", b"ltxp/2".as_slice()])
                .map_err(|e| e.to_string())?;
            ins_m
                .execute(params!["tables_codec", tables_codec_id.as_bytes()])
                .map_err(|e| e.to_string())?;
            ins_m
                .execute(params![
                    "tables_raw_len",
                    &(tables_raw.len() as u64).to_le_bytes()[..]
                ])
                .map_err(|e| e.to_string())?;
            ins_m
                .execute(params!["tables_sha256", &tables_sha[..]])
                .map_err(|e| e.to_string())?;
            ins_m
                .execute(params!["tables_blob", &tables_comp])
                .map_err(|e| e.to_string())?;
        }
        {
            let mut ins_b = tx
                .prepare(
                    "INSERT INTO blocks (id, method, raw_len, sha256, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| e.to_string())?;
            for b in &tables.blocks {
                ins_b
                    .execute(params![
                        b.id as i64,
                        b.method.as_str(),
                        b.raw_len as i64,
                        &b.sha256[..],
                        &b.data
                    ])
                    .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    conn.execute_batch("VACUUM;").map_err(|e| e.to_string())?;
    Ok(())
}

fn read_sqlite_store(
    path: &Path,
    codecs: &CodecRegistry,
    limits: &Limits,
) -> Result<PackTables, PackError> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| PackError::CorruptData(format!("sqlite open: {e}")))?;

    let get_meta = |k: &str| -> Result<Vec<u8>, PackError> {
        conn.query_row("SELECT v FROM meta WHERE k = ?1", params![k], |r| r.get(0))
            .map_err(|e| PackError::CorruptData(format!("missing sqlite meta {k}: {e}")))
    };

    let tcodec_b = get_meta("tables_codec")?;
    let tcodec_id = std::str::from_utf8(&tcodec_b).map_err(|_| PackError::InvalidUtf8)?;
    let raw_len_b = get_meta("tables_raw_len")?;
    if raw_len_b.len() != 8 {
        return Err(PackError::CorruptData("bad tables_raw_len".into()));
    }
    let tables_raw_len = u64::from_le_bytes(raw_len_b.try_into().unwrap()) as usize;
    let sha_b = get_meta("tables_sha256")?;
    if sha_b.len() != 32 {
        return Err(PackError::CorruptData("bad tables_sha256".into()));
    }
    let mut expected_sha = [0u8; 32];
    expected_sha.copy_from_slice(&sha_b);
    let tables_comp = get_meta("tables_blob")?;

    let mut stmt = conn
        .prepare("SELECT id, method, raw_len, sha256, data FROM blocks ORDER BY id")
        .map_err(|e| PackError::CorruptData(format!("sqlite blocks query: {e}")))?;
    let rows = stmt
        .query_map([], |r| {
            let id: i64 = r.get(0)?;
            let method: String = r.get(1)?;
            let raw_len: i64 = r.get(2)?;
            let sha_v: Vec<u8> = r.get(3)?;
            let data: Vec<u8> = r.get(4)?;
            Ok((id, method, raw_len, sha_v, data))
        })
        .map_err(|e| PackError::CorruptData(format!("sqlite blocks rows: {e}")))?;

    let mut blocks = Vec::new();
    for row in rows {
        let (id, method, raw_len, sha_v, data) =
            row.map_err(|e| PackError::CorruptData(format!("sqlite block row: {e}")))?;
        if sha_v.len() != 32 {
            return Err(PackError::CorruptData("bad block sha256 len".into()));
        }
        let mut sha = [0u8; 32];
        sha.copy_from_slice(&sha_v);
        blocks.push(BlockRow {
            id: id as u32,
            method: method.into(),
            raw_len: raw_len as u32,
            sha256: sha,
            data,
        });
    }

    let tcodec = codecs.get(tcodec_id)?;
    let tables_raw = tcodec.decompress(&tables_comp, tables_raw_len, limits)?;
    if sha256_bytes(&tables_raw) != expected_sha {
        return Err(PackError::CorruptData(
            "sqlite tables SHA-256 mismatch".into(),
        ));
    }
    PackTables::decode_tables_blob(&tables_raw, blocks, limits)
}

fn open_reader(store_path: &Path) -> Result<PackReader, String> {
    let mut header = [0u8; 16];
    {
        let mut f = fs::File::open(store_path).map_err(|e| e.to_string())?;
        let n = f.read(&mut header).map_err(|e| e.to_string())?;
        if n < 12 {
            return Err("store file too small".into());
        }
    }
    let codecs = build_codecs_from_env();
    let limits = Limits::default();
    if &header == b"SQLite format 3\0" {
        let tables = read_sqlite_store(store_path, &codecs, &limits).map_err(|e| e.to_string())?;
        PackReader::from_tables_with(tables, codecs, StageRegistry::default(), limits)
            .map_err(|e| e.to_string())
    } else {
        let src: Arc<dyn PackByteSource> = Arc::new(FileByteSource::open(store_path)?);
        PackReader::from_flat_source_with(src, codecs, StageRegistry::default(), limits)
            .map_err(|e| e.to_string())
    }
}

fn build_codecs_from_env() -> CodecRegistry {
    let zstd_lvl = std::env::var("LTXP_ZSTD_LEVEL")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(19);
    let xz_lvl = std::env::var("LTXP_XZ_LEVEL")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(9);
    let xz_ext = std::env::var("LTXP_XZ_EXTREME")
        .map(|v| v != "0" && v != "false")
        .unwrap_or(true);
    CodecRegistry::with_defaults(zstd_lvl, xz_lvl, xz_ext)
}

fn build_options_from_env() -> PackOptions {
    let mut opts = match std::env::var("LTXP_PROFILE").as_deref() {
        Ok("live") => PackOptions::live(),
        _ => PackOptions::archive(),
    };
    if let Ok(c) = std::env::var("LTXP_CODEC") {
        opts.block_codec = match c.as_str() {
            "zstd" | "zstd/1" => CODEC_ZSTD_1.to_string(),
            "xz" | "xz/1" => CODEC_XZ_1.to_string(),
            other => other.to_string(),
        };
        opts.meta_codec = opts.block_codec.clone();
    }
    if let Ok(kb) = std::env::var("LTXP_BLOCK_KB")
        && let Ok(v) = kb.parse::<usize>()
    {
        opts.block_target_bytes = v * 1024;
    }
    if std::env::var("LTXP_PROFILE").as_deref() == Ok("live") {
        opts.profile = PackProfile::Live;
    }
    opts
}

fn collect_sorted_files(corpus_dir: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        if e.file_type().map_err(|e| e.to_string())?.is_file() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn cmd_pack(corpus_dir: &Path, store_path: &Path) -> Result<(), String> {
    let t0 = Instant::now();
    let names = collect_sorted_files(corpus_dir)?;
    let opts = build_options_from_env();
    let codecs = build_codecs_from_env();
    let meta_codec_id = opts.meta_codec.clone();
    let mut builder = PackBuilder::with_codecs(opts, build_codecs_from_env());

    for name in &names {
        let bytes = fs::read(corpus_dir.join(name)).map_err(|e| e.to_string())?;
        builder.add_object(bytes);
    }

    let use_flat = std::env::var("LTXP_FORMAT").as_deref() == Ok("flat");
    let (tables, stats) = builder.build_tables().map_err(|e| e.to_string())?;
    if use_flat {
        let flat = tables
            .to_flat_bytes(&meta_codec_id, &codecs)
            .map_err(|e| e.to_string())?;
        fs::write(store_path, &flat).map_err(|e| e.to_string())?;
    } else {
        write_sqlite_store(store_path, &tables, &meta_codec_id, &codecs)?;
    }

    let store_sz = fs::metadata(store_path).map(|m| m.len()).unwrap_or(0);
    let ratio = stats.raw_bytes as f64 / store_sz.max(1) as f64;
    eprintln!(
        "ltxp pack: objects={} raw={} B store={} B ratio={:.2}x blocks={} elapsed={:.2}s",
        stats.total_objects,
        stats.raw_bytes,
        store_sz,
        ratio,
        stats.num_blocks,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn cmd_bench(corpus_dir: &Path) -> Result<(), String> {
    let names = collect_sorted_files(corpus_dir)?;
    let store_path = std::env::temp_dir().join(format!("ltxp-bench-{}.sqlite", std::process::id()));
    cmd_pack(corpus_dir, &store_path)?;
    let store_sz = fs::metadata(&store_path).map(|m| m.len()).unwrap_or(0);

    let mut raw_total = 0usize;
    let mut shas = Vec::with_capacity(names.len());
    let mut expected_unique: HashSet<[u8; 32]> = HashSet::with_capacity(names.len());
    for name in &names {
        let bytes = fs::read(corpus_dir.join(name)).map_err(|e| e.to_string())?;
        raw_total += bytes.len();
        let sha = sha256_bytes(&bytes);
        expected_unique.insert(sha);
        shas.push(sha);
    }

    let mut reader = open_reader(&store_path)?;
    let t_unpack = Instant::now();
    let mut verified_shas: HashSet<[u8; 32]> = HashSet::with_capacity(expected_unique.len());
    reader
        .for_each_object(None, |sha, bytes| {
            let actual = sha256_bytes(&bytes);
            if actual != sha {
                return Err(PackError::ObjectDigestMismatch {
                    expected: sha,
                    actual,
                });
            }
            verified_shas.insert(sha);
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let unpack_ms = t_unpack.elapsed().as_secs_f64() * 1000.0;
    if verified_shas != expected_unique {
        return Err(format!(
            "SHA-256 verification mismatch: verified {} of {} unique corpus objects",
            verified_shas.len(),
            expected_unique.len()
        ));
    }

    // Measure cold read latency (fresh cache per read) and warm read latency
    let sample_n = shas.len().min(32);
    let mut cold_ms_sum = 0.0;
    for sha in shas.iter().take(sample_n) {
        reader.reset_decode_cache();
        let t = Instant::now();
        let bytes = reader.get(sha, None).map_err(|e| e.to_string())?;
        if sha256_bytes(&bytes) != *sha {
            return Err("cold read SHA-256 mismatch".into());
        }
        cold_ms_sum += t.elapsed().as_secs_f64() * 1000.0;
    }
    let cold_avg_ms = cold_ms_sum / sample_n.max(1) as f64;

    let t_warm = Instant::now();
    let warm_items = reader
        .get_many(&shas[..sample_n], None)
        .map_err(|e| e.to_string())?;
    for (sha, bytes) in &warm_items {
        if sha256_bytes(bytes) != *sha {
            return Err("warm read SHA-256 mismatch".into());
        }
    }
    let warm_avg_ms = t_warm.elapsed().as_secs_f64() * 1000.0 / sample_n.max(1) as f64;

    let _ = fs::remove_file(&store_path);
    println!(
        "ltxp bench: objects={} unique={} raw={} B store={} B ratio={:.2}x unpack={:.2}ms cold_read_avg={:.3}ms warm_read_avg={:.3}ms verified_all_sha256={}/{} lossless=true",
        shas.len(),
        expected_unique.len(),
        raw_total,
        store_sz,
        raw_total as f64 / store_sz.max(1) as f64,
        unpack_ms,
        cold_avg_ms,
        warm_avg_ms,
        verified_shas.len(),
        expected_unique.len(),
    );
    Ok(())
}

fn parse_sha32(s: &str) -> Result<[u8; 32], String> {
    let v = hex::decode(s).map_err(|e| e.to_string())?;
    if v.len() != 32 {
        return Err("sha256 must be 64 hex chars".into());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    Ok(out)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: ltxp <pack|unpack|getmany|get|search|bench> ...");
        std::process::exit(2);
    }
    let res: Result<(), String> = match args[1].as_str() {
        "pack" => {
            if args.len() < 4 {
                Err("usage: ltxp pack <corpus_dir> <store>".into())
            } else {
                cmd_pack(Path::new(&args[2]), Path::new(&args[3]))
            }
        }
        "bench" => {
            if args.len() < 3 {
                Err("usage: ltxp bench <corpus_dir>".into())
            } else {
                cmd_bench(Path::new(&args[2]))
            }
        }
        "unpack" => {
            if args.len() < 4 {
                Err("usage: ltxp unpack <store> <out_dir>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|mut reader| {
                    let out_dir = Path::new(&args[3]);
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let items = reader.unpack_all(None).map_err(|e| e.to_string())?;
                    for (sha, bytes) in items {
                        fs::write(out_dir.join(hex::encode(sha)), bytes)
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
            }
        }
        "getmany" => {
            if args.len() < 5 {
                Err("usage: ltxp getmany <store> <hashes_file> <out_dir>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|mut reader| {
                    let t0 = Instant::now();
                    let list = fs::read_to_string(&args[3]).map_err(|e| e.to_string())?;
                    let shas: Result<Vec<[u8; 32]>, String> =
                        list.split_whitespace().map(parse_sha32).collect();
                    let shas = shas?;
                    let out_dir = Path::new(&args[4]);
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let items = reader.get_many(&shas, None).map_err(|e| e.to_string())?;
                    for (sha, bytes) in &items {
                        fs::write(out_dir.join(hex::encode(sha)), bytes)
                            .map_err(|e| e.to_string())?;
                    }
                    let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / items.len().max(1) as f64;
                    eprintln!(
                        "ltxp getmany: count={} avg_read={:.3}ms",
                        items.len(),
                        avg_ms
                    );
                    Ok(())
                })
            }
        }
        "get" => {
            if args.len() < 4 {
                Err("usage: ltxp get <store> <sha256>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|mut reader| {
                    let sha = parse_sha32(&args[3])?;
                    let bytes = reader.get(&sha, None).map_err(|e| e.to_string())?;
                    std::io::stdout()
                        .lock()
                        .write_all(&bytes)
                        .map_err(|e| e.to_string())
                })
            }
        }
        "search" => {
            if args.len() < 4 {
                Err("usage: ltxp search <store> <literal>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|mut reader| {
                    let hits = reader
                        .search(args[3].as_bytes(), None)
                        .map_err(|e| e.to_string())?;
                    let mut out = std::io::stdout().lock();
                    for sha in hits {
                        writeln!(out, "{}", hex::encode(sha)).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
            }
        }
        other => Err(format!("unknown subcommand: {other}")),
    };
    if let Err(e) = res {
        eprintln!("ltxp error: {e}");
        std::process::exit(1);
    }
}
