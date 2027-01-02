//! Error types, bounded allocation limits, and checked binary readers for LTXP v2.
//!
//! Every offset, length, and ordinal read from untrusted pack bytes is validated
//! against both the input slice length and [`Limits`] before any allocation occurs.

use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// Immutable, O(1)-clone interned UTF-8 string backed by `Arc<str>`.
///
/// Used for dictionary-coded pack metadata (`ManifestRow::{task, slug, mime}`,
/// `ObjectRow::stages`, `BlockRow::method`, `RefEdgeRow::kind`, `ReferenceRow::kind`)
/// so repeated references across rows share one allocation instead of cloning strings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SharedStr(Arc<str>);

impl SharedStr {
    /// View as `&str`.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True if both handles share the exact same underlying interned string allocation.
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Default for SharedStr {
    fn default() -> Self {
        Self(Arc::from(""))
    }
}

impl Deref for SharedStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SharedStr {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for SharedStr {
    #[inline]
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SharedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SharedStr {
    fn from(s: &str) -> Self {
        Self(Arc::from(s))
    }
}

impl From<String> for SharedStr {
    fn from(s: String) -> Self {
        Self(Arc::from(s))
    }
}

impl From<Arc<str>> for SharedStr {
    fn from(s: Arc<str>) -> Self {
        Self(s)
    }
}

impl PartialEq<str> for SharedStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SharedStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for SharedStr {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<SharedStr> for str {
    fn eq(&self, other: &SharedStr) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<SharedStr> for &str {
    fn eq(&self, other: &SharedStr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<SharedStr> for String {
    fn eq(&self, other: &SharedStr) -> bool {
        self.as_str() == other.as_str()
    }
}

/// Cumulative working-memory allocation tracker charged against [`Limits::max_total_alloc`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct AllocBudget {
    used: usize,
    peak: usize,
    limit: usize,
}

impl AllocBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            used: 0,
            peak: 0,
            limit,
        }
    }

    #[inline]
    pub fn charge(&mut self, bytes: usize, what: &'static str) -> Result<(), PackError> {
        self.used = self
            .used
            .checked_add(bytes)
            .ok_or(PackError::AllocationLimitExceeded(what))?;
        if self.used > self.peak {
            self.peak = self.used;
        }
        if self.used > self.limit {
            return Err(PackError::AllocationLimitExceeded(what));
        }
        Ok(())
    }

    #[inline]
    pub fn release(&mut self, bytes: usize) {
        self.used = self.used.saturating_sub(bytes);
    }

    #[inline]
    pub fn charge_vec<T>(&mut self, count: usize, what: &'static str) -> Result<(), PackError> {
        let bytes = count
            .checked_mul(std::mem::size_of::<T>())
            .ok_or(PackError::AllocationLimitExceeded(what))?;
        self.charge(bytes, what)
    }

    #[inline]
    pub fn used(&self) -> usize {
        self.used
    }

