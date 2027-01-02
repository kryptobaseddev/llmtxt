import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';

// The crypto module of Node is about ten times faster on large input. Browsers have no
// synchronous digest. Looking it up here keeps node:crypto out of the import graph.
const nodeHash = globalThis.process?.getBuiltinModule?.('crypto')?.hash;

/** SHA-256 of raw bytes, as lowercase hexadecimal. */
export function hashBlob(data: Uint8Array): string {
  // Node would also hash strings and other views, which the portable code refuses.
  // The tag also accepts a Uint8Array of another realm, such as a vm context.
  if (Object.prototype.toString.call(data) !== '[object Uint8Array]') {
    throw new TypeError('expected Uint8Array');
  }
  // The one-shot function costs less than a hash object on short input.
  return nodeHash ? nodeHash('sha256', data, 'hex') : bytesToHex(sha256(data));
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
