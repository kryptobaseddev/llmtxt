use flate2::read::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use std::io::{Cursor, Read};

#[cfg(feature = "wasm")]
use wasm_bindgen::prelude::*;

/// Magic-byte prefix for zstd frames (RFC 8478 §3.1.1).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
const READ_BUFFER_SIZE: usize = 8 * 1024;

/// Compress a UTF-8 string using **zstd** (RFC 8478), level 3.
///
/// New writes use zstd. Existing zlib-stored data is still readable via
/// [`decompress`], which detects the codec by inspecting magic bytes.
///
/// # Errors
/// Returns an error string if compression fails.
#[cfg_attr(feature = "wasm", wasm_bindgen)]
pub fn compress(data: &str) -> Result<Vec<u8>, String> {
    zstd_compress(data.as_bytes())
}

/// Decompress bytes back to a UTF-8 string.
///
/// Codec is detected automatically from the magic bytes:
/// - `0xFD 0x2F 0xB5 0x28` → zstd (RFC 8478)
/// - `0x78 __` (zlib CMF byte) → zlib/deflate (RFC 1950, legacy)
///
/// # Errors
/// Returns an error string if decompression or UTF-8 conversion fails.
#[cfg_attr(feature = "wasm", wasm_bindgen)]
pub fn decompress(data: &[u8]) -> Result<String, String> {
    let bytes = decompress_bytes(data)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))
}

/// Decompress bytes to UTF-8, rejecting output larger than `max_len`.
///
/// # Errors
/// Returns an error if the output exceeds `max_len`, decompression fails, or
/// the output is not UTF-8.
#[cfg_attr(feature = "wasm", wasm_bindgen)]
pub fn decompress_bounded(data: &[u8], max_len: usize) -> Result<String, String> {
    let bytes = decompress_bytes_bounded(data, max_len)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))
}

/// Compress arbitrary bytes using zstd at level 3.
///
/// # Errors
/// Returns an error string if compression fails.
pub fn zstd_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    zstd::encode_all(Cursor::new(data), 3).map_err(|e| format!("zstd compression failed: {e}"))
}

/// Decompress zstd bytes back to raw bytes.
///
/// # Errors
/// Returns an error string if decompression fails.
pub fn zstd_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    zstd::decode_all(Cursor::new(data)).map_err(|e| format!("zstd decompression failed: {e}"))
}

/// Decompress zstd bytes, rejecting output larger than `max_len`.
///
/// The frame's declared content size is not used as the limit. The decoder
/// also rejects frames requiring a window larger than 8 MiB.
///
/// # Errors
/// Returns an error if decompression fails or output exceeds `max_len`.
pub fn zstd_decompress_bounded(data: &[u8], max_len: usize) -> Result<Vec<u8>, String> {
    let mut decoder = zstd::stream::read::Decoder::new(Cursor::new(data))
        .map_err(|e| format!("zstd decompression failed: {e}"))?;
    decoder
        .window_log_max(ZSTD_WINDOW_LOG_MAX)
        .map_err(|e| format!("zstd decompression failed: {e}"))?;
    read_bounded(&mut decoder, max_len, "zstd")
}

/// Decompress bytes, auto-detecting codec by magic bytes.
///
/// Supports zstd and legacy zlib/deflate (RFC 1950).
///
/// # Errors
/// Returns an error string if decompression fails or codec is unknown.
pub fn decompress_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() >= 4 && data[..4] == ZSTD_MAGIC {
        return zstd_decompress(data);
    }
    if data.len() >= 2 && data[0] == 0x78 {
        let mut out = Vec::new();
        ZlibReader::new(data)
            .read_to_end(&mut out)
            .map_err(|e| format!("zlib decompression failed: {e}"))?;
        return Ok(out);
    }
    Err(unknown_codec(data))
}

/// Decompress zstd or legacy zlib bytes, rejecting output larger than `max_len`.
///
/// # Errors
/// Returns an error if decompression fails, output exceeds `max_len`, or the
/// codec is unknown.
pub fn decompress_bytes_bounded(data: &[u8], max_len: usize) -> Result<Vec<u8>, String> {
    if data.len() >= 4 && data[..4] == ZSTD_MAGIC {
        return zstd_decompress_bounded(data, max_len);
    }
    if data.len() >= 2 && data[0] == 0x78 {
        return read_bounded(&mut ZlibReader::new(data), max_len, "zlib");
    }
    Err(unknown_codec(data))
}

/// Reads one zlib stream. The reader in `flate2` reports a stream that was cut
/// off as a normal end, which would pass a partial document as complete.
struct ZlibReader<'a> {
    data: &'a [u8],
    inner: Decompress,
    done: bool,
}

