//! Harness-compatible LTXP v2 CLI example built purely on `llmtxt_core::pack` (T853 / T868).
//!
//! Supports the full `bench/compression-challenge/harness.py` contract:
//!   ltxp pack    <corpus_dir> <store>
//!   ltxp unpack  <store> <out_dir>
//!   ltxp getmany <store> <hashes_file> <out_dir>
//!   ltxp get     <store> <sha256>
//!   ltxp search  <store> <literal>
//!
//! Modes (configured via environment variables):
//! - Default (standalone, Cleo Docs source of truth): self-contained single-file SQLite store,
//!   zero external dependencies, `zstd/1` (default) or `xz/1` (optional `pack-xz` feature).
//! - Flat-file backend: `LTXP_FORMAT=flat` writes raw `LTXPACK2 ... LTXPEND2` bytes.
//! - Experimental external-source mode (OFF by default): explicitly setting
//!   `LTXP_EXPERIMENTAL_GIT_REPO` + `LTXP_EXPERIMENTAL_GIT_MAP` (or legacy `LTXP_GIT_REPO` /
//!   `LTXP_GIT_MAP`) attaches a read-only external `Source` for benchmark comparison only.

use llmtxt_core::pack::{
    BlockRow, CODEC_XZ_1, CODEC_ZSTD_1, CodecRegistry, Limits, PackBuilder, PackError, PackOptions,
    PackProfile, PackReader, PackTables, SearchIndexConfig, Source, SourceError, StageRegistry,
    sha256_bytes,
};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Tag byte for raw 20-byte git blob OID locator.
const GIT_LOC_RAW_OID: u8 = 0x00;
/// Tag byte for LEB128 varint index into sorted `git ls-tree -r <base_commit>` blob list.
const GIT_LOC_TREE_IDX: u8 = 0x01;

/// Read-only git external [`Source`] supporting both raw 20-byte OIDs and pinned tree indices.
struct GitSource {
    repo: PathBuf,
    base_commit: Option<[u8; 20]>,
    base_tree_blobs: OnceLock<Result<Vec<[u8; 20]>, SourceError>>,
}

impl GitSource {
    fn new(repo: PathBuf, base_commit: Option<[u8; 20]>) -> Self {
        Self {
            repo,
            base_commit,
            base_tree_blobs: OnceLock::new(),
        }
    }

    fn resolve_locator(&self, kind: &str, locator: &[u8]) -> Result<[u8; 20], SourceError> {
        if kind != "git" {
            return Err(SourceError::NotFound(format!(
                "unsupported source kind: {kind}"
            )));
        }
        let (&tag, rest) = locator
            .split_first()
            .ok_or_else(|| SourceError::Backend("empty git locator".into()))?;
        match tag {
            GIT_LOC_RAW_OID => {
                if rest.len() != 20 {
                    return Err(SourceError::Backend("invalid raw git OID length".into()));
                }
                let mut oid = [0u8; 20];
                oid.copy_from_slice(rest);
                Ok(oid)
            }
            GIT_LOC_TREE_IDX => {
                let idx = decode_varint(rest)? as usize;
                let tree = self
                    .base_tree_blobs
                    .get_or_init(|| {
                        let commit = self.base_commit.ok_or_else(|| {
                            SourceError::Unreachable(
                                "pack uses pinned git tree index without git_base_commit metadata"
                                    .into(),
                            )
                        })?;
                        git_ls_tree_blobs(&self.repo, &commit)
                    })
                    .as_ref()
                    .map_err(|e| e.clone())?;
                tree.get(idx).copied().ok_or_else(|| {
                    SourceError::Unreachable(format!(
                        "pinned git tree index {idx} out of range (tree size {})",
                        tree.len()
                    ))
                })
            }
            other => Err(SourceError::Backend(format!(
                "unknown git locator tag 0x{other:02x}"
            ))),
        }
    }
}

impl Source for GitSource {
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError> {
        let mut res = self.fetch_batch(&[(kind, locator)])?;
        res.pop()
            .ok_or_else(|| SourceError::Backend("empty batch response".into()))
    }

