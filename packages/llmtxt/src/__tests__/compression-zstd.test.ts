/**
 * T752 + T754: WASM-level zstd compression tests.
 *
 * Verifies the Rust zstd bindings exposed through the llmtxt package:
 *   1. compress() / decompress() round-trip via zstd.
 *   2. zstdCompressBytes() / zstdDecompressBytes() for raw binary payloads.
 *   3. Backward compat: decompress() decodes legacy zlib bytes.
 *   4. Magic-byte detection routing.
 *
 * T756 note: these tests serve as living proof that the API contract in
 * docs/api/compression.md is accurate.
 */

import assert from "node:assert/strict";
import zlib from "node:zlib";
import { describe, it } from "node:test";
import {
  compress,
  decompress,
  decompressBounded,
  structuredDiff,
  zstdCompressBytes,
  zstdDecompressBytes,
  zstdDecompressBytesBounded,
} from "../compression.js";
import { applyPatch, createPatch } from "../patch.js";
import { CONTENT_LIMITS, DEFAULT_MAX_DECOMPRESSED_BYTES } from "../types.js";

// RFC 8478 §3.1.1 — 0xFD2FB528 in little-endian byte order
const ZSTD_MAGIC = new Uint8Array([0x28, 0xb5, 0x2f, 0xfd]);

// RFC 8478 §3.1.1: zstd frame magic = 0xFD2FB528 in little-endian = [0x28, 0xB5, 0x2F, 0xFD]
function bufStartsWithZstd(buf: Buffer): boolean {
  return (
    buf[0] === 0x28 &&
    buf[1] === 0xb5 &&
    buf[2] === 0x2f &&
    buf[3] === 0xfd
  );
}

describe("compress / decompress (zstd, T752 + T754)", () => {
  it("compress() produces zstd output", async () => {
    const out = await compress("llmtxt zstd test");
    assert.ok(bufStartsWithZstd(out), "output must start with zstd magic bytes");
  });

  it("rejects unknown codec bytes", async () => {
    await assert.rejects(
      () => decompress(Buffer.from([0, 1, 2, 3, 4])),
      /unknown compression codec|decompression failed/i,
    );
  });

  it("compress + decompress round-trip", async () => {
    const texts = [
      "",
      "hello world",
      "# Markdown\n\nWith **bold** and `code`.",
      "日本語テスト",
      "a".repeat(10_000),
    ];
    for (const text of texts) {
      const c = await compress(text);
      const d = await decompress(c);
      assert.strictEqual(d, text, `round-trip failed for: ${text.slice(0, 40)}`);
    }
  });

  it("decompress handles legacy zlib-compressed bytes (backward compat)", async () => {
    const input = "legacy content compressed with zlib before T708 migration";
    const zlibBytes = await new Promise<Buffer>((resolve, reject) => {
      zlib.deflate(Buffer.from(input), (err, buf) => {
        if (err) reject(err);
        else resolve(buf);
      });
    });
    assert.strictEqual(zlibBytes[0], 0x78, "zlib output must start with 0x78");
    const result = await decompress(zlibBytes);
    assert.strictEqual(result, input);
  });
});

describe("zstdCompressBytes / zstdDecompressBytes (T752 raw binary API)", () => {
  it("round-trip binary bytes", () => {
    const data = new Uint8Array([1, 2, 3, 4, 5, 0xff, 0xfe, 0x00, 42, 99]);
    const compressed = zstdCompressBytes(data);
    assert.deepStrictEqual(
      compressed.slice(0, 4),
      ZSTD_MAGIC,
      "compressed bytes must start with zstd magic"
    );
    const decompressed = zstdDecompressBytes(compressed);
    assert.deepStrictEqual(
      Array.from(decompressed),
      Array.from(data),
      "binary round-trip must be lossless"
    );
  });

  it("compresses large repetitive payload", () => {
    const data = new TextEncoder().encode("repeat ".repeat(5000));
    const compressed = zstdCompressBytes(data);
    assert.ok(
      compressed.length < data.length,
      `zstd should compress repetitive data: ${compressed.length} >= ${data.length}`
    );
  });

  it("empty bytes round-trip", () => {
    const data = new Uint8Array(0);
    const c = zstdCompressBytes(data);
    const d = zstdDecompressBytes(c);
    assert.strictEqual(d.length, 0);
  });
});

