//! Free-hand Breakthrough #1: Container & Encoding Peel-Back with
//! Deterministic DEFLATE Re-Synthesis (Precomp).
//!
//! Scans text objects for Base64-encoded ZIP archives (`PK\x03\x04`), extracts
//! every DEFLATE stream whose exact compressed bytes can be reproduced bit-for-bit
//! by standard zlib (`level 1..=9`), replaces the compressed stream in the ZIP
//! skeleton with a 0-byte hole, and exposes the uncompressed payloads as normal
//! deduplicatable chunks. Reconstruction re-deflates each payload with its saved
//! 1-byte level, splices it back into the ZIP skeleton, and re-encodes Base64,
//! reproducing the original object bit-for-bit.

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::io::Read;

#[derive(Debug, Clone)]
pub struct ZipEntryRecipe {
    /// Byte offset inside the skeleton ZIP where this DEFLATE stream was removed.
    pub skeleton_offset: u32,
    /// Original compressed length (for verification / pre-allocation).
    pub comp_len: u32,
    /// Zlib compression level (1..=9) that reproduces exact DEFLATE bytes.
    pub zlib_level: u8,
    /// Index into the returned `extracted_payloads` vec.
    pub payload_idx: u32,
}

#[derive(Debug, Clone)]
pub struct B64ZipPeel {
    /// Byte offset in the outer text skeleton where the Base64 span was removed.
    pub outer_offset: u32,
    /// ZIP bytes with matched DEFLATE streams excised.
    pub zip_skeleton: Vec<u8>,
    /// Recipes to re-deflate payloads and splice back into `zip_skeleton`.
    pub entries: Vec<ZipEntryRecipe>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PeelResult {
    /// Outer object bytes with peeled Base64 spans excised.
    pub outer_skeleton: Vec<u8>,
    /// List of peeled Base64-ZIP transforms (usually empty).
    pub peels: Vec<B64ZipPeel>,
    /// Uncompressed payloads extracted from all peeled ZIPs in this object.
    pub payloads: Vec<Vec<u8>>,
    /// Stats for reporting.
    pub peeled_b64_bytes: usize,
    pub peeled_deflate_bytes: usize,
    pub extracted_uncomp_bytes: usize,
    pub matched_entries: usize,
    pub unmatched_entries: usize,
}

#[inline]
fn is_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='
}

