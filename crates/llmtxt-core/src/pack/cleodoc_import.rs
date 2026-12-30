//! Read-only, versioned importer for Cleo task packs (`CLEODOC1`) (T868).
//!
//! Layout parsed (strictly read-only; this crate NEVER writes `CLEODOC1`):
//! - Byte `0..skippable_off`: independent standard Zstandard frames, one per distinct body.
//! - Byte `skippable_off..len`: Zstandard skippable frame:
//!   - `u32le 0x184D2A50` (skippable frame magic)
//!   - `u32le (Z.len() + 44)` (skippable frame payload length)
//!   - `Z` (zstd-compressed UTF-8 JSON `{task, entries:[{slug, version, mime, sha256, size, offset, length, filter}]}`)
//!   - `u32le Z.len()`
//!   - `[u8; 32] SHA-256(Z)`
//!   - ASCII `"CLEODOC1"` (8 bytes)
//!
//! Rejects any unknown version magic (`CLEODOC2`, etc.) and any unknown per-entry filter.

use crate::pack::builder::{PackBuilder, PackOptions, PackStats};
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{Limits, PackError, sha256_bytes};
use crate::pack::manifest::ManifestRow;
use crate::pack::reader::VerifiedObject;
use crate::pack::tables::PackTables;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{Cursor, Read};

/// Standard Zstandard skippable frame magic (`0x184D2A50`).
pub const CLEODOC_SKIPPABLE_MAGIC: u32 = 0x184D_2A50;
/// Supported Cleo task pack version tag (`"CLEODOC1"`).
pub const CLEODOC_VERSION_1: &[u8; 8] = b"CLEODOC1";
const CLEODOC_PREFIX: &[u8; 7] = b"CLEODOC";
const CLEODOC_TRAILER_LEN: usize = 44; // 4 (Z.len) + 32 (SHA-256(Z)) + 8 ("CLEODOC1")
const CLEODOC_HEADER_LEN: usize = 8; // 4 (skippable magic) + 4 (frame payload len)

/// Parsed JSON directory embedded inside a `CLEODOC1` skippable frame.
#[derive(Debug, Clone, Deserialize)]
pub struct CleoDocDirectory {
    /// Owning task identifier.
    pub task: String,
    /// Manifest entries referencing independent zstd frames earlier in the file.
    pub entries: Vec<CleoDocEntry>,
}

/// One entry in a `CLEODOC1` directory.
#[derive(Debug, Clone, Deserialize)]
pub struct CleoDocEntry {
    /// Logical document slug.
    pub slug: String,
    /// Version identifier string.
    pub version: String,
    /// MIME media type.
    pub mime: String,
    /// Lowercase or uppercase 64-hex SHA-256 of the uncompressed body bytes.
    pub sha256: String,
    /// Exact uncompressed byte size.
    pub size: u64,
    /// Byte offset of the zstd frame from the start of the file.
    pub offset: u64,
    /// Byte length of the zstd frame.
    pub length: u64,
    /// Optional content filter (`None`, `""`, `"none"`, `"zstd"` supported; others rejected).
    #[serde(default)]
    pub filter: Option<String>,
}

/// Decoded and SHA-256-verified output of reading a `CLEODOC1` task pack.
#[derive(Debug, Clone)]
pub struct CleoDocImport {
    /// Owning task identifier from the directory.
    pub task: String,
    /// Logical manifest rows (one per directory entry; multiple may share a body).
    pub manifest: Vec<ManifestRow>,
    /// Distinct SHA-256-verified bodies indexed by digest.
    pub bodies: Vec<VerifiedObject>,
}

fn zstd_decompress_bounded(data: &[u8], limit: usize) -> Result<Vec<u8>, PackError> {
    let decoder = zstd::stream::read::Decoder::new(Cursor::new(data))
        .map_err(|e| PackError::CodecFailed(format!("cleodoc1 zstd init: {e}")))?;
    let cap = limit.saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(cap as u64)
        .read_to_end(&mut out)
        .map_err(|e| PackError::CodecFailed(format!("cleodoc1 zstd decode: {e}")))?;
    if out.len() > limit {
        return Err(PackError::AllocationLimitExceeded(
            "cleodoc1 frame decompressed len",
        ));
    }
    Ok(out)
}

