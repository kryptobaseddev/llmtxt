//! Pluggable stage `wrt/1`: High-Bit Corpus-Adapted Word-Replacement Transform.
//!
//! Operates on streams where literal bytes `>= 0x80` have already been escaped via `0xFF <byte>`
//! and identifier tags occupy `0xFA..=0xFD`. Maps the top 80 words to 1-byte codes
//! (`0x80..=0xCF`) and up to 10,668 words to 2-byte codes (`0xD0..=0xF9` + `0x01..=0xFE`),
//! sorted alphabetically for compact front-coded serialization.

use crate::pack::error::{
    CursorReader, Limits, PackError, checked_vec_capacity, encode_varint_u32,
};
use crate::pack::ids::{TAG_OBJREF, TAG_RAW_ESC, TAG_SHA1, TAG_SHA256, TAG_UUID};
use std::collections::HashMap;

const WRT_FIRST: u8 = 0x80;
const WRT_N1: usize = 80; // 0x80..=0xCF
const WRT_LEAD2_START: u8 = WRT_FIRST + (WRT_N1 as u8); // 0xD0
const WRT_LEAD2_END: u8 = 0xF9; // 42 lead bytes * 254 = 10,668 two-byte words
const WRT_MAX_N2: usize = ((WRT_LEAD2_END - WRT_LEAD2_START + 1) as usize) * 254;

/// Trained deterministic dictionary for the `wrt/1` stage.
#[derive(Debug, Clone, Default)]
pub struct WrtDict {
    /// 1-byte code table (`0x80..=0xCF`).
    pub words1: Vec<Vec<u8>>,
    /// 2-byte code table (`0xD0..=0xF9`, `0x01..=0xFE`).
    pub words2: Vec<Vec<u8>>,
    encode_map: HashMap<Vec<u8>, [u8; 2]>,
}

#[inline]
fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_word_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

#[inline]
fn skip_reserved_seq(data: &[u8], i: usize) -> Result<usize, PackError> {
    match data[i] {
        TAG_RAW_ESC => {
            if i + 1 >= data.len() {
                return Err(PackError::Truncated);
            }
            Ok(i + 2)
        }
        TAG_OBJREF | TAG_SHA256 | TAG_SHA1 | TAG_UUID => {
            let mut p = i + 1;
            let mut count = 0usize;
            while p < data.len() {
                let b = data[p];
                p += 1;
                count += 1;
                if b < 0x80 {
                    return Ok(p);
                }
                if count >= 5 {
                    return Err(PackError::InvalidVarint);
                }
            }
            Err(PackError::Truncated)
        }
        _ => Ok(i + 1),
    }
}

