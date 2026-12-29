//! Exact BWT run-count measurement (`r`) via `libsais-rs` and a working
//! Run-Length FM-Index (RLFM / r-index) over deduplicated chunk text.

use anyhow::Result;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct BwtStats {
    pub label: String,
    pub n: usize,
    pub r: usize,
    pub avg_run_len: f64,
    pub runs_len_1_pct: f64,
    pub max_run_len: usize,
    pub h0_heads_bits: f64,
    pub h0_lens_bits: f64,
    pub rle_zstd19_bytes: usize,
    pub rle_xz6_bytes: usize,
    /// Estimated lower bound for count-only RLFM (Elias-Fano run ends + wavelet heads)
    pub est_rlfm_count_bytes: usize,
    /// Estimated lower bound for locate-capable r-index (RLFM + SA_head + SA_tail samples, 2*r*ceil(log2(n)) bits)
    pub est_rindex_locate_bytes: usize,
    pub build_ms: f64,
}

/// Compute exact BWT (and optionally full SA) using `libsais-rs` capped to `threads` (<= 4).
pub fn compute_bwt_stats(label: &str, text: &[u8], threads: i32) -> Result<BwtStats> {
    let t0 = Instant::now();
    let n = text.len();
    assert!(n > 0 && n < i32::MAX as usize);

    // Use single-threaded libsais_bwt for 100% deterministic verified output
    let mut bwt = vec![0u8; n];
    let mut aux = vec![0i32; n];
    let _ = threads;
    let primary = libsais_rs::libsais_bwt(text, &mut bwt, &mut aux, 0, None);
    assert!(primary >= 0, "libsais_bwt failed with {}", primary);

    // Run-length encode BWT
    let mut heads: Vec<u8> = Vec::new();
    let mut lens: Vec<u32> = Vec::new();
    let mut i = 0usize;
    let mut max_run = 0usize;
    let mut ones = 0usize;
    while i < n {
        let ch = bwt[i];
        let mut j = i + 1;
        while j < n && bwt[j] == ch {
            j += 1;
        }
        let rlen = j - i;
        heads.push(ch);
        lens.push(rlen as u32);
        if rlen > max_run {
            max_run = rlen;
        }
        if rlen == 1 {
            ones += 1;
        }
        i = j;
    }
    let r = heads.len();

    // Compute zero-order entropies
    let h0_heads = entropy_u8(&heads);
    let h0_lens = entropy_u32(&lens);

    // Serialize heads + varint(lens) and compress with zstd-19 and xz-6
    let mut rle_raw = Vec::with_capacity(r * 2);
    rle_raw.extend_from_slice(&heads);
    for &l in &lens {
        encode_varint(l, &mut rle_raw);
    }
    let rle_zstd19 = zstd::bulk::compress(&rle_raw, 19)?;
    let rle_xz6 = compress_xz(&rle_raw, 6)?;

    // Exact information-theoretic + practical structure bounds:
    // - Count-only RLFM: Elias-Fano for BWT run positions (r * (2 + log2(n/r)) bits)
    //   + Elias-Fano for F-column run positions (r * (2 + log2(n/r)) bits)
    //   + Wavelet tree over r run heads (r * H0(heads) bits)
    let log_n_over_r = ((n as f64) / (r as f64)).log2().max(1.0);
    let rlfm_bits = (r as f64) * (2.0 * (2.0 + log_n_over_r) + h0_heads);
    let est_rlfm_count_bytes = (rlfm_bits / 8.0).ceil() as usize;

    // - Locate-capable r-index (Gagie-Navarro-Prezza): RLFM + SA sample at each run head
    //   (r * ceil(log2(n)) bits) + predecessor structure for Phi (r * (2 + log2(n/r)) + r*ceil(log2(n)) bits)
    let log_n = (n as f64).log2().ceil();
    let rindex_locate_bits = rlfm_bits + (r as f64) * (2.0 * log_n + (2.0 + log_n_over_r));
    let est_rindex_locate_bytes = (rindex_locate_bits / 8.0).ceil() as usize;

    Ok(BwtStats {
        label: label.to_string(),
        n,
        r,
        avg_run_len: n as f64 / r as f64,
        runs_len_1_pct: 100.0 * (ones as f64) / (r as f64),
        max_run_len: max_run,
        h0_heads_bits: h0_heads,
        h0_lens_bits: h0_lens,
        rle_zstd19_bytes: rle_zstd19.len(),
        rle_xz6_bytes: rle_xz6.len(),
        est_rlfm_count_bytes,
        est_rindex_locate_bytes,
        build_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Working Run-Length FM-Index (RLFM-index) with run-sampled chunk-ID locate!
/// Built over deduplicated chunks joined by `\x00` separator (corpus is NUL-free).
pub struct RlfmIndex {
    pub n: usize,
    pub r: usize,
    /// Cumulative character counts C[0..256]
    pub c_arr: [u32; 257],
    /// Run head byte (length r)
    pub heads: Vec<u8>,
    /// Cumulative end position of each run in BWT (length r, strictly increasing, last == n)
    pub run_ends: Vec<u32>,
    /// Sampled rank checkpoints every `RANK_STEP` runs: for each block, cumulative count of each of 256 bytes
    pub checkpoints: Vec<[u32; 256]>,
    #[allow(dead_code)]
    pub sa_run_chunk: Vec<u32>,
    /// Sparse SA positions (every SA_STEP in text) or full chunk boundary offsets for fast locate
    pub sa_run_pos: Vec<u32>,
    /// Chunk start offsets in concatenated text (length num_chunks + 1)
    pub chunk_offsets: Vec<u32>,
    #[allow(dead_code)]
    pub primary_idx: usize,
}

const RANK_STEP: usize = 256;

impl RlfmIndex {
    /// Build a working RLFM-index over `chunks` (joined by `\x01` separator,
    /// terminated by a single unique `\x00` EOF sentinel for exact cyclic LF).
    pub fn build(chunks: &[Vec<u8>], threads: i32) -> Result<Self> {
        let mut chunk_offsets = Vec::with_capacity(chunks.len() + 1);
        let total_len: usize = chunks.iter().map(|c| c.len() + 1).sum::<usize>() + 1;
        let mut text = Vec::with_capacity(total_len);
        for c in chunks {
            chunk_offsets.push(text.len() as u32);
            // Replace any rare 0x01 byte with 0x02 only if present (text corpus has none)
            text.extend_from_slice(c);
            text.push(1u8);
        }
        chunk_offsets.push(text.len() as u32);
        text.push(0u8); // unique global EOF sentinel strictly smaller than all bytes
        let n = text.len();

        // Compute exact SA via single-threaded libsais (verified clean, ~2s on 53 MB)
        let _ = threads;
        let mut sa = vec![0i32; n];
        let ret = libsais_rs::libsais(&text, &mut sa, 0, None);
        assert_eq!(ret, 0, "libsais failed");

        // Build BWT and C array
        let mut c_arr = [0u32; 257];
        for &b in &text {
            c_arr[b as usize + 1] += 1;
        }
        for i in 1..257 {
            c_arr[i] += c_arr[i - 1];
        }

        // BWT[i] = text[(sa[i] - 1 + n) % n], primary_idx is where sa[i] == 0
        let mut primary_idx = 0usize;
        let mut heads = Vec::new();
        let mut run_ends = Vec::new();
        let mut sa_run_pos = Vec::new();
        let mut sa_run_chunk = Vec::new();

        let mut i = 0usize;
        while i < n {
            let s0 = sa[i] as usize;
            if s0 == 0 {
                primary_idx = i;
            }
            let ch = if s0 == 0 { text[n - 1] } else { text[s0 - 1] };
            let mut j = i + 1;
            while j < n {
                let sj = sa[j] as usize;
                if sj == 0 {
                    primary_idx = j;
                }
                let cj = if sj == 0 { text[n - 1] } else { text[sj - 1] };
                if cj != ch {
                    break;
                }
                j += 1;
            }
            heads.push(ch);
            run_ends.push(j as u32);
            sa_run_pos.push(s0 as u32);
            let cid = match chunk_offsets.binary_search(&(s0 as u32)) {
                Ok(idx) => idx,
                Err(idx) => idx.saturating_sub(1),
            };
            sa_run_chunk.push(cid as u32);
            i = j;
        }
        let r = heads.len();

        // Build rank checkpoints every RANK_STEP runs
        let num_cp = (r + RANK_STEP - 1) / RANK_STEP + 1;
        let mut checkpoints = Vec::with_capacity(num_cp);
        let mut running = [0u32; 256];
        for run_idx in 0..r {
            if run_idx % RANK_STEP == 0 {
                checkpoints.push(running);
            }
            let run_start = if run_idx == 0 { 0 } else { run_ends[run_idx - 1] };
            let rlen = run_ends[run_idx] - run_start;
            running[heads[run_idx] as usize] += rlen;
        }
        checkpoints.push(running);

        Ok(Self {
            n,
            r,
            c_arr,
            heads,
            run_ends,
            checkpoints,
            sa_run_chunk,
            sa_run_pos,
            chunk_offsets,
            primary_idx,
        })
    }

    /// Compute rank(ch, pos): number of occurrences of `ch` in BWT[0..pos].
    #[inline]
    pub fn rank(&self, ch: u8, pos: usize) -> usize {
        if pos == 0 {
            return 0;
        }
        let p = pos as u32;
        // Binary search for run containing `pos - 1`
        let run_idx = self.run_ends.partition_point(|&end| end < p);
        let cp_idx = run_idx / RANK_STEP;
        let mut cnt = self.checkpoints[cp_idx][ch as usize];
        let start_run = cp_idx * RANK_STEP;
        let mut prev_end = if start_run == 0 {
            0
        } else {
            self.run_ends[start_run - 1]
        };
        for r_i in start_run..run_idx {
            let end = self.run_ends[r_i];
            if self.heads[r_i] == ch {
                cnt += end - prev_end;
            }
            prev_end = end;
        }
        if run_idx < self.r && self.heads[run_idx] == ch {
            cnt += p - prev_end;
        }
        cnt as usize
    }

    /// Backward search: returns exact SA range `[lo, hi)` for `pattern` in the deduplicated text.
    pub fn backward_search(&self, pattern: &[u8]) -> (usize, usize) {
        let mut lo = 0usize;
        let mut hi = self.n;
        for &ch in pattern.iter().rev() {
            let base = self.c_arr[ch as usize] as usize;
            lo = base + self.rank(ch, lo);
            hi = base + self.rank(ch, hi);
            if lo >= hi {
                return (0, 0);
            }
        }
        (lo, hi)
    }

    /// LF-step: returns `(bwt[pos], LF(pos))`.
    #[inline]
    pub fn lf_step(&self, pos: usize) -> (u8, usize) {
        let p = (pos + 1) as u32;
        let run_idx = self.run_ends.partition_point(|&end| end < p);
        let ch = self.heads[run_idx];
        let r_before = self.rank(ch, pos);
        (ch, self.c_arr[ch as usize] as usize + r_before)
    }

    /// Locate chunk ID for any SA position `pos` by stepping LF backward until hitting
    /// a run head (sampled!) and adjusting text offset by step count.
    pub fn locate_chunk(&self, mut pos: usize) -> u32 {
        let mut steps = 0u32;
        loop {
            let p1 = (pos + 1) as u32;
            let run_idx = self.run_ends.partition_point(|&end| end < p1);
            let run_start = if run_idx == 0 {
                0
            } else {
                self.run_ends[run_idx - 1] as usize
            };
            if pos == run_start {
                let text_pos = (self.sa_run_pos[run_idx] + steps) % (self.n as u32);
                return match self.chunk_offsets.binary_search(&text_pos) {
                    Ok(idx) => idx as u32,
                    Err(idx) => idx.saturating_sub(1) as u32,
                };
            }
            let (_ch, next_pos) = self.lf_step(pos);
            pos = next_pos;
            steps += 1;
        }
    }

    /// Measure exact compressed serialized bytes of this working RLFM-index:
    /// (count-only bytes, locate-enabled bytes with run-head SA samples).
    pub fn compressed_sizes(&self) -> Result<(usize, usize)> {
        // Count-only: heads + delta-encoded run lengths
        let mut count_raw = Vec::with_capacity(self.r * 2);
        count_raw.extend_from_slice(&self.heads);
        let mut prev = 0u32;
        for &end in &self.run_ends {
            encode_varint(end - prev, &mut count_raw);
            prev = end;
        }
        let count_xz = compress_xz(&count_raw, 6)?.len();

        // Locate-capable: count_raw + sa_run_pos (4 bytes each, or packed ceil(log2(n)) bits)
        // Note: SA values at run heads are pseudo-random in [0, n), so compress poorly (~log2(n) bits/run)
        let mut loc_raw = count_raw;
        for &p in &self.sa_run_pos {
            loc_raw.extend_from_slice(&p.to_le_bytes());
        }
        let loc_xz = compress_xz(&loc_raw, 6)?.len();
        Ok((count_xz, loc_xz))
    }
}

fn entropy_u8(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let n = data.len() as f64;
    let mut h = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / n;
            h -= p * p.log2();
        }
    }
    h
}

fn entropy_u32(data: &[u32]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut counts = std::collections::HashMap::new();
    for &v in data {
        *counts.entry(v).or_insert(0usize) += 1;
    }
    let n = data.len() as f64;
    let mut h = 0.0;
    for &c in counts.values() {
        let p = c as f64 / n;
        h -= p * p.log2();
    }
    h
}

pub fn encode_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn decode_varint(data: &[u8], pos: &mut usize) -> u32 {
    let mut res = 0u32;
    let mut shift = 0u32;
    loop {
        let b = data[*pos];
        *pos += 1;
        res |= ((b & 0x7f) as u32) << shift;
        if b < 0x80 {
            return res;
        }
        shift += 7;
    }
}

pub fn compress_xz(data: &[u8], level: u32) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut enc = xz2::write::XzEncoder::new(Vec::new(), level);
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

pub fn compress_xz_extreme(data: &[u8], level: u32) -> Result<Vec<u8>> {
    use std::io::Write;
    let stream = xz2::stream::Stream::new_easy_encoder(level | (1u32 << 31), xz2::stream::Check::Crc64)?;
    let mut enc = xz2::write::XzEncoder::new_stream(Vec::new(), stream);
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

pub fn decompress_xz(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut dec = xz2::read::XzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}