    fn fetch_batch(&self, requests: &[(&str, &[u8])]) -> Result<Vec<Vec<u8>>, SourceError> {
        let mut oids = Vec::with_capacity(requests.len());
        for &(kind, loc) in requests {
            oids.push(self.resolve_locator(kind, loc)?);
        }
        git_cat_file_batch(&self.repo, &oids)
    }
}

fn git_rev_parse(repo: &Path, rev: &str) -> Result<[u8; 20], SourceError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("rev-parse")
        .arg(rev)
        .output()
        .map_err(|e| SourceError::Backend(format!("git rev-parse: {e}")))?;
    if !out.status.success() {
        return Err(SourceError::Unreachable(format!(
            "git rev-parse {rev} failed"
        )));
    }
    let hex_str = String::from_utf8(out.stdout)
        .map_err(|_| SourceError::Backend("non-utf8 rev-parse output".into()))?;
    parse_oid20(hex_str.trim())
}

fn git_ls_tree_blobs(repo: &Path, commit: &[u8; 20]) -> Result<Vec<[u8; 20]>, SourceError> {
    let commit_hex = hex::encode(commit);
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("ls-tree")
        .arg("-r")
        .arg(&commit_hex)
        .output()
        .map_err(|e| SourceError::Backend(format!("git ls-tree: {e}")))?;
    if !out.status.success() {
        return Err(SourceError::Unreachable(format!(
            "pinned git commit {commit_hex} is not reachable in {:?}",
            repo
        )));
    }
    let mut oids = Vec::with_capacity(14_000);
    for line in out.stdout.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let tab = line.iter().position(|&b| b == b'\t').unwrap_or(line.len());
        let mut parts = line[..tab].split(|&b| b == b' ');
        let _mode = parts.next();
        let kind = parts.next();
        let oid = parts.next();
        if kind == Some(b"blob")
            && let Some(oid_b) = oid
            && let Ok(s) = std::str::from_utf8(oid_b)
            && s.len() == 40
        {
            oids.push(parse_oid20(s)?);
        }
    }
    oids.sort_unstable();
    oids.dedup();
    Ok(oids)
}