impl WrtDict {
    /// Train a deterministic `wrt/1` dictionary over already high-byte-escaped chunks.
    pub fn train(escaped_chunks: &[Vec<u8>]) -> Self {
        let mut counts: HashMap<&[u8], u32> = HashMap::new();
        for chunk in escaped_chunks {
            let data = chunk.as_slice();
            let mut i = 0usize;
            while i < data.len() {
                let b = data[i];
                if b >= 0x80 {
                    i = skip_reserved_seq(data, i).unwrap_or(data.len());
                    continue;
                }
                if is_word_start(b) {
                    let s = i;
                    i += 1;
                    while i < data.len() && is_word_cont(data[i]) {
                        i += 1;
                    }
                    let len = i - s;
                    if (2..=32).contains(&len) {
                        *counts.entry(&data[s..i]).or_insert(0) += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }

        let mut ranked: Vec<(&[u8], i64)> = counts
            .into_iter()
            .filter_map(|(w, cnt)| {
                let c = cnt as i64;
                let l = w.len() as i64;
                let gain2 = (l - 2) * c - l - 3;
                if gain2 > 0 || (l == 2 && c > 200) {
                    Some((w, (l - 1) * c - l - 3))
                } else {
                    None
                }
            })
            .collect();
        // Fully deterministic ordering: savings DESC, then lexicographic ASC.
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

        let mut words1: Vec<Vec<u8>> = ranked
            .iter()
            .take(WRT_N1)
            .map(|(w, _)| w.to_vec())
            .collect();
        let mut words2: Vec<Vec<u8>> = ranked
            .iter()
            .skip(WRT_N1)
            .filter(|(w, _)| w.len() >= 3)
            .take(WRT_MAX_N2)
            .map(|(w, _)| w.to_vec())
            .collect();

        words1.sort();
        words2.sort();

        let mut encode_map = HashMap::with_capacity(words1.len() + words2.len());
        for (i, w) in words1.iter().enumerate() {
            encode_map.insert(w.clone(), [WRT_FIRST + (i as u8), 0]);
        }
        for (i, w) in words2.iter().enumerate() {
            let b0 = WRT_LEAD2_START + (i / 254) as u8;
            let b1 = 1 + (i % 254) as u8;
            encode_map.insert(w.clone(), [b0, b1]);
        }
        Self {
            words1,
            words2,
            encode_map,
        }
    }

    /// Encode an already high-byte-escaped chunk using this dictionary.
    pub fn encode(&self, escaped: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(escaped.len());
        let mut i = 0usize;
        while i < escaped.len() {
            let b = escaped[i];
            if b >= 0x80 {
                let next = skip_reserved_seq(escaped, i).unwrap_or(escaped.len());
                out.extend_from_slice(&escaped[i..next]);
                i = next;
                continue;
            }
            if is_word_start(b) {
                let s = i;
                i += 1;
                while i < escaped.len() && is_word_cont(escaped[i]) {
                    i += 1;
                }
                let word = &escaped[s..i];
                if let Some(&[c0, c1]) = self.encode_map.get(word) {
                    out.push(c0);
                    if c1 != 0 {
                        out.push(c1);
                    }
                } else {
                    out.extend_from_slice(word);
                }
            } else {
                out.push(b);
                i += 1;
            }
        }
        out
    }

    /// Decode a `wrt/1` chunk back to its pre-WRT escaped byte stream with full bounds checks.
    pub fn decode(&self, data: &[u8], limits: &Limits) -> Result<Vec<u8>, PackError> {
        let mut out = Vec::with_capacity(data.len().saturating_mul(2).min(1 << 20));
        let mut i = 0usize;
        while i < data.len() {
            let b = data[i];
            if b < WRT_FIRST {
                out.push(b);
                i += 1;
            } else if b < WRT_LEAD2_START {
                let idx = (b - WRT_FIRST) as usize;
                let w = self
                    .words1
                    .get(idx)
                    .ok_or(PackError::OutOfRangeOrdinal("wrt/1 word1"))?;
                out.extend_from_slice(w);
                i += 1;
            } else if b <= WRT_LEAD2_END {
                let b1 = *data.get(i + 1).ok_or(PackError::Truncated)?;
                if b1 == 0 || b1 > 254 {
                    return Err(PackError::OutOfRangeOrdinal("wrt/1 word2 second byte"));
                }
                let idx = ((b - WRT_LEAD2_START) as usize) * 254 + ((b1 - 1) as usize);
                let w = self
                    .words2
                    .get(idx)
                    .ok_or(PackError::OutOfRangeOrdinal("wrt/1 word2"))?;
                out.extend_from_slice(w);
                i += 2;
            } else {
                let next = skip_reserved_seq(data, i)?;
                out.extend_from_slice(&data[i..next]);
                i = next;
            }
            if out.len() > limits.max_object_len {
                return Err(PackError::AllocationLimitExceeded("wrt/1 decode"));
            }
        }
        Ok(out)
    }

    /// Serialize front-coded dictionary bytes deterministically.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 * 1024);
        encode_varint_u32(self.words1.len() as u32, &mut out);
        encode_varint_u32(self.words2.len() as u32, &mut out);
        encode_front_coded(&self.words1, &mut out);
        encode_front_coded(&self.words2, &mut out);
        out
    }

    /// Deserialize front-coded dictionary safely with strict bounds checks.
    pub fn deserialize(data: &[u8], limits: &Limits) -> Result<Self, PackError> {
        if data.len() > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("wrt/1 dict"));
        }
        let mut r = CursorReader::new(data);
        let n1 = r.read_varint_u32()? as usize;
        let n2 = r.read_varint_u32()? as usize;
        if n1 > WRT_N1 || n2 > WRT_MAX_N2 {
            return Err(PackError::OutOfRangeOrdinal("wrt/1 dict count"));
        }
        let words1 = decode_front_coded(&mut r, n1)?;
        let words2 = decode_front_coded(&mut r, n2)?;
        if r.remaining() != 0 {
            return Err(PackError::CorruptData(
                "trailing bytes in wrt/1 dict".into(),
            ));
        }
        Ok(Self {
            words1,
            words2,
            encode_map: HashMap::new(),
        })
    }
}

fn encode_front_coded(words: &[Vec<u8>], out: &mut Vec<u8>) {
    let mut prev: &[u8] = &[];
    for w in words {
        let lcp = prev
            .iter()
            .zip(w.iter())
            .take_while(|(a, b)| a == b)
            .count()
            .min(255);
        out.push(lcp as u8);
        let suf = &w[lcp..];
        out.push(suf.len().min(255) as u8);
        out.extend_from_slice(&suf[..suf.len().min(255)]);
        prev = w.as_slice();
    }
}

fn decode_front_coded(r: &mut CursorReader<'_>, count: usize) -> Result<Vec<Vec<u8>>, PackError> {
    let mut words: Vec<Vec<u8>> =
        checked_vec_capacity(count, WRT_MAX_N2, r.remaining(), 2, "wrt/1 words")?;
    for _ in 0..count {
        let lcp = r.read_u8()? as usize;
        let slen = r.read_u8()? as usize;
        let suf = r.read_exact_slice(slen)?;
        let mut w = Vec::with_capacity(lcp + slen);
        if lcp > 0 {
            let prev = words.last().ok_or(PackError::CorruptData(
                "wrt/1 non-zero lcp on first word".into(),
            ))?;
            if lcp > prev.len() {
                return Err(PackError::OutOfRangeOrdinal("wrt/1 lcp"));
            }
            w.extend_from_slice(&prev[..lcp]);
        }
        w.extend_from_slice(suf);
        words.push(w);
    }
    Ok(words)
}
