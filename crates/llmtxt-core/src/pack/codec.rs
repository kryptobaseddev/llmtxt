//! Pluggable block codecs for LTXP v2, keyed by versioned ASCII identifier.
//!
//! - `zstd/1` is always built and available on `wasm32-unknown-unknown`.
//! - `xz/1` is gated behind the `pack-xz` Cargo feature.
//! - Unknown codec ids always fail with [`PackError::UnknownCodec`]; readers never guess.

use crate::pack::error::{Limits, PackError};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

/// Standard zstd block codec identifier (required, available on wasm32).
pub const CODEC_ZSTD_1: &str = "zstd/1";
/// Optional LZMA2/xz block codec identifier (requires `pack-xz` feature).
pub const CODEC_XZ_1: &str = "xz/1";
/// Uncompressed identity block codec identifier (useful for tiny blocks and tests).
pub const CODEC_RAW_1: &str = "raw/1";

/// Pluggable block compression codec.
pub trait BlockCodec: Send + Sync {
    /// Versioned ASCII codec identifier (e.g. `"zstd/1"`).
    fn id(&self) -> &str;

    /// Compress `raw` bytes deterministically.
    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError>;

    /// Decompress `compressed` bytes, enforcing both `expected_raw_len` and `limits`.
    fn decompress(
        &self,
        compressed: &[u8],
        expected_raw_len: usize,
        limits: &Limits,
    ) -> Result<Vec<u8>, PackError>;
}

/// Uncompressed pass-through block codec (`raw/1`).
#[derive(Debug, Default, Clone, Copy)]
pub struct RawCodec;

impl BlockCodec for RawCodec {
    fn id(&self) -> &str {
        CODEC_RAW_1
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError> {
        Ok(raw.to_vec())
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_raw_len: usize,
        limits: &Limits,
    ) -> Result<Vec<u8>, PackError> {
        if expected_raw_len > limits.max_block_raw_len
            || compressed.len() > limits.max_block_raw_len
        {
            return Err(PackError::AllocationLimitExceeded("raw block"));
        }
        if compressed.len() != expected_raw_len {
            return Err(PackError::CorruptData(format!(
                "raw/1 block length mismatch: {} != {}",
                compressed.len(),
                expected_raw_len
            )));
        }
        Ok(compressed.to_vec())
    }
}

/// Zstandard block codec (`zstd/1`), available on both native and `wasm32-unknown-unknown`.
#[derive(Debug, Clone, Copy)]
pub struct ZstdCodec {
    /// Compression level (1..=22; default 19 for solid blocks).
    pub level: i32,
}

impl Default for ZstdCodec {
    fn default() -> Self {
        Self { level: 19 }
    }
}

impl BlockCodec for ZstdCodec {
    fn id(&self) -> &str {
        CODEC_ZSTD_1
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError> {
        zstd::encode_all(Cursor::new(raw), self.level)
            .map_err(|e| PackError::CodecFailed(format!("zstd/1 compress: {e}")))
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_raw_len: usize,
        limits: &Limits,
    ) -> Result<Vec<u8>, PackError> {
        if expected_raw_len > limits.max_block_raw_len {
            return Err(PackError::AllocationLimitExceeded("zstd/1 raw_len"));
        }
        let decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed))
            .map_err(|e| PackError::CodecFailed(format!("zstd/1 decoder init: {e}")))?;
        let cap = limits
            .max_block_raw_len
            .min(expected_raw_len.saturating_add(1));
        let mut out = Vec::with_capacity(expected_raw_len.min(1 << 20));
        decoder
            .take(cap as u64)
            .read_to_end(&mut out)
            .map_err(|e| PackError::CodecFailed(format!("zstd/1 decompress: {e}")))?;
        if out.len() != expected_raw_len {
            return Err(PackError::CorruptData(format!(
                "zstd/1 decoded length mismatch: {} != {}",
                out.len(),
                expected_raw_len
            )));
        }
        Ok(out)
    }
}

