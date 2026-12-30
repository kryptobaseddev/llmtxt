/**
 * Build and read lossless LTXP v2 packs in Node. Browsers use `llmtxt/pack/web`.
 *
 * @example
 * ```ts
 * import { build, open } from 'llmtxt/pack';
 * const key = { task: 'notes', slug: 'intro', versionUid: '1' };
 * const bytes = new TextEncoder().encode('Hello\r\n');
 * const pack = open(build([{ ...key, mime: 'text/plain', bytes }]));
 * try {
 *   pack.verify();
 *   const original = pack.read(key);
 * } finally {
 *   pack.close();
 * }
 * ```
 *
 * @module pack
 */
import * as wasmModule from '../../wasm/llmtxt_core.js';
import { createPack } from './api.js';

export type * from './api.js';
export const { build, open } = createPack(() => wasmModule);