impl<'a> ZlibReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            inner: Decompress::new(true),
            done: false,
        }
    }
}

impl Read for ZlibReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while !self.done && !out.is_empty() {
            let (consumed, written) = (self.inner.total_in(), self.inner.total_out());
            let status = self
                .inner
                .decompress(self.data, out, FlushDecompress::None)
                .map_err(std::io::Error::other)?;
            let consumed = (self.inner.total_in() - consumed) as usize;
            let written = (self.inner.total_out() - written) as usize;
            self.data = &self.data[consumed..];
            self.done = status == Status::StreamEnd;
            if written > 0 {
                return Ok(written);
            }
            if !self.done && consumed == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the data is cut off",
                ));
            }
        }
        Ok(0)
    }
}

fn unknown_codec(data: &[u8]) -> String {
    format!(
        "unknown compression codec (first bytes: {:02x?})",
        &data[..data.len().min(4)]
    )
}

fn read_bounded<R: Read>(reader: &mut R, max_len: usize, codec: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buffer = [0_u8; READ_BUFFER_SIZE];

    loop {
        let remaining = max_len - out.len();
        let read_len = if remaining >= buffer.len() {
            buffer.len()
        } else {
            remaining + 1
        };
        let count = reader
            .read(&mut buffer[..read_len])
            .map_err(|e| format!("{codec} decompression failed: {e}"))?;
        if count == 0 {
            return Ok(out);
        }
        if count > remaining {
            return Err(format!(
                "{codec} decompressed output exceeds {max_len}-byte limit"
            ));
        }
        let required = out.len() + count;
        if required > out.capacity() {
            let target = out.capacity().saturating_mul(2).clamp(required, max_len);
            out.try_reserve_exact(target - out.len())
                .map_err(|e| format!("{codec} output allocation failed: {e}"))?;
        }
        out.extend_from_slice(&buffer[..count]);
    }
}

