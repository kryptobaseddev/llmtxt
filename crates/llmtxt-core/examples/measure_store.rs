//! Measure what packing a document store would save. Prints totals only, no names or hashes.
//!
//!   measure_store <folder> <list.tsv>
//!
//! The folder holds files named by their SHA-256, also in subfolders of two letters. Each line
//! of the list is `document TAB order TAB sha256`, where order is a number. Nothing is written.
//! It ends with an error if a file is missing or damaged, or does not come back exactly.

use llmtxt_core::pack::{PackBuilder, PackOptions, PackReader, sha256_bytes};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::{env, fs};

type Failure = Box<dyn std::error::Error>;

// The errors of the reader name digests, so they are not passed on.
const UNREADABLE: &str = "a record could not be read back";

fn is_hash(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Files by their hash. A name without an ending wins over one with an ending.
fn find(folder: &Path, files: &mut HashMap<String, PathBuf>) -> Result<(), Failure> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            find(&path, files)?;
            continue;
        }
        let text = |part: Option<&OsStr>| part.and_then(OsStr::to_str).map(str::to_ascii_lowercase);
        if let Some(name) = text(path.file_name()).filter(|name| is_hash(name)) {
            files.insert(name, path);
        } else if let Some(stem) = text(path.file_stem()).filter(|stem| is_hash(stem)) {
            files.entry(stem).or_insert(path);
        }
    }
    Ok(())
}

fn main() -> Result<(), Failure> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [folder, list] = args.as_slice() else {
        return Err("usage: measure_store <folder> <list.tsv>".into());
    };
    let mut files = HashMap::new();
    find(Path::new(folder), &mut files)?;

    // A set, so that a line that stands twice counts once.
    let mut documents: BTreeMap<String, BTreeSet<(u64, String)>> = BTreeMap::new();
    for line in fs::read_to_string(list)?.lines() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let [document, order, hash] = fields[..] else {
            return Err("a line of the list does not have three fields".into());
        };
        let hash = hash.to_ascii_lowercase();
        if !is_hash(&hash) {
            return Err("a line of the list has no SHA-256".into());
        }
        let revision = (order.parse()?, hash);
        documents
            .entry(document.into())
            .or_default()
            .insert(revision);
    }

    let mut contents: HashMap<String, Vec<u8>> = HashMap::new();
    let (mut missing, mut damaged) = (0, 0);
    let wanted: BTreeSet<&String> = documents.values().flatten().map(|(_, hash)| hash).collect();
    for hash in wanted {
        match files.get(hash).and_then(|path| fs::read(path).ok()) {
            None => missing += 1,
            Some(bytes) if hex::encode(sha256_bytes(&bytes)) != *hash => damaged += 1,
            Some(bytes) => {
                contents.insert(hash.clone(), bytes);
            }
        }
    }
    let listed: usize = documents.values().map(BTreeSet::len).sum();
    let size = |(_, hash): &(u64, String)| contents.get(hash).map_or(0, Vec::len);
    let first_bytes: usize = documents
        .values()
        .filter_map(BTreeSet::first)
        .map(size)
        .sum();
    let all_bytes: usize = documents.values().flatten().map(size).sum();
    for history in documents.values_mut() {
        history.retain(|(_, hash)| contents.contains_key(hash));
    }
    let revisions: usize = documents.values().map(BTreeSet::len).sum();
    let distinct: usize = contents.values().map(Vec::len).sum();
    println!("documents\t{}", documents.len());
    println!("revisions_listed\t{listed}\nrevisions_measured\t{revisions}");
    println!("files_missing\t{missing}\nfiles_damaged\t{damaged}");
    println!("bytes_all_revisions\t{all_bytes}");
    println!("bytes_first_revisions\t{first_bytes}");
    println!(
        "files_found\t{}\nbytes_distinct\t{distinct}",
        contents.len()
    );

    for level in [3, 19] {
        let started = Instant::now();
        let mut size = 0;
        for bytes in contents.values() {
            size += zstd::bulk::compress(bytes, level)?.len();
        }
        println!("zstd_{level}_each_file\t{size}");
        println!("zstd_{level}_ms\t{}", started.elapsed().as_millis());
    }

    for (name, options) in [
        ("live", PackOptions::live()),
        ("archive", PackOptions::archive()),
    ] {
        let started = Instant::now();
        let mut builder = PackBuilder::new(options);
        for (document, history) in &documents {
            let mut parent = None;
            let mut seen = HashSet::new();
            for (order, hash) in history {
                let mut version = order.to_string();
                if !seen.insert(version.clone()) {
                    version = format!("{version}-{}", seen.len());
                    seen.insert(version.clone());
                }
                builder.add_version(
                    "store",
                    document.clone(),
                    version.clone(),
                    parent.replace(version),
                    "application/octet-stream",
                    contents[hash].clone(),
                );
            }
        }
        let (pack, _) = builder.build_flat()?;
        println!("{name}_bytes\t{}", pack.len());
        println!("{name}_build_ms\t{}", started.elapsed().as_millis());

        // One read from a pack that was just opened, for up to 50 files spread over the store.
        let mut hashes: Vec<&String> = contents.keys().collect();
        hashes.sort();
        let mut times = Vec::new();
        for hash in hashes.iter().step_by(hashes.len().div_ceil(50).max(1)) {
            let mut reader = PackReader::from_flat(&pack)?;
            let wanted = sha256_bytes(&contents[*hash]);
            let started = Instant::now();
            let found = reader.get(&wanted, None).map_err(|_| UNREADABLE)?;
            times.push(started.elapsed().as_micros());
            if found != contents[*hash] {
                return Err("a record came back different".into());
            }
        }
        times.sort_unstable();
        if let Some(median) = times.get(times.len() / 2) {
            println!("{name}_first_read_us_median\t{median}");
            println!("{name}_first_read_us_max\t{}", times[times.len() - 1]);
        }

        let started = Instant::now();
        let mut exact = 0;
        PackReader::from_flat(&pack)?
            .for_each_object(None, |sha, bytes| {
                exact += usize::from(
                    contents
                        .get(&hex::encode(sha))
                        .is_some_and(|file| *file == bytes),
                );
                Ok(())
            })
            .map_err(|_| UNREADABLE)?;
        println!("{name}_read_all_ms\t{}", started.elapsed().as_millis());
        println!("{name}_exact\t{exact} of {}", contents.len());
        if exact != contents.len() {
            return Err("not every record came back exactly".into());
        }
    }
    if missing + damaged > 0 {
        return Err(format!("{missing} files are missing and {damaged} damaged").into());
    }
    Ok(())
}