    #[inline]
    pub fn peak(&self) -> usize {
        self.peak
    }
}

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
    /// Reconstructed object SHA-256 did not match the expected object digest. In a pack with
    /// short addresses `expected` is the stored one, zeros after its first bytes.
    ObjectDigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// Embedded or external IndexWeb digest did not match the opened pack's canonical digest.
    IndexDigestMismatch {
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
    /// Pack opened cleanly under paged [`Limits`], but eagerly materializing all object rows at
    /// once in [`crate::pack::PackTables::from_flat_bytes`] or `decode_tables_blob` exceeded
    /// `Limits::max_total_alloc`; use the paged [`crate::pack::PackReader`] instead.
    TooLargeForEagerDecode(&'static str),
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
    /// Options or operations that do not work together, for example short addresses with
    /// external objects.
    Unsupported(&'static str),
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
            PackError::IndexDigestMismatch { expected, actual } => write!(
                f,
                "index_web pack_digest mismatch: expected {}, got {}",
                hex::encode(expected),
                hex::encode(actual)
            ),
            PackError::UnknownStage(id) => write!(f, "unknown LTXP stage id: {id}"),
            PackError::UnknownCodec(id) => write!(f, "unknown LTXP block codec id: {id}"),
            PackError::OutOfRangeOrdinal(what) => write!(f, "out-of-range ordinal: {what}"),
            PackError::AllocationLimitExceeded(what) => {
                write!(f, "allocation limit exceeded: {what}")
            }
            PackError::TooLargeForEagerDecode(what) => write!(
                f,
                "pack too large for eager PackTables materialization ({what}); use the paged PackReader (PackReader::from_flat_source or PackReader::from_flat_owned)"
            ),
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
            PackError::Unsupported(what) => write!(f, "not supported: {what}"),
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
    /// Decoded block, chunk and object-page bytes per operation, including cached chunks.
    ///
    /// Unlimited by default, so a pack of any size can be verified and unpacked. Set it when
    /// reading untrusted packs. The WASM binding uses 1 GiB.
    pub max_decode_bytes: usize,
    /// Cumulative working-memory allocation budget charged across open/decode (default: 256 MiB).
    ///
    /// Bounds what a reader allocates at one time — NOT the total on-disk size of an archive.
    pub max_total_alloc: usize,
    /// Maximum number of slices allowed on any single object (default: 4,096).
    ///
    /// Bounds per-object slice reconstruction rather than total objects across the archive.
    pub max_slices_per_object: usize,
    /// Maximum combined byte size of `PackReader` block, chunk, and object-page caches (default: 64 MiB).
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
            max_decode_bytes: usize::MAX,
            max_total_alloc: 256 * 1024 * 1024,
            max_slices_per_object: 4_096,
            max_cache_bytes: 64 * 1024 * 1024,
            max_xz_decoder_mem: 128 * 1024 * 1024,
        }
    }
}

impl Limits {
    /// Return the element-wise stricter (minimum) of `self` and `other`.
    pub fn min_with(&self, other: &Self) -> Self {
        Self {
            max_block_raw_len: self.max_block_raw_len.min(other.max_block_raw_len),
            max_table_len: self.max_table_len.min(other.max_table_len),
            max_object_len: self.max_object_len.min(other.max_object_len),
            max_objects: self.max_objects.min(other.max_objects),
            max_chunks: self.max_chunks.min(other.max_chunks),
            max_blocks: self.max_blocks.min(other.max_blocks),
            max_unwrap_depth: self.max_unwrap_depth.min(other.max_unwrap_depth),
            max_unwrap_expanded: self.max_unwrap_expanded.min(other.max_unwrap_expanded),
            max_blocks_per_read: self.max_blocks_per_read.min(other.max_blocks_per_read),
            max_decode_bytes: self.max_decode_bytes.min(other.max_decode_bytes),
            max_total_alloc: self.max_total_alloc.min(other.max_total_alloc),
            max_slices_per_object: self.max_slices_per_object.min(other.max_slices_per_object),
            max_cache_bytes: self.max_cache_bytes.min(other.max_cache_bytes),
            max_xz_decoder_mem: self.max_xz_decoder_mem.min(other.max_xz_decoder_mem),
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

    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn set_pos(&mut self, pos: usize) -> Result<(), PackError> {
        if pos > self.data.len() {
            return Err(PackError::Truncated);
        }
        self.pos = pos;
        Ok(())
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

    pub fn read_len_prefixed_str_slice(
        &mut self,
        max_len: usize,
        what: &'static str,
    ) -> Result<&'a str, PackError> {
        let bytes = self.read_len_prefixed_bytes(max_len, what)?;
        std::str::from_utf8(bytes).map_err(|_| PackError::InvalidUtf8)
    }

    pub fn read_len_prefixed_str(
        &mut self,
        max_len: usize,
        what: &'static str,
    ) -> Result<String, PackError> {
        Ok(self.read_len_prefixed_str_slice(max_len, what)?.to_string())
    }

    pub fn read_len_prefixed_shared_str_charged<const VALIDATE_ONLY: bool>(
        &mut self,
        max_len: usize,
        what: &'static str,
        budget: &mut AllocBudget,
    ) -> Result<Option<SharedStr>, PackError> {
        let s = self.read_len_prefixed_str_slice(max_len, what)?;
        budget.charge(
            s.len().saturating_add(std::mem::size_of::<SharedStr>()),
            what,
        )?;
        if VALIDATE_ONLY {
            Ok(None)
        } else {
            Ok(Some(SharedStr::from(s)))
        }
    }

    pub fn read_len_prefixed_shared_str(
        &mut self,
        max_len: usize,
        what: &'static str,
        budget: &mut AllocBudget,
    ) -> Result<SharedStr, PackError> {
        Ok(self
            .read_len_prefixed_shared_str_charged::<false>(max_len, what, budget)?
            .expect("VALIDATE_ONLY=false always returns Some"))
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

/// Validate `count <= max_count` and that `count * min_bytes_per_elem <= remaining_bytes`.
pub(crate) fn check_vec_bounds(
    count: usize,
    max_count: usize,
    remaining_bytes: usize,
    min_bytes_per_elem: usize,
    what: &'static str,
) -> Result<(), PackError> {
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
    Ok(())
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
    check_vec_bounds(count, max_count, remaining_bytes, min_bytes_per_elem, what)?;
    Ok(Vec::with_capacity(count.min(65_536)))
}
