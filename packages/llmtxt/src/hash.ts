import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';

/** SHA-256 of raw bytes, as lowercase hexadecimal. */
export function hashBlob(data: Uint8Array): string {
  return bytesToHex(sha256(data));
}

/** SHA-256 of the same UTF-8 bytes passed to wasm-bindgen. */
export function hashContent(data: string): string {
  return hashBlob(new TextEncoder().encode(data));
}

/** FNV-1a over UTF-8 with wrapping u32 multiplication, as in tfidf.rs. */
export function fnv1aHash(s: string): number {
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(s)) hash = Math.imul(hash ^ byte, 0x01000193);
  return hash >>> 0;
}