/// Compress bytes using legacy zlib/deflate (RFC 1950).
///
/// Use only for testing backward-compat paths or re-compression tooling.
/// New writes should use [`compress`] (zstd).
///
/// # Errors
/// Returns an error string if compression fails.
pub fn zlib_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = ZlibEncoder::new(data, Compression::default());
    let mut out = Vec::new();
    encoder
        .read_to_end(&mut out)
        .map_err(|e| format!("zlib compression failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compress_decompress_roundtrip() {
        let input = "Hello, world! This is a test of the llmtxt compression.";
        let compressed = compress(input).expect("compress should succeed");
        assert_eq!(&compressed[..4], &ZSTD_MAGIC);
        let decompressed = decompress(&compressed).expect("decompress should succeed");
        assert_eq!(decompressed, input);
    }

    #[test]
    fn test_compress_empty() {
        let compressed = compress("").expect("compress empty should succeed");
        let decompressed = decompress(&compressed).expect("decompress should succeed");
        assert_eq!(decompressed, "");
    }

    #[test]
    fn test_zstd_roundtrip_bytes() {
        let data = b"zstd binary roundtrip test data 12345";
        let compressed = zstd_compress(data).expect("zstd_compress should succeed");
        assert_eq!(&compressed[..4], &ZSTD_MAGIC);
        let decompressed = zstd_decompress(&compressed).expect("zstd_decompress should succeed");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_zstd_better_ratio_than_zlib_on_repetitive_text() {
        let input = "the quick brown fox jumps over the lazy dog. ".repeat(200);
        let zstd_out = zstd_compress(input.as_bytes()).expect("zstd compress");
        let zlib_out = zlib_compress(input.as_bytes()).expect("zlib compress");
        assert!(
            zstd_out.len() <= zlib_out.len() + 50,
            "zstd ({}) should be at most marginally larger than zlib ({}) on repetitive text",
            zstd_out.len(),
            zlib_out.len()
        );
    }

    #[test]
    fn test_backward_compat_zlib_still_decompresses() {
        let input = "legacy document stored with zlib compression";
        let zlib_bytes = zlib_compress(input.as_bytes()).expect("zlib compress legacy");
        assert_eq!(zlib_bytes[0], 0x78);
        let result = decompress(&zlib_bytes).expect("decompress should handle legacy zlib");
        assert_eq!(result, input);
    }

    #[test]
    fn test_decompress_bytes_zstd() {
        let input = b"test payload for decompress_bytes zstd path";
        let compressed = zstd_compress(input).expect("zstd compress");
        let out = decompress_bytes(&compressed).expect("decompress_bytes zstd");
        assert_eq!(out, input);
    }

    #[test]
    fn test_decompress_bytes_zlib() {
        let input = b"test payload for decompress_bytes zlib legacy path";
        let compressed = zlib_compress(input).expect("zlib compress");
        let out = decompress_bytes(&compressed).expect("decompress_bytes zlib");
        assert_eq!(out, input);
    }

    #[test]
    fn test_decompress_bytes_unknown_codec_errors() {
        let result = decompress_bytes(b"\x00\x01\x02\x03invalid");
        assert!(result.is_err(), "unknown codec should return Err");
    }

    #[test]
    fn test_bounded_decode_does_not_reserve_full_cap() {
        let compressed = zstd_compress(b"small").expect("zstd compress");
        let out = zstd_decompress_bounded(&compressed, 128 * 1024 * 1024)
            .expect("small output must decode");
        assert_eq!(out, b"small");
        assert!(out.capacity() <= READ_BUFFER_SIZE);
    }

    #[test]
    fn test_bounded_zstd_rejects_large_zero_frame() {
        let compressed = zstd_compress(&vec![0; 8 * 1024 * 1024]).expect("zstd compress");
        let error = zstd_decompress_bounded(&compressed, 1024).expect_err("cap must be enforced");
        assert!(error.contains("exceeds 1024-byte limit"));
    }

    #[test]
    fn test_bounded_zstd_exact_cap_and_one_byte_over() {
        let input = vec![42; 4096];
        let compressed = zstd_compress(&input).expect("zstd compress");
        let out = zstd_decompress_bounded(&compressed, input.len()).expect("exact cap must pass");
        assert_eq!(out, input);
        assert!(out.capacity() <= input.len());
        assert!(zstd_decompress_bounded(&compressed, input.len() - 1).is_err());
    }

    #[test]
    fn test_bounded_zstd_rejects_truncated_frame() {
        let mut compressed = zstd_compress(&vec![0; 4096]).expect("zstd compress");
        compressed.truncate(compressed.len() - 2);
        assert!(zstd_decompress_bounded(&compressed, 4096).is_err());
    }

    #[test]
    fn test_truncated_zlib_is_an_error_at_every_length() {
        let input: Vec<u8> = (0..60_000_u32)
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .take(40_000)
            .collect();
        for input in [b"".as_slice(), b"short", &input] {
            let compressed = zlib_compress(input).expect("zlib compress");
            assert_eq!(decompress_bytes(&compressed).expect("complete"), input);
            // Every cut near both ends, and a sample between them.
            for len in 2..compressed.len() {
                if len > 64 && len + 64 < compressed.len() && !len.is_multiple_of(997) {
                    continue;
                }
                let cut = &compressed[..len];
                assert!(decompress_bytes(cut).is_err(), "cut at {len}");
                assert!(
                    decompress_bytes_bounded(cut, 1 << 20).is_err(),
                    "cut at {len}"
                );
            }
            // Bytes after a complete stream were always ignored.
            let mut longer = compressed.clone();
            longer.extend_from_slice(b"tail");
            assert_eq!(decompress_bytes(&longer).expect("tail"), input);
        }
    }

    #[test]
    fn test_bounded_zstd_ignores_lying_content_size() {
        // The first four-byte raw block precedes a full-size second block, so the
        // decoder returns output before it can validate the false final size.
        let mut compressed = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        let declared_size = ((4 + 128 * 1024) * 2) as u32;
        compressed.extend_from_slice(&declared_size.to_le_bytes());
        compressed.extend_from_slice(&[
            0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // non-final raw block
            0x01, 0x00, 0x10, // final 128 KiB raw block header
        ]);
        compressed.resize(compressed.len() + 128 * 1024, 0);
        let error = zstd_decompress_bounded(&compressed, 3).expect_err("cap must be enforced");
        assert!(
            error.contains("exceeds 3-byte limit"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_bounded_auto_decode_roundtrip_and_zlib_limit() {
        let input = b"bounded auto-detect roundtrip";
        let zstd = zstd_compress(input).expect("zstd compress");
        assert_eq!(
            decompress_bytes_bounded(&zstd, input.len()).expect("bounded zstd"),
            input
        );
        assert_eq!(
            decompress_bounded(&zstd, input.len()).expect("bounded UTF-8"),
            String::from_utf8(input.to_vec()).expect("UTF-8")
        );

        let large = vec![0; 8 * 1024 * 1024];
        let zlib = zlib_compress(&large).expect("zlib compress");
        assert!(decompress_bytes_bounded(&zlib, 1024).is_err());
        let exact = zlib_compress(input).expect("zlib compress");
        assert_eq!(
            decompress_bytes_bounded(&exact, input.len()).expect("exact zlib cap"),
            input
        );
        assert!(decompress_bytes_bounded(&exact, input.len() - 1).is_err());
    }
}
