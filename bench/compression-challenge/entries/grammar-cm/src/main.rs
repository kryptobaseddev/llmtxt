use ppmd_rust::Ppmd7Encoder;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Write},
    path::Path,
    time::Instant,
};
use zstd::zstd_safe::CParameter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Bytes = Vec<u8>;

fn zstd(data: &[u8], level: i32) -> Result<Bytes> {
    let mut enc = zstd::bulk::Compressor::new(level)?;
    enc.set_parameter(CParameter::WindowLog(27))?;
    Ok(enc.compress(data)?)
}

fn ppm_mem(n: usize) -> u32 {
    if n < 4 << 20 {
        128 << 20
    } else {
        768 << 20
    }
}

fn ppmd(data: &[u8], order: u32) -> Result<Bytes> {
    let mut enc = Ppmd7Encoder::new(Vec::new(), order, ppm_mem(data.len()))?;
    enc.write_all(data)?;
    Ok(enc.finish(false)?)
}

struct Doc {
    hash: [u8; 32],
    data: Bytes,
    json: bool,
}

fn read(dir: &Path) -> Result<Vec<Doc>> {
    let mut docs = vec![];
    for file in fs::read_dir(dir)? {
        let file = file?;
        let data = fs::read(file.path())?;
        let hash = Sha256::digest(&data).into();
        if file.file_name().to_str() != Some(&hex::encode(hash)) || data.contains(&0) {
            return Err("expected SHA-256 named text files without NUL".into());
        }
        let json = matches!(
            data.iter().find(|c| !c.is_ascii_whitespace()),
            Some(b'[' | b'{')
        );
        docs.push(Doc { hash, data, json });
    }
    docs.sort_unstable_by_key(|d| d.hash);
    Ok(docs)
}

// Sample 16-byte shingles irrespective of line boundaries, even in minified JSON.
fn sketch(d: &Doc) -> Vec<u32> {
    let mut samples = vec![];
    let mut h = 0u32;
    for &b in &d.data {
        h = (h << 2).wrapping_add((b as u32).wrapping_mul(0x9e3779b9));
        let s = h.wrapping_mul(0x85ebca6b);
        if s < 1 << 26 {
            samples.push(s)
        }
    }
    samples.sort_unstable();
    samples.dedup();
    samples.truncate(96);
    samples
}

fn cluster(docs: &mut [Doc]) {
    let mut bins = std::collections::HashMap::<u32, Vec<usize>>::new();
    let samples: Vec<_> = docs.iter().map(sketch).collect();
    for (i, list) in samples.iter().enumerate() {
        for h in list {
            bins.entry(*h).or_default().push(i);
        }
    }
    let mut todo: Vec<_> = (0..docs.len()).collect();
    todo.sort_by_key(|&i| (docs[i].json, docs[i].data.len()));
    let mut rank = vec![usize::MAX; docs.len()];
    let mut scores = vec![0; docs.len()];
    let mut pos = 0;
    while let Some(mut i) = todo.pop() {
        while rank[i] == usize::MAX {
            rank[i] = pos;
            pos += 1;
            scores.fill(0);
            let mut best = 0;
            let mut next = i;
            for h in &samples[i] {
                let group = &bins[h];
                if group.len() > 256 {
                    continue;
                }
                for &j in group {
                    if rank[j] != usize::MAX || docs[i].json != docs[j].json {
                        continue;
                    }
                    scores[j] += 1;
                    let score = scores[j] * 10000 / (samples[i].len() + samples[j].len());
                    if score > best {
                        best = score;
                        next = j;
                    }
                }
            }
            i = next;
        }
    }
    let order: std::collections::HashMap<_, _> =
        docs.iter().zip(rank).map(|(d, r)| (d.hash, r)).collect();
    docs.sort_unstable_by_key(|d| order[&d.hash]);
}

mod mix;
mod predict;

fn probe(docs: &[Doc], quick: bool) -> Result<()> {
    for json in [false, true] {
        let data: Bytes = docs
            .iter()
            .filter(|d| d.json == json)
            .flat_map(|d| d.data.iter().copied())
            .collect();
        let start = Instant::now();
        let (body, lens) = predict::encode(&data);
        eprintln!(
            "json {json} bytes {} literals {} lengths {} {:?}",
            data.len(),
            body.len(),
            lens.len(),
            start.elapsed()
        );
        let start = Instant::now();
        assert!(predict::decode(&body, &lens, data.len())? == data);
        eprintln!("replay {:?}", start.elapsed());
        for (name, stream) in [("literals", &body), ("lengths", &lens), ("raw", &data)] {
            for order in if quick {
                vec![0, 12]
            } else {
                vec![0, 8, 12, 16, 24, 32, 1, 2]
            } {
                if order == 1 && name == "raw" {
                    continue;
                }
                let start = Instant::now();
                let code = match order {
                    0 => zstd(stream, if quick { 12 } else { 22 })?,
                    1 => mix::code::<false>(stream, stream.len())?,
                    2 => xz(stream)?,
                    _ => ppmd(stream, order)?,
                };
                eprintln!(
                    "{json} {name} {order} {} {} {:?}",
                    stream.len(),
                    code.len(),
                    start.elapsed()
                );
            }
        }
    }
    Ok(())
}

fn xz(data: &[u8]) -> Result<Bytes> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("xz")
        .args(["-c", "-9e", "-T1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let result = std::thread::scope(|s| {
        let input = s.spawn(move || stdin.write_all(data));
        let output = child.wait_with_output()?;
        input.join().unwrap()?;
        Ok::<_, std::io::Error>(output)
    })?;
    if !result.status.success() {
        return Err("xz failed".into());
    }
    Ok(result.stdout)
}

fn main() -> Result<()> {
    let argv: Vec<_> = env::args().collect();
    if argv.len() == 2 && argv[1] == "cm" {
        let mut data = Vec::new();
        std::io::stdin().read_to_end(&mut data)?;
        let encoded = mix::code::<false>(&data, data.len())?;
        if mix::code::<true>(&encoded, data.len())? != data {
            return Err("mixer round trip failed".into());
        }
        println!("{}", encoded.len());
        return Ok(());
    }
    let [_, mode, dir] = &argv[..] else {
        return Err("expected quick|probe CORPUS".into());
    };
    if mode != "quick" && mode != "probe" {
        return Err("expected quick or probe".into());
    }
    let mut docs = read(Path::new(dir))?;
    cluster(&mut docs);
    probe(&docs, mode == "quick")
}