fn git_cat_file_batch(repo: &Path, oids: &[[u8; 20]]) -> Result<Vec<Vec<u8>>, SourceError> {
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
        .map_err(|e| SourceError::Backend(format!("spawn git cat-file --batch: {e}")))?;

    let mut stdin = child.stdin.take().unwrap();
    let mut input = Vec::with_capacity(oids.len() * 41);
    for oid in oids {
        input.extend_from_slice(hex::encode(oid).as_bytes());
        input.push(b'\n');
    }
    let writer = std::thread::spawn(move || stdin.write_all(&input));

    let mut reader = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    let mut blobs = Vec::with_capacity(oids.len());
    let mut hdr = String::new();
    for _ in 0..oids.len() {
        hdr.clear();
        let n = reader
            .read_line(&mut hdr)
            .map_err(|e| SourceError::Backend(format!("cat-file read hdr: {e}")))?;
        if n == 0 {
            return Err(SourceError::Backend(
                "unexpected EOF from git cat-file".into(),
            ));
        }
        let mut parts = hdr.split_whitespace();
        let oid_s = parts.next().unwrap_or("");
        let kind = parts.next().unwrap_or("");
        let sz_s = parts.next().unwrap_or("0");
        if kind == "missing" {
            return Err(SourceError::NotFound(format!("git blob {oid_s}")));
        }
        let sz: usize = sz_s
            .parse()
            .map_err(|_| SourceError::Backend(format!("bad git size: {sz_s}")))?;
        let mut buf = vec![0u8; sz];
        reader
            .read_exact(&mut buf)
            .map_err(|e| SourceError::Backend(format!("cat-file read body: {e}")))?;
        let mut nl = [0u8; 1];
        reader
            .read_exact(&mut nl)
            .map_err(|e| SourceError::Backend(format!("cat-file read nl: {e}")))?;
        blobs.push(buf);
    }

    writer
        .join()
        .map_err(|_| SourceError::Backend("git stdin writer panicked".into()))?
        .map_err(|e| SourceError::Backend(format!("git stdin write: {e}")))?;
    let status = child
        .wait()
        .map_err(|e| SourceError::Backend(format!("git wait: {e}")))?;
    if !status.success() {
        return Err(SourceError::Backend(format!(
            "git cat-file exited with {status}"
        )));
    }
    Ok(blobs)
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
                        &b.method,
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
            method,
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

fn open_reader(store_path: &Path) -> Result<(PackReader, Option<GitSource>), String> {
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
    let reader = if &header == b"SQLite format 3\0" {
        let tables = read_sqlite_store(store_path, &codecs, &limits).map_err(|e| e.to_string())?;
        PackReader::from_tables_with(tables, codecs, StageRegistry::default(), limits)
            .map_err(|e| e.to_string())?
    } else {
        let bytes = fs::read(store_path).map_err(|e| e.to_string())?;
        PackReader::from_flat_with(&bytes, codecs, StageRegistry::default(), limits)
            .map_err(|e| e.to_string())?
    };

    let git_repo = std::env::var("LTXP_EXPERIMENTAL_GIT_REPO")
        .or_else(|_| std::env::var("LTXP_GIT_REPO"))
        .or_else(|_| std::env::var("SELF_INDEX_GIT_REPO"))
        .ok()
        .map(PathBuf::from);
    let base_commit = reader.meta_get("git_base_commit").and_then(|b| {
        if b.len() == 20 {
            let mut c = [0u8; 20];
            c.copy_from_slice(b);
            Some(c)
        } else {
            None
        }
    });
    let source = git_repo.map(|r| GitSource::new(r, base_commit));
    Ok((reader, source))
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
    if let Ok(m) = std::env::var("LTXP_EXT_SEARCH") {
        opts.external_search = match m.as_str() {
            "none" | "0" => SearchIndexConfig::disabled(),
            "compact" => SearchIndexConfig::compact(),
            "default" => SearchIndexConfig::default(),
            _ => opts.external_search,
        };
    }
    if std::env::var("LTXP_PROFILE").as_deref() == Ok("live") {
        opts.profile = PackProfile::Live;
    }
    opts
}

fn cmd_pack(corpus_dir: &Path, store_path: &Path) -> Result<(), String> {
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(corpus_dir).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        if e.file_type().map_err(|e| e.to_string())?.is_file() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();

    let git_repo = std::env::var("LTXP_EXPERIMENTAL_GIT_REPO")
        .or_else(|_| std::env::var("LTXP_GIT_REPO"))
        .or_else(|_| std::env::var("SELF_INDEX_GIT_REPO"))
        .ok()
        .map(PathBuf::from);
    let git_map_path = std::env::var("LTXP_EXPERIMENTAL_GIT_MAP")
        .or_else(|_| std::env::var("LTXP_GIT_MAP"))
        .or_else(|_| std::env::var("SELF_INDEX_GIT_MAP"))
        .ok()
        .map(PathBuf::from);

    let opts = build_options_from_env();
    let codecs = build_codecs_from_env();
    let meta_codec_id = opts.meta_codec.clone();
    let mut builder = PackBuilder::with_codecs(opts, build_codecs_from_env());

    if let (Some(repo), Some(map_tsv)) = (git_repo, git_map_path) {
        let git_map = load_git_map_tsv(&map_tsv)?;
        let base_commit = git_rev_parse(&repo, "origin/main").map_err(|e| e.to_string())?;
        let base_tree = git_ls_tree_blobs(&repo, &base_commit).map_err(|e| e.to_string())?;
        builder.add_meta("git_base_commit", base_commit.to_vec());

        let mut git_oids = Vec::new();
        let mut packed_names = Vec::new();
        for name in names {
            if let Some(&oid) = git_map.get(&name) {
                git_oids.push(oid);
            } else {
                packed_names.push(name);
            }
        }
        let git_blobs = git_cat_file_batch(&repo, &git_oids).map_err(|e| e.to_string())?;
        for (oid, blob) in git_oids.into_iter().zip(git_blobs) {
            let mut loc = Vec::with_capacity(21);
            if let Ok(ti) = base_tree.binary_search(&oid) {
                loc.push(GIT_LOC_TREE_IDX);
                encode_varint(ti as u32, &mut loc);
            } else {
                loc.push(GIT_LOC_RAW_OID);
                loc.extend_from_slice(&oid);
            }
            builder.add_external_object("git", loc, blob);
        }
        for name in packed_names {
            let bytes = fs::read(corpus_dir.join(&name)).map_err(|e| e.to_string())?;
            builder.add_object(bytes);
        }
    } else {
        for name in names {
            let bytes = fs::read(corpus_dir.join(&name)).map_err(|e| e.to_string())?;
            builder.add_object(bytes);
        }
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
    if std::env::var("LTXP_VERBOSE").is_ok() {
        let store_sz = fs::metadata(store_path).map(|m| m.len()).unwrap_or(0);
        eprintln!(
            "ltxp packed {} objs (packed={}, ext={}, borrowed={} chunks/{} B, blocks={}) -> {} B ({:.2}x)",
            stats.total_objects,
            stats.packed_objects,
            stats.external_objects,
            stats.borrowed_external_chunks,
            stats.borrowed_external_bytes,
            stats.num_blocks,
            store_sz,
            stats.raw_bytes as f64 / store_sz.max(1) as f64
        );
    }
    Ok(())
}

fn load_git_map_tsv(path: &Path) -> Result<HashMap<String, [u8; 20]>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut map = HashMap::with_capacity(5000);
    for line in text.lines() {
        let mut it = line.split('\t');
        if let (Some(sha), Some(oid)) = (it.next(), it.next())
            && sha.len() == 64
            && oid.len() == 40
        {
            map.insert(
                sha.to_string(),
                parse_oid20(oid).map_err(|e| e.to_string())?,
            );
        }
    }
    Ok(map)
}

fn parse_oid20(s: &str) -> Result<[u8; 20], SourceError> {
    let v = hex::decode(s).map_err(|e| SourceError::Backend(format!("bad git oid: {e}")))?;
    if v.len() != 20 {
        return Err(SourceError::Backend("git oid must be 20 bytes".into()));
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&v);
    Ok(out)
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

fn encode_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn decode_varint(data: &[u8]) -> Result<u32, SourceError> {
    let mut res = 0u32;
    let mut shift = 0u32;
    for &b in data {
        res |= ((b & 0x7F) as u32) << shift;
        if b < 0x80 {
            return Ok(res);
        }
        shift += 7;
        if shift >= 35 {
            break;
        }
    }
    Err(SourceError::Backend("invalid git tree index varint".into()))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: ltxp <pack|unpack|getmany|get|search> ...");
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
        "unpack" => {
            if args.len() < 4 {
                Err("usage: ltxp unpack <store> <out_dir>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|(mut reader, src)| {
                    let out_dir = Path::new(&args[3]);
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let items = reader
                        .unpack_all(src.as_ref().map(|s| s as &dyn Source))
                        .map_err(|e| e.to_string())?;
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
                open_reader(Path::new(&args[2])).and_then(|(mut reader, src)| {
                    let list = fs::read_to_string(&args[3]).map_err(|e| e.to_string())?;
                    let shas: Result<Vec<[u8; 32]>, String> =
                        list.split_whitespace().map(parse_sha32).collect();
                    let shas = shas?;
                    let out_dir = Path::new(&args[4]);
                    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                    let items = reader
                        .get_many(&shas, src.as_ref().map(|s| s as &dyn Source))
                        .map_err(|e| e.to_string())?;
                    for (sha, bytes) in items {
                        fs::write(out_dir.join(hex::encode(sha)), bytes)
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })
            }
        }
        "get" => {
            if args.len() < 4 {
                Err("usage: ltxp get <store> <sha256>".into())
            } else {
                open_reader(Path::new(&args[2])).and_then(|(mut reader, src)| {
                    let sha = parse_sha32(&args[3])?;
                    let bytes = reader
                        .get(&sha, src.as_ref().map(|s| s as &dyn Source))
                        .map_err(|e| e.to_string())?;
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
                open_reader(Path::new(&args[2])).and_then(|(mut reader, src)| {
                    let hits = reader
                        .search(args[3].as_bytes(), src.as_ref().map(|s| s as &dyn Source))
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