/// LZMA2/xz block codec (`xz/1`), enabled by the `pack-xz` feature.
#[cfg(feature = "pack-xz")]
#[derive(Debug, Clone, Copy)]
pub struct XzCodec {
    /// Preset level 0..=9 (default 6 for fast live, 9 for archive).
    pub level: u32,
    /// Enable LZMA2 extreme mode (`xz -9e`).
    pub extreme: bool,
}

#[cfg(feature = "pack-xz")]
impl Default for XzCodec {
    fn default() -> Self {
        Self {
            level: 6,
            extreme: false,
        }
    }
}

#[cfg(feature = "pack-xz")]
impl BlockCodec for XzCodec {
    fn id(&self) -> &str {
        CODEC_XZ_1
    }

    fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError> {
        use std::io::Write;
        let preset = if self.extreme {
            self.level.min(9) | (1u32 << 31)
        } else {
            self.level.min(9)
        };
        let stream = xz2::stream::Stream::new_easy_encoder(preset, xz2::stream::Check::Crc64)
            .map_err(|e| PackError::CodecFailed(format!("xz/1 encoder init: {e}")))?;
        let mut enc = xz2::write::XzEncoder::new_stream(Vec::new(), stream);
        enc.write_all(raw)
            .map_err(|e| PackError::CodecFailed(format!("xz/1 write: {e}")))?;
        enc.finish()
            .map_err(|e| PackError::CodecFailed(format!("xz/1 finish: {e}")))
    }

    fn decompress(
        &self,
        compressed: &[u8],
        expected_raw_len: usize,
        limits: &Limits,
    ) -> Result<Vec<u8>, PackError> {
        if expected_raw_len > limits.max_block_raw_len {
            return Err(PackError::AllocationLimitExceeded("xz/1 raw_len"));
        }
        let stream = xz2::stream::Stream::new_stream_decoder(limits.max_xz_decoder_mem, 0)
            .map_err(|e| PackError::CodecFailed(format!("xz/1 decoder init: {e}")))?;
        let dec = xz2::read::XzDecoder::new_stream(Cursor::new(compressed), stream);
        let cap = limits
            .max_block_raw_len
            .min(expected_raw_len.saturating_add(1));
        let mut out = Vec::with_capacity(expected_raw_len.min(1 << 20));
        dec.take(cap as u64)
            .read_to_end(&mut out)
            .map_err(|e| PackError::CodecFailed(format!("xz/1 decompress: {e}")))?;
        if out.len() != expected_raw_len {
            return Err(PackError::CorruptData(format!(
                "xz/1 decoded length mismatch: {} != {}",
                out.len(),
                expected_raw_len
            )));
        }
        Ok(out)
    }
}

/// Registry mapping versioned ASCII codec identifiers to [`BlockCodec`] implementations.
#[derive(Clone)]
pub struct CodecRegistry {
    codecs: BTreeMap<String, Arc<dyn BlockCodec>>,
}

impl Default for CodecRegistry {
    fn default() -> Self {
        Self::with_defaults(19, 6, false)
    }
}

impl CodecRegistry {
    /// Construct a registry with built-in codecs (`raw/1`, `zstd/1`, and `xz/1` if enabled).
    pub fn with_defaults(zstd_level: i32, _xz_level: u32, _xz_extreme: bool) -> Self {
        let mut reg = Self {
            codecs: BTreeMap::new(),
        };
        reg.register(Box::new(RawCodec));
        reg.register(Box::new(ZstdCodec { level: zstd_level }));
        #[cfg(feature = "pack-xz")]
        reg.register(Box::new(XzCodec {
            level: _xz_level,
            extreme: _xz_extreme,
        }));
        reg
    }

    /// Register a custom or overriding block codec by its versioned ASCII id.
    pub fn register(&mut self, codec: Box<dyn BlockCodec>) {
        self.codecs.insert(codec.id().to_string(), Arc::from(codec));
    }

    /// Look up a codec by id; returns [`PackError::UnknownCodec`] if unregistered.
    pub fn get(&self, id: &str) -> Result<&dyn BlockCodec, PackError> {
        self.codecs
            .get(id)
            .map(|b| b.as_ref())
            .ok_or_else(|| PackError::UnknownCodec(id.to_string()))
    }
}
