//! Error types, bounded allocation limits, and checked binary readers for LTXP v2.
//!
//! Every offset, length, and ordinal read from untrusted pack bytes is validated
//! against both the input slice length and [`Limits`] before any allocation occurs.

use sha2::{Digest, Sha256};
use std::fmt;

/// Error returned by a host-provided external [`crate::pack::Source`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// The requested external object or source kind is not available.
    NotFound(String),
    /// The external source cannot satisfy the requested locator (e.g. unreachable git commit).
    Unreachable(String),
    /// Any other host I/O or backend error.
    Backend(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::NotFound(s) => write!(f, "external source object not found: {s}"),
            SourceError::Unreachable(s) => write!(f, "external source unreachable: {s}"),
            SourceError::Backend(s) => write!(f, "external source backend error: {s}"),
        }
    }
}

impl std::error::Error for SourceError {}

/// Structured error for all LTXP v2 pack, unpack, read, and verification operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackError {
    /// Header or footer magic bytes did not match `LTXPACK2` / `LTXPEND2`.
    BadMagic,
    /// Unsupported format version.
    UnsupportedVersion(u32),
    /// Input ended before a required field or section was complete.
    Truncated,
    /// Footer SHA-256 digest of the index section did not match.
    FooterDigestMismatch,
    /// Compressed or raw block SHA-256 digest did not match its header record.
    BlockDigestMismatch { block_id: u32 },
    /// Reconstructed object SHA-256 did not match the expected object digest.
    ObjectDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// Encountered a stage identifier that is not registered in this reader.
    UnknownStage(String),
    /// Encountered a block codec identifier that is not registered in this reader.
    UnknownCodec(String),
    /// A block, chunk, identifier, or object ordinal was out of bounds.
    OutOfRangeOrdinal(&'static str),
    /// A declared length or count exceeded [`Limits`], preventing memory exhaustion.
    AllocationLimitExceeded(&'static str),
    /// Malformed LEB128 varint (overflow or truncated).
    InvalidVarint,
    /// Malformed UTF-8 string in metadata or stage/codec id.
    InvalidUtf8,
    /// A reversible stage failed to decode.
    StageDecodeFailed(String),
    /// A block codec failed to compress or decompress.
    CodecFailed(String),
    /// An external object was requested without a host [`crate::pack::Source`].
    ExternalSourceMissing { kind: String },
    /// The host [`crate::pack::Source`] returned an error.
    ExternalSourceError(SourceError),
    /// The bytes returned by a host [`crate::pack::Source`] did not match the expected SHA-256.
    ExternalDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// The requested object SHA-256 does not exist in this pack.
    ObjectNotFound([u8; 32]),
    /// Structurally invalid table or section layout.
    CorruptData(String),
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PackError::BadMagic => write!(f, "bad LTXP v2 magic bytes"),
            PackError::UnsupportedVersion(v) => write!(f, "unsupported LTXP version: {v}"),
            PackError::Truncated => write!(f, "truncated LTXP v2 data"),
            PackError::FooterDigestMismatch => write!(f, "LTXP v2 footer index digest mismatch"),
            PackError::BlockDigestMismatch { block_id } => {
                write!(f, "block {block_id} SHA-256 digest mismatch")
            }
            PackError::ObjectDigestMismatch { expected, actual } => write!(
                f,
                "object SHA-256 mismatch: expected {}, got {}",
                hex::encode(expected),
                hex::encode(actual)
            ),
            PackError::UnknownStage(id) => write!(f, "unknown LTXP stage id: {id}"),
            PackError::UnknownCodec(id) => write!(f, "unknown LTXP block codec id: {id}"),
            PackError::OutOfRangeOrdinal(what) => write!(f, "out-of-range ordinal: {what}"),
            PackError::AllocationLimitExceeded(what) => {
                write!(f, "allocation limit exceeded: {what}")
            }
            PackError::InvalidVarint => write!(f, "invalid LEB128 varint"),
            PackError::InvalidUtf8 => write!(f, "invalid UTF-8 in LTXP metadata"),
            PackError::StageDecodeFailed(msg) => write!(f, "stage decode failed: {msg}"),
            PackError::CodecFailed(msg) => write!(f, "codec failed: {msg}"),
            PackError::ExternalSourceMissing { kind } => {
                write!(f, "no external Source provided for kind '{kind}'")
            }
            PackError::ExternalSourceError(e) => write!(f, "{e}"),
            PackError::ExternalDigestMismatch { expected, actual } => write!(
                f,
                "external source SHA-256 mismatch: expected {}, got {}",
                hex::encode(expected),
                hex::encode(actual)
            ),
            PackError::ObjectNotFound(sha) => {
                write!(f, "object not found: {}", hex::encode(sha))
            }
            PackError::CorruptData(msg) => write!(f, "corrupt LTXP data: {msg}"),
        }
    }
}