describe("bounded decompression (T862)", () => {
  it("rejects a large zero frame with a small cap", () => {
    const compressed = zstdCompressBytes(new Uint8Array(8 * 1024 * 1024));
    assert.throws(
      () => zstdDecompressBytesBounded(compressed, 1024),
      { name: "Error", message: /exceeds 1024-byte limit/ }
    );
  });

  it("refuses legacy zlib data that was cut off", async () => {
    const compressed = zlib.deflateSync(Buffer.from("legacy document ".repeat(40)));
    const cut = compressed.subarray(0, compressed.length - 6);
    await assert.rejects(decompressBounded(cut), { name: "Error", message: /cut off/ });
    await assert.rejects(decompress(cut));
  });

  it("accepts output exactly at the cap and rejects one byte over", () => {
    const input = new Uint8Array(4096).fill(42);
    const compressed = zstdCompressBytes(input);
    assert.deepStrictEqual(
      zstdDecompressBytesBounded(compressed, input.length),
      input
    );
    assert.throws(() => zstdDecompressBytesBounded(compressed, input.length - 1));
  });

  it("rejects limits that WASM would wrap to another number", async () => {
    const compressed = zstdCompressBytes(new Uint8Array(16));
    for (const limit of [-1, Number.NaN, 1.5, 2 ** 32]) {
      assert.throws(() => zstdDecompressBytesBounded(compressed, limit), RangeError);
      await assert.rejects(decompressBounded(await compress("text"), limit), RangeError);
    }
  });

  it("rejects a truncated frame", () => {
    const compressed = zstdCompressBytes(new Uint8Array(4096));
    assert.throws(() =>
      zstdDecompressBytesBounded(compressed.slice(0, -2), 4096)
    );
  });

  it("bounds a frame whose declared content size is false", () => {
    // The first four-byte raw block precedes a full-size second block, so the
    // decoder returns output before it can validate the false final size.
    const lyingFrame = new Uint8Array(19 + 128 * 1024);
    lyingFrame.set([0x28, 0xb5, 0x2f, 0xfd, 0xa0]);
    new DataView(lyingFrame.buffer).setUint32(5, (4 + 128 * 1024) * 2, true);
    lyingFrame[9] = 0x20;
    lyingFrame.set([0x01, 0x00, 0x10], 16);
    assert.throws(
      () => zstdDecompressBytesBounded(lyingFrame, 3),
      /exceeds 3-byte limit/
    );
  });

  it("bounds legacy zlib output and preserves valid round-trips", async () => {
    const input = Buffer.from("legacy bounded zlib round-trip");
    const compressed = zlib.deflateSync(input);
    assert.strictEqual(await decompressBounded(compressed, input.length), input.toString());
    await assert.rejects(decompressBounded(compressed, input.length - 1));

    const large = zlib.deflateSync(Buffer.alloc(8 * 1024 * 1024));
    await assert.rejects(decompressBounded(large, 1024), /exceeds 1024-byte limit/);
  });

  it("reads maximum-size multibyte content above the 5 MiB validation limit", async () => {
    const input = "😀".repeat((5 * 1024 * 1024) / 2);
    assert.strictEqual(input.length, 5 * 1024 * 1024);
    assert.strictEqual(Buffer.byteLength(input), CONTENT_LIMITS.maxDocumentSize);
    const compressed = await compress(input);
    assert.strictEqual(await decompressBounded(compressed), input);
  });

  it("reads, patches, and overwrites a maximum-size document", async () => {
    const input = "a".repeat(CONTENT_LIMITS.maxDocumentSize);
    const compressed = await compress(input);
    const currentContent = await decompressBounded(compressed);
    const grown = `${input}\n${"b".repeat(CONTENT_LIMITS.maxPatchSize)}`;
    const patched = applyPatch(currentContent, createPatch(currentContent, grown));
    assert.strictEqual(patched, grown);

    const patchedCompressed = await compress(patched);
    const oldContent = await decompressBounded(patchedCompressed);
    const overwritten = "replacement";
    assert.ok(structuredDiff(oldContent, overwritten).addedLineCount > 0);
    assert.strictEqual(await decompressBounded(await compress(overwritten)), overwritten);
  });

  it("accepts the largest merge result with the default cap", async () => {
    const merged = "m".repeat(CONTENT_LIMITS.maxDocumentSize * CONTENT_LIMITS.maxMergeSources);
    assert.ok(Buffer.byteLength(merged) < DEFAULT_MAX_DECOMPRESSED_BYTES);
    const compressed = await compress(merged);
    assert.strictEqual(await decompressBounded(compressed), merged);
  });
});
