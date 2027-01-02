//! Measure what packing a document store would save. Prints totals only, no names or hashes.
//!
//!   measure_store <folder> <list.tsv>
//!
//! The folder holds files named by their SHA-256, also in subfolders of two letters. Each line
//! of the list is `document TAB order TAB sha256`, where order is a number. Nothing is written.

use llmtxt_core::pack::{PackBuilder, PackOptions, PackReader, sha256_bytes};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;
use std::{env, fs};

type Failure = Box<dyn std::error::Error>;

fn find(folder: &Path, files: &mut HashMap<String, std::path::PathBuf>) -> Result<(), Failure> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            find(&path, files)?;
        } else if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
            files.insert(name.to_ascii_lowercase(), path);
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

    let mut documents: BTreeMap<String, Vec<(u64, String)>> = BTreeMap::new();
    for line in fs::read_to_string(list)?
        .lines()
        .filter(|line| !line.is_empty())
    {
        let fields: Vec<&str> = line.split('\t').collect();
        let [document, order, hash] = fields[..] else {
            return Err("a line of the list does not have three fields".into());
        };
        let revision = (order.parse()?, hash.to_ascii_lowercase());
        documents.entry(document.into()).or_default().push(revision);
    }

    let mut contents: HashMap<String, Vec<u8>> = HashMap::new();
    let (mut revisions, mut missing, mut damaged) = (0, 0, 0);
    let (mut all_bytes, mut first_bytes) = (0, 0);
    for history in documents.values_mut() {
        history.sort();
        history.retain(|(_, hash)| {
            let known = contents.contains_key(hash);
            let read = || files.get(hash).and_then(|path| fs::read(path).ok());
            let Some(bytes) = (if known { None } else { read() }) else {
                missing += usize::from(!known);
                return known;
            };
            if hex::encode(sha256_bytes(&bytes)) != *hash {
                damaged += 1;
                return false;
            }
            contents.insert(hash.clone(), bytes);
            true
        });
        revisions += history.len();
        let sizes = history.iter().map(|(_, hash)| contents[hash].len());
        all_bytes += sizes.clone().sum::<usize>();
        first_bytes += sizes.clone().next().unwrap_or(0);
    }
    let distinct: usize = contents.values().map(Vec::len).sum();
    println!("documents\t{}", documents.len());
    println!("revisions\t{revisions}");
    println!("files_missing\t{missing}\nfiles_damaged\t{damaged}");
    println!("bytes_all_revisions\t{all_bytes}");
    println!("bytes_first_revisions\t{first_bytes}");
    println!(
        "distinct_files\t{}\nbytes_distinct\t{distinct}",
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
        for (number, history) in documents.values().enumerate() {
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
                    number.to_string(),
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
            let found = reader.get(&wanted, None)?;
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
        PackReader::from_flat(&pack)?.for_each_object(None, |sha, bytes| {
            exact += usize::from(
                contents
                    .get(&hex::encode(sha))
                    .is_some_and(|file| *file == bytes),
            );
            Ok(())
        })?;
        println!("{name}_read_all_ms\t{}", started.elapsed().as_millis());
        println!("{name}_exact\t{exact} of {}", contents.len());
        if exact != contents.len() {
            return Err("not every record came back exactly".into());
        }
    }
    Ok(())
}