/// Raw DEFLATE decompress (wbits = -15).
fn inflate_raw(comp: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut dec = flate2::read::DeflateDecoder::new(comp);
    let mut out = Vec::with_capacity(expected_len);
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Raw DEFLATE compress with standard zlib (wbits = -15, memLevel = 8).
pub fn deflate_raw_zlib(uncomp: &[u8], level: u8) -> Result<Vec<u8>> {
    let mut c = Compress::new_with_window_bits(Compression::new(level as u32), false, 15);
    let mut out = Vec::with_capacity(uncomp.len().min(65536) + 64);
    let mut in_pos = 0;
    let mut buf = [0u8; 32768];
    loop {
        let before_in = c.total_in();
        let before_out = c.total_out();
        let flush = if in_pos >= uncomp.len() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = c.compress(&uncomp[in_pos..], &mut buf, flush)?;
        in_pos += (c.total_in() - before_in) as usize;
        let written = (c.total_out() - before_out) as usize;
        out.extend_from_slice(&buf[..written]);
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if written == 0 && in_pos >= uncomp.len() && flush == FlushCompress::Finish {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Find zlib level (1..=9) whose raw DEFLATE output equals `orig_comp` bit-for-bit.
fn find_exact_zlib_level(uncomp: &[u8], orig_comp: &[u8]) -> Option<u8> {
    // Check most common levels first (6, 5, 1, 4, 8, 3, 7, 9, 2).
    for &lvl in &[6u8, 5, 1, 4, 8, 3, 7, 9, 2] {
        if let Ok(cand) = deflate_raw_zlib(uncomp, lvl) {
            if cand == orig_comp {
                return Some(lvl);
            }
        }
    }
    None
}

/// Parse ZIP local file headers using the Central Directory so data descriptors
/// (bit 3) and exact compressed sizes are always 100% accurate.
fn find_zip_deflate_spans(zip: &[u8]) -> Option<Vec<(usize, usize, usize)>> {
    // Locate EOCD signature PK\x05\x06 scanning backward from end (up to 65557 bytes).
    if zip.len() < 22 {
        return None;
    }
    let min_pos = zip.len().saturating_sub(65557);
    let mut eocd_pos = None;
    for pos in (min_pos..=zip.len() - 22).rev() {
        if &zip[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([zip[pos + 20], zip[pos + 21]]) as usize;
            if pos + 22 + comment_len == zip.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos?;
    let total_entries = u16::from_le_bytes([zip[eocd + 10], zip[eocd + 11]]) as usize;
    let cd_size = u32::from_le_bytes([zip[eocd + 12], zip[eocd + 13], zip[eocd + 14], zip[eocd + 15]]) as usize;
    let cd_off = u32::from_le_bytes([zip[eocd + 16], zip[eocd + 17], zip[eocd + 18], zip[eocd + 19]]) as usize;
    if cd_off + cd_size > zip.len() {
        return None;
    }

    let mut spans = Vec::new();
    let mut p = cd_off;
    for _ in 0..total_entries {
        if p + 46 > zip.len() || &zip[p..p + 4] != b"PK\x01\x02" {
            return None;
        }
        let method = u16::from_le_bytes([zip[p + 10], zip[p + 11]]);
        let comp_size = u32::from_le_bytes([zip[p + 20], zip[p + 21], zip[p + 22], zip[p + 23]]) as usize;
        let uncomp_size = u32::from_le_bytes([zip[p + 24], zip[p + 25], zip[p + 26], zip[p + 27]]) as usize;
        let name_len = u16::from_le_bytes([zip[p + 28], zip[p + 29]]) as usize;
        let extra_len = u16::from_le_bytes([zip[p + 30], zip[p + 31]]) as usize;
        let comment_len = u16::from_le_bytes([zip[p + 32], zip[p + 33]]) as usize;
        let lfh_off = u32::from_le_bytes([zip[p + 42], zip[p + 43], zip[p + 44], zip[p + 45]]) as usize;
        p += 46 + name_len + extra_len + comment_len;

        if method != 8 || comp_size < 64 {
            continue;
        }
        if lfh_off + 30 > zip.len() || &zip[lfh_off..lfh_off + 4] != b"PK\x03\x04" {
            return None;
        }
        let lfh_name_len = u16::from_le_bytes([zip[lfh_off + 26], zip[lfh_off + 27]]) as usize;
        let lfh_extra_len = u16::from_le_bytes([zip[lfh_off + 28], zip[lfh_off + 29]]) as usize;
        let data_start = lfh_off + 30 + lfh_name_len + lfh_extra_len;
        let data_end = data_start + comp_size;
        if data_end > zip.len() {
            return None;
        }
        spans.push((data_start, data_end, uncomp_size));
    }

    spans.sort_by_key(|s| s.0);
    // Ensure non-overlapping
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return None;
        }
    }
    Some(spans)
}

/// Attempt to peel Base64-encoded ZIP archives out of `data`.
/// Guarantees bit-for-bit reversibility by verifying round-trip at pack time.
pub fn peel_object(data: &[u8]) -> PeelResult {
    // Fast pre-check: PK\x03\x04 in Base64 always starts with "UEsDB"
    if memchr::memmem::find(data, b"UEsDB").is_none() {
        return PeelResult {
            outer_skeleton: data.to_vec(),
            peels: Vec::new(),
            payloads: Vec::new(),
            peeled_b64_bytes: 0,
            peeled_deflate_bytes: 0,
            extracted_uncomp_bytes: 0,
            matched_entries: 0,
            unmatched_entries: 0,
        };
    }

    let mut outer_skeleton = Vec::with_capacity(data.len());
    let mut peels = Vec::new();
    let mut payloads = Vec::new();
    let mut peeled_b64_bytes = 0usize;
    let mut peeled_deflate_bytes = 0usize;
    let mut extracted_uncomp_bytes = 0usize;
    let mut matched_entries = 0usize;
    let mut unmatched_entries = 0usize;

    let mut cursor = 0usize;
    let finder = memchr::memmem::Finder::new(b"UEsDB");

    while let Some(rel) = finder.find(&data[cursor..]) {
        let start = cursor + rel;
        // Extend forward over valid base64 bytes
        let mut end = start;
        while end < data.len() && is_b64_byte(data[end]) {
            end += 1;
        }
        let span = &data[start..end];
        if span.len() >= 128 && span.len() % 4 == 0 {
            if let Ok(zip_bytes) = B64.decode(span) {
                // Verify exact Base64 round-trip first!
                if B64.encode(&zip_bytes).as_bytes() == span {
                    if let Some(deflate_spans) = find_zip_deflate_spans(&zip_bytes) {
                        let mut zip_skel = Vec::with_capacity(zip_bytes.len());
                        let mut entries = Vec::new();
                        let mut z_cur = 0usize;
                        let mut local_matched = 0usize;
                        let mut local_unmatched = 0usize;
                        let mut local_deflate_b = 0usize;
                        let mut local_uncomp_b = 0usize;

                        for (ds, de, uncomp_sz) in deflate_spans {
                            let orig_comp = &zip_bytes[ds..de];
                            if let Some(uncomp) = inflate_raw(orig_comp, uncomp_sz) {
                                if let Some(lvl) = find_exact_zlib_level(&uncomp, orig_comp) {
                                    zip_skel.extend_from_slice(&zip_bytes[z_cur..ds]);
                                    let skel_off = zip_skel.len() as u32;
                                    let p_idx = payloads.len() as u32;
                                    local_deflate_b += orig_comp.len();
                                    local_uncomp_b += uncomp.len();
                                    payloads.push(uncomp);
                                    entries.push(ZipEntryRecipe {
                                        skeleton_offset: skel_off,
                                        comp_len: orig_comp.len() as u32,
                                        zlib_level: lvl,
                                        payload_idx: p_idx,
                                    });
                                    z_cur = de;
                                    local_matched += 1;
                                    continue;
                                }
                            }
                            local_unmatched += 1;
                        }
                        zip_skel.extend_from_slice(&zip_bytes[z_cur..]);

                        if local_matched > 0 {
                            outer_skeleton.extend_from_slice(&data[cursor..start]);
                            let outer_off = outer_skeleton.len() as u32;
                            peels.push(B64ZipPeel {
                                outer_offset: outer_off,
                                zip_skeleton: zip_skel,
                                entries,
                            });
                            peeled_b64_bytes += span.len();
                            peeled_deflate_bytes += local_deflate_b;
                            extracted_uncomp_bytes += local_uncomp_b;
                            matched_entries += local_matched;
                            unmatched_entries += local_unmatched;
                            cursor = end;
                            continue;
                        }
                    }
                }
            }
        }
        // Not a peelable Base64-ZIP; advance past "UEsDB"
        outer_skeleton.extend_from_slice(&data[cursor..start + 5]);
        cursor = start + 5;
    }
    outer_skeleton.extend_from_slice(&data[cursor..]);

    // Sanity check exact round-trip if we peeled anything!
    if !peels.is_empty() {
        let reconstructed = unpeel_object(&outer_skeleton, &peels, &payloads)
            .expect("peel round-trip failed");
        assert_eq!(reconstructed, data, "peel_object must be 100% bit-exact");
    }

    PeelResult {
        outer_skeleton,
        peels,
        payloads,
        peeled_b64_bytes,
        peeled_deflate_bytes,
        extracted_uncomp_bytes,
        matched_entries,
        unmatched_entries,
    }
}

/// Reconstruct original bytes bit-for-bit from outer skeleton + peel recipes + payloads.
pub fn unpeel_object(
    outer_skeleton: &[u8],
    peels: &[B64ZipPeel],
    payloads: &[Vec<u8>],
) -> Result<Vec<u8>> {
    if peels.is_empty() {
        return Ok(outer_skeleton.to_vec());
    }
    let mut out = Vec::with_capacity(outer_skeleton.len() + 65536);
    let mut cur = 0usize;
    for peel in peels {
        let off = peel.outer_offset as usize;
        if off < cur || off > outer_skeleton.len() {
            bail!("invalid outer_offset in B64ZipPeel");
        }
        out.extend_from_slice(&outer_skeleton[cur..off]);

        // Reconstruct ZIP
        let mut zip = Vec::with_capacity(peel.zip_skeleton.len() + 65536);
        let mut zc = 0usize;
        for e in &peel.entries {
            let so = e.skeleton_offset as usize;
            if so < zc || so > peel.zip_skeleton.len() {
                bail!("invalid skeleton_offset in ZipEntryRecipe");
            }
            zip.extend_from_slice(&peel.zip_skeleton[zc..so]);
            let payload = payloads
                .get(e.payload_idx as usize)
                .ok_or_else(|| anyhow::anyhow!("missing peel payload"))?;
            let comp = deflate_raw_zlib(payload, e.zlib_level)?;
            if comp.len() != e.comp_len as usize {
                bail!(
                    "re-deflated length mismatch: got {}, expected {}",
                    comp.len(),
                    e.comp_len
                );
            }
            zip.extend_from_slice(&comp);
            zc = so;
        }
        zip.extend_from_slice(&peel.zip_skeleton[zc..]);

        // Re-encode Base64
        let b64 = B64.encode(&zip);
        out.extend_from_slice(b64.as_bytes());
        cur = off;
    }
    out.extend_from_slice(&outer_skeleton[cur..]);
    Ok(out)
}

#[allow(dead_code)]
fn _unused_decompress_ref() {
    let _ = Decompress::new(false);
    let _ = FlushDecompress::None;
}