impl std::error::Error for PackError {}

impl From<SourceError> for PackError {
    fn from(value: SourceError) -> Self {
        PackError::ExternalSourceError(value)
    }
}

/// Explicit, non-conflated outcome of reading an object or byte range from a pack.
///
/// Callers can always distinguish absent objects, corrupt data, incomplete packs
/// (e.g. unknown stage/codec id), and objects requiring an external [`crate::pack::Source`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Object or requested byte range was found, verified, and restored.
    Found(Vec<u8>),
    /// Requested object digest or manifest alias does not exist in this pack.
    Absent,
    /// Stored bytes failed integrity, framing, or limit verification.
    Corrupt(String),
    /// Pack cannot decode this object with current registries or has truncated data
    /// (e.g. unknown stage id or unknown block codec id).
    Incomplete(String),
    /// Object (or a chunk borrowed by it) requires a host [`crate::pack::Source`] that
    /// was not supplied or could not supply the blob.
    ExternalNeeded {
        /// Declared external source kind (e.g. `"blob"`, `"git"`).
        kind: String,
        /// Human-readable reason the external source could not satisfy the read.
        reason: String,
    },
}

impl ReadOutcome {
    /// Classify a [`PackError`] from a read operation into the corresponding [`ReadOutcome`].
    pub fn from_error(err: PackError) -> Self {
        match err {
            PackError::ObjectNotFound(_) => ReadOutcome::Absent,
            PackError::UnknownStage(s) => ReadOutcome::Incomplete(format!("unknown stage: {s}")),
            PackError::UnknownCodec(c) => ReadOutcome::Incomplete(format!("unknown codec: {c}")),
            PackError::Truncated => ReadOutcome::Incomplete("truncated pack data".to_string()),
            PackError::ExternalSourceMissing { kind } => ReadOutcome::ExternalNeeded {
                reason: format!("no external Source provided for kind '{kind}'"),
                kind,
            },
            PackError::ExternalSourceError(e) => ReadOutcome::ExternalNeeded {
                kind: "external".to_string(),
                reason: e.to_string(),
            },
            other => ReadOutcome::Corrupt(other.to_string()),
        }
    }
}

/// Resource and safety limits enforced when decoding untrusted LTXP v2 inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum uncompressed size of any single block (default: 128 MiB).
    pub max_block_raw_len: usize,
    /// Maximum uncompressed size of any metadata table (default: 64 MiB).
    pub max_table_len: usize,
    /// Maximum reconstructed size of any single object (default: 64 MiB).
    pub max_object_len: usize,
    /// Maximum number of objects in a pack (default: 1,000,000).
    pub max_objects: usize,
    /// Maximum number of unique chunks in a pack (default: 5,000,000).
    pub max_chunks: usize,
    /// Maximum number of blocks in a pack (default: 65,536).
    pub max_blocks: usize,
    /// Maximum unwrap nesting depth (default: 4, per spec).
    pub max_unwrap_depth: usize,
    /// Maximum total expanded bytes allowed during unwrap of one object (default: 32 MiB).
    pub max_unwrap_expanded: usize,
    /// Maximum distinct blocks a single read operation may decompress (default: 64).
    pub max_blocks_per_read: usize,
    /// Cumulative allocation budget charged across open/read operations (default: 256 MiB).
    pub max_total_alloc: usize,
    /// Maximum total object slices across all objects in a pack (default: 65,536).
    pub max_total_object_slices: usize,
    /// Maximum combined byte size of `PackReader` block and chunk caches (default: 64 MiB).
    pub max_cache_bytes: usize,
    /// Maximum memory in bytes an `xz/1` stream decoder may allocate (default: 128 MiB).
    pub max_xz_decoder_mem: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_block_raw_len: 128 * 1024 * 1024,
            max_table_len: 64 * 1024 * 1024,
            max_object_len: 64 * 1024 * 1024,
            max_objects: 1_000_000,
            max_chunks: 5_000_000,
            max_blocks: 65_536,
            max_unwrap_depth: 4,
            max_unwrap_expanded: 32 * 1024 * 1024,
            max_blocks_per_read: 64,
            max_total_alloc: 256 * 1024 * 1024,
            max_total_object_slices: 65_536,
            max_cache_bytes: 64 * 1024 * 1024,
            max_xz_decoder_mem: 128 * 1024 * 1024,
        }
    }
}

