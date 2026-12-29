/**
 * The `llmtxt/pack` API for browsers and workers. Await init() with the URL,
 * bytes or compiled module of `llmtxt/pack/web.wasm` before the first call.
 * @module pack/web
 */
import { createWebWasm } from '../web-wasm.js';
import { createPack } from './api.js';

export type { InitSource } from '../web-wasm.js';
/**
 * Await this entry's init() before use, even if the other browser entry is
 * ready. Both currently share one load. Later and concurrent calls ignore
 * their source, and the next call retries after a failed load.
 */
const { init, webWasm } = createWebWasm();
export { init };
export type * from './api.js';
export const { build, open } = createPack(webWasm);