fn parse_sha256_hex(s: &str) -> Result<[u8; 32], PackError> {
    if s.len() != 64 {
        return Err(PackError::CorruptData(format!(
            "cleodoc1 entry sha256 must be 64 hex chars, got {}",
            s.len()
        )));
    }
    let decoded = hex::decode(s)
        .map_err(|e| PackError::CorruptData(format!("cleodoc1 invalid hex sha256: {e}")))?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Parse and SHA-256-verify a `CLEODOC1` byte buffer (strictly read-only).
pub fn parse_cleodoc1(bytes: &[u8], limits: &Limits) -> Result<CleoDocImport, PackError> {
    if bytes.len() < CLEODOC_HEADER_LEN + CLEODOC_TRAILER_LEN {
        return Err(PackError::Truncated);
    }

    let len = bytes.len();
    let tag = &bytes[len - 8..len];
    if tag != CLEODOC_VERSION_1 {
        if &tag[..7] == CLEODOC_PREFIX {
            let ver = if tag[7].is_ascii_digit() {
                u32::from(tag[7] - b'0')
            } else {
                u32::from(tag[7])
            };
            return Err(PackError::UnsupportedVersion(ver));
        }
        return Err(PackError::BadMagic);
    }

    let mut expected_z_sha = [0u8; 32];
    expected_z_sha.copy_from_slice(&bytes[len - 40..len - 8]);
    let z_len = u32::from_le_bytes(bytes[len - 44..len - 40].try_into().unwrap()) as usize;
    if z_len > limits.max_table_len {
        return Err(PackError::AllocationLimitExceeded("cleodoc1 directory"));
    }

    let skippable_total = z_len
        .checked_add(CLEODOC_HEADER_LEN + CLEODOC_TRAILER_LEN)
        .ok_or(PackError::Truncated)?;
    if skippable_total > len {
        return Err(PackError::Truncated);
    }
    let skippable_off = len - skippable_total;

    let skip_magic =
        u32::from_le_bytes(bytes[skippable_off..skippable_off + 4].try_into().unwrap());
    if skip_magic != CLEODOC_SKIPPABLE_MAGIC {
        return Err(PackError::BadMagic);
    }
    let skip_payload_len = u32::from_le_bytes(
        bytes[skippable_off + 4..skippable_off + 8]
            .try_into()
            .unwrap(),
    ) as usize;
    let expected_payload_len = z_len
        .checked_add(CLEODOC_TRAILER_LEN)
        .ok_or(PackError::Truncated)?;
    if skip_payload_len != expected_payload_len {
        return Err(PackError::CorruptData(
            "cleodoc1 skippable frame length mismatch".into(),
        ));
    }

    let z_bytes = &bytes[skippable_off + 8..skippable_off + 8 + z_len];
    if sha256_bytes(z_bytes) != expected_z_sha {
        return Err(PackError::FooterDigestMismatch);
    }

    let dir_json = zstd_decompress_bounded(z_bytes, limits.max_table_len)?;
    let dir: CleoDocDirectory = serde_json::from_slice(&dir_json)
        .map_err(|e| PackError::CorruptData(format!("cleodoc1 directory JSON: {e}")))?;

    if dir.entries.len() > limits.max_objects {
        return Err(PackError::AllocationLimitExceeded("cleodoc1 entries"));
    }

    let mut frame_cache: HashMap<(usize, usize), ([u8; 32], Vec<u8>)> = HashMap::new();
    let mut seen_bodies: HashMap<[u8; 32], usize> = HashMap::new();
    let mut bodies: Vec<VerifiedObject> = Vec::new();
    let mut manifest: Vec<ManifestRow> = Vec::with_capacity(dir.entries.len());

    for entry in &dir.entries {
        if let Some(ref f) = entry.filter {
            let fl = f.trim();
            if !fl.is_empty()
                && !fl.eq_ignore_ascii_case("none")
                && !fl.eq_ignore_ascii_case("zstd")
            {
                return Err(PackError::UnknownStage(format!("cleodoc1 filter: {fl}")));
            }
        }
        let expected_sha = parse_sha256_hex(&entry.sha256)?;
        let expected_size = usize::try_from(entry.size)
            .map_err(|_| PackError::AllocationLimitExceeded("cleodoc1 entry size"))?;
        if expected_size > limits.max_object_len {
            return Err(PackError::AllocationLimitExceeded("cleodoc1 entry size"));
        }
        let off = usize::try_from(entry.offset)
            .map_err(|_| PackError::OutOfRangeOrdinal("cleodoc1 offset"))?;
        let flen = usize::try_from(entry.length)
            .map_err(|_| PackError::OutOfRangeOrdinal("cleodoc1 length"))?;
        let end = off
            .checked_add(flen)
            .ok_or(PackError::OutOfRangeOrdinal("cleodoc1 offset+length"))?;
        if end > skippable_off {
            return Err(PackError::OutOfRangeOrdinal(
                "cleodoc1 frame overlaps directory",
            ));
        }

        let (actual_sha, body_len) =
            if let Some((cached_sha, cached_body)) = frame_cache.get(&(off, flen)) {
                (*cached_sha, cached_body.len())
            } else {
                let body = zstd_decompress_bounded(&bytes[off..end], limits.max_object_len)?;
                let sha = sha256_bytes(&body);
                let blen = body.len();
                frame_cache.insert((off, flen), (sha, body));
                (sha, blen)
            };

        if actual_sha != expected_sha {
            return Err(PackError::ObjectDigestMismatch {
                expected: expected_sha,
                actual: actual_sha,
            });
        }
        if body_len != expected_size {
            return Err(PackError::CorruptData(format!(
                "cleodoc1 body size mismatch: {} != {}",
                body_len, expected_size
            )));
        }

        if let std::collections::hash_map::Entry::Vacant(e) = seen_bodies.entry(actual_sha) {
            let body = frame_cache.get(&(off, flen)).unwrap().1.clone();
            let idx = bodies.len();
            e.insert(idx);
            bodies.push((actual_sha, body));
        }

        manifest.push(ManifestRow {
            task: dir.task.as_str().into(),
            slug: entry.slug.as_str().into(),
            version_uid: entry.version.clone(),
            parent_version_uid: None,
            mime: entry.mime.as_str().into(),
            sha256: actual_sha,
            byte_size: entry.size,
            cold: false,
        });
    }

    Ok(CleoDocImport {
        task: dir.task,
        manifest,
        bodies,
    })
}

/// Import a `CLEODOC1` byte buffer directly into an existing [`PackBuilder`].
pub fn import_cleodoc1_into_builder(
    bytes: &[u8],
    builder: &mut PackBuilder,
    limits: &Limits,
) -> Result<usize, PackError> {
    let imported = parse_cleodoc1(bytes, limits)?;
    for (_sha, body) in imported.bodies {
        builder.add_object(body);
    }
    let count = imported.manifest.len();
    for row in imported.manifest {
        builder.add_manifest_row(row);
    }
    Ok(count)
}

/// Convert a `CLEODOC1` byte buffer into LTXP v2 [`PackTables`].
pub fn import_cleodoc1_to_tables(
    bytes: &[u8],
    options: PackOptions,
    codecs: CodecRegistry,
) -> Result<(PackTables, PackStats), PackError> {
    let limits = options.limits;
    let mut builder = PackBuilder::with_codecs(options, codecs);
    import_cleodoc1_into_builder(bytes, &mut builder, &limits)?;
    builder.build_tables()
}

/// Convert a `CLEODOC1` byte buffer into an LTXP v2 flat-file byte vector.
pub fn import_cleodoc1_to_flat(
    bytes: &[u8],
    options: PackOptions,
    codecs: CodecRegistry,
) -> Result<(Vec<u8>, PackStats), PackError> {
    let limits = options.limits;
    let mut builder = PackBuilder::with_codecs(options, codecs);
    import_cleodoc1_into_builder(bytes, &mut builder, &limits)?;
    builder.build_flat()
}
