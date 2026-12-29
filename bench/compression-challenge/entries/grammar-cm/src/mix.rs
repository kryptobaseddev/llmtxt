//! A bitwise order-N mixer. No floating point or learned assets.
//! Each nibble context holds one byte (two counts) per binary decision.
use super::{Bytes, Result};

const N: usize = 10;

fn tables() -> ([i16; 256], [u8; 512], [u32; 769]) {
    let mut squash = [0; 769];
    let mut odds = 1u64 << 20;
    for i in 0..=384 {
        let p = ((65536u64 << 20) / (odds + (1 << 20))).max(1) as u32;
        squash[384 - i] = p;
        squash[384 + i] = 65536 - p;
        odds += odds >> 5;
    }
    let mut logits = [0; 256];
    let mut next = [0; 512];
    for state in 0..256 {
        let (a, b) = (state >> 4, state & 15);
        let p = ((6 * b + 1) * 65536 / (6 * (a + b) + 2)) as u32;
        logits[state] = squash.partition_point(|&s| s < p) as i16 - 384;
        let age = |n: usize| if n > 5 { 3 + n / 2 } else { n };
        next[state] = ((a + 1).min(15) * 16 + age(b)) as u8;
        next[state + 256] = (age(a) * 16 + (b + 1).min(15)) as u8;
    }
    (logits, next, squash)
}

// The same state machine drives encoding and decoding. Interval high is inclusive.
pub fn code<const DECODE: bool>(src: &[u8], len: usize) -> Result<Bytes> {
    let (logits, next, squash) = tables();
    let mut input = src.iter().copied();
    let mut x = 0u32;
    if DECODE {
        for _ in 0..4 {
            x = (x << 8) | input.next().ok_or("short interval")? as u32;
        }
    }
    let mut out = vec![];
    let (mut lo, mut hi) = (0u32, u32::MAX);
    let bits = if len < 1 << 20 { 18 } else { 23 };
    let mut nodes = vec![[0u8; 16]; 1 << bits];
    let mut weights = [[0i32; N]; 512];
    let mut hist = [0u32; 17];
    let (mut word, mut prev, mut classes) = (0u32, 0u32, 0u32);
    for _ in 0..len {
        let actual = if DECODE {
            0
        } else {
            input.next().ok_or("missing byte")?
        };
        let contexts = [
            0,
            hist[1],
            hist[2],
            hist[3],
            hist[4],
            hist[6],
            hist[10],
            hist[16],
            word ^ prev.rotate_left(7),
            hist[2] ^ classes.rotate_left(11),
        ];
        let mut prefix = 1usize;
        for half in 0..2 {
            let ids: [usize; N] = std::array::from_fn(|j| {
                let h = contexts[j]
                    .wrapping_mul(3137)
                    .wrapping_add((prefix * 16 + j) as u32)
                    .wrapping_mul(0x9e3779b9);
                let idx = (h >> (32 - bits)) as usize;
                let tag = h as u8;
                if nodes[idx][0] != tag {
                    nodes[idx] = [0; 16];
                    nodes[idx][0] = tag;
                }
                idx
            });
            let mut path = 1;
            for bit in 0..4 {
                let states = ids.map(|i| nodes[i][path] as usize);
                let active = states.iter().filter(|&&v| v != 0).count();
                let signals = states.map(|s| logits[s] as i32);
                let ctx = 256 + active * 8 + half * 4 + bit;
                let last = hist[1] as u8 as usize;
                let mut sum = 0;
                for j in 0..N {
                    sum += (weights[last][j] + weights[ctx][j]) * signals[j];
                }
                let prob = squash[((sum >> 12) + 384).clamp(0, 768) as usize];
                let mid = lo + (((hi - lo) as u64 * (65536 - prob) as u64) >> 16) as u32;
                let one = if DECODE {
                    x > mid
                } else {
                    actual & (0x80 >> (half * 4 + bit)) != 0
                };
                let error = (one as i32) * 65536 - prob as i32;
                for j in 0..N {
                    let adjust = (error * signals[j] + 65536) >> 17;
                    weights[ctx][j] = (weights[ctx][j] + adjust).clamp(-16384, 16384);
                    weights[last][j] = (weights[last][j] + (adjust + 1) / 2).clamp(-16384, 16384);
                    nodes[ids[j]][path] = next[states[j] + 256 * one as usize];
                }
                if one {
                    lo = mid + 1
                } else {
                    hi = mid;
                }
                while lo >> 24 == hi >> 24 {
                    if DECODE {
                        x = (x << 8) | input.next().ok_or("truncated code")? as u32;
                    } else {
                        out.push((lo >> 24) as u8);
                    }
                    lo <<= 8;
                    hi = (hi << 8) | 255;
                }
                prefix = prefix * 2 + one as usize;
                path = path * 2 + one as usize;
            }
        }
        let b = prefix as u8;
        if DECODE {
            out.push(b);
        }
        for j in (1..=16).rev() {
            hist[j] = hist[j - 1].wrapping_mul(257).wrapping_add(b as u32 + 256);
        }
        if b.is_ascii_alphabetic() {
            word = word
                .wrapping_mul(31)
                .wrapping_add(b.to_ascii_lowercase() as u32);
        } else if word != 0 {
            prev = word;
            word = 0;
        }
        classes = (classes << 3)
            | match b {
                b'a'..=b'z' => 1,
                b'A'..=b'Z' => 2,
                b'0'..=b'9' => 3,
                b' ' => 4,
                b'\n' => 5,
                _ => 6,
            };
    }
    if !DECODE {
        out.extend(lo.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let src: Vec<_> = (0u8..=255).cycle().take(767).collect();
        let code = super::code::<false>(&src, src.len()).unwrap();
        assert_eq!(super::code::<true>(&code, src.len()).unwrap(), src);
        assert!(super::code::<true>(&code[..3], src.len()).is_err());
    }
}