/// Checked cursor over an untrusted byte slice. Never panics.
#[derive(Debug, Clone)]
pub(crate) struct CursorReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> CursorReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn read_u8(&mut self) -> Result<u8, PackError> {
        let b = *self.data.get(self.pos).ok_or(PackError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    pub fn read_u32_le(&mut self) -> Result<u32, PackError> {
        let s = self.read_exact_slice(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], PackError> {
        let s = self.read_exact_slice(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(s);
        Ok(out)
    }

    pub fn read_exact_slice(&mut self, len: usize) -> Result<&'a [u8], PackError> {
        let end = self.pos.checked_add(len).ok_or(PackError::Truncated)?;
        if end > self.data.len() {
            return Err(PackError::Truncated);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_varint_u32(&mut self) -> Result<u32, PackError> {
        let mut res = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = self.read_u8()?;
            if shift == 28 && (b & 0xF0) != 0 {
                return Err(PackError::InvalidVarint);
            }
            res |= ((b & 0x7F) as u32) << shift;
            if b < 0x80 {
                return Ok(res);
            }
            shift += 7;
        }
        Err(PackError::InvalidVarint)
    }

    pub fn read_varint_u64(&mut self) -> Result<u64, PackError> {
        let mut res = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.read_u8()?;
            if shift == 63 && b > 1 {
                return Err(PackError::InvalidVarint);
            }
            res |= ((b & 0x7F) as u64) << shift;
            if b < 0x80 {
                return Ok(res);
            }
            shift += 7;
        }
        Err(PackError::InvalidVarint)
    }

    pub fn read_len_prefixed_bytes(
        &mut self,
        max_len: usize,
        what: &'static str,
    ) -> Result<&'a [u8], PackError> {
        let len = self.read_varint_u32()? as usize;
        if len > max_len {
            return Err(PackError::AllocationLimitExceeded(what));
        }
        self.read_exact_slice(len)
    }

    pub fn read_len_prefixed_str(
        &mut self,
        max_len: usize,
        what: &'static str,
    ) -> Result<String, PackError> {
        let bytes = self.read_len_prefixed_bytes(max_len, what)?;
        let s = std::str::from_utf8(bytes).map_err(|_| PackError::InvalidUtf8)?;
        Ok(s.to_string())
    }
}

/// Encode a `u32` as unsigned LEB128 varint.
#[inline]
pub(crate) fn encode_varint_u32(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Encode a `u64` as unsigned LEB128 varint.
#[inline]
pub(crate) fn encode_varint_u64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Encode a length-prefixed byte slice.
pub(crate) fn encode_len_prefixed(bytes: &[u8], out: &mut Vec<u8>) {
    encode_varint_u32(bytes.len() as u32, out);
    out.extend_from_slice(bytes);
}

/// Compute SHA-256 digest of a byte slice.
#[inline]
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Allocate a `Vec<T>` only if `count <= max_count` and `count` cannot exceed remaining bytes
/// when each element requires at least `min_bytes_per_elem`.
pub(crate) fn checked_vec_capacity<T>(
    count: usize,
    max_count: usize,
    remaining_bytes: usize,
    min_bytes_per_elem: usize,
    what: &'static str,
) -> Result<Vec<T>, PackError> {
    if count > max_count {
        return Err(PackError::AllocationLimitExceeded(what));
    }
    if min_bytes_per_elem > 0 {
        let min_needed = count
            .checked_mul(min_bytes_per_elem)
            .ok_or(PackError::AllocationLimitExceeded(what))?;
        if min_needed > remaining_bytes {
            return Err(PackError::Truncated);
        }
    }
    Ok(Vec::with_capacity(count.min(65_536)))
}
