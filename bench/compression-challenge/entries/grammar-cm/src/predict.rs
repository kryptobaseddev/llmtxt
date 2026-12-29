//! Predict a copy source from already decoded bytes, so the source position is implicit.
//! Keep the most recent four continuations, including continuations inside prior copies.
use super::{Bytes, Result};

const MIN: usize = 16;
type Bucket = [u32; 4];
const BITS: u32 = 23;

fn slot(prefix: &[u8]) -> usize {
    let tail = u64::from_le_bytes(prefix[prefix.len() - 8..].try_into().unwrap());
    (tail.wrapping_mul(0x9e3779b97f4a7c15) >> (64 - BITS)) as usize
}

fn index(table: &mut [Bucket], data: &[u8], start: usize, end: usize) {
    for pos in start.max(8)..end {
        let bin = &mut table[slot(&data[..pos])];
        *bin = [pos as u32, bin[0], bin[1], bin[2]];
    }
}

fn varint(out: &mut Bytes, mut n: usize) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn next(src: &mut &[u8]) -> Result<usize> {
    let mut n = 0u64;
    for shift in (0..35).step_by(7) {
        let (&v, rest) = src.split_first().ok_or("short match length")?;
        *src = rest;
        n |= u64::from(v & 127) << shift;
        if v < 128 {
            return Ok(n.try_into()?);
        }
    }
    Err("invalid match length".into())
}

pub fn encode(data: &[u8]) -> (Bytes, Bytes) {
    let min = MIN;
    let mut table = vec![[0; 4]; 1 << BITS];
    let (mut body, mut lens) = (Vec::new(), Vec::new());
    let mut p = 0;
    while p < data.len() {
        let mut best = 0;
        let mut rank = 0;
        if p >= 8 && data.len() - p >= min {
            for (k, &pos) in table[slot(&data[..p])].iter().enumerate() {
                let q = pos as usize;
                if q == 0 || data[p..p + min] != data[q..q + min] {
                    continue;
                }
                let mut n = min;
                while p + n < data.len() && data[p + n] == data[q + n] {
                    n += 1
                }
                if n > best {
                    best = n;
                    rank = k;
                }
            }
        }
        if best > 0 {
            body.push(0);
            varint(&mut lens, 4 * (best - min) + rank);
        } else {
            body.push(data[p]);
            best = 1;
        }
        index(&mut table, data, p, p + best);
        p += best;
    }
    (body, lens)
}

pub fn decode(body: &[u8], mut lens: &[u8], size: usize) -> Result<Bytes> {
    let mut table = vec![[0; 4]; 1 << BITS];
    let mut out = Vec::with_capacity(size);
    for &b in body {
        let p = out.len();
        if b == 0 {
            if p < 8 {
                return Err("early copy".into());
            }
            let token = next(&mut lens)?;
            let src = table[slot(&out)][token % 4] as usize;
            let len = MIN + token / 4;
            if src == 0 || len > size - p {
                return Err("invalid copy".into());
            }
            for i in src..src + len {
                out.push(out[i]);
            }
        } else {
            if p >= size {
                return Err("extra literal".into());
            }
            out.push(b);
        }
        index(&mut table, &out, p, out.len());
    }
    if !lens.is_empty() || out.len() != size {
        return Err("wrong prediction size".into());
    }
    Ok(out)
}
