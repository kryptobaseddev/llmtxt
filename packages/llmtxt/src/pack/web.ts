/**
 * The `llmtxt/pack` API for browsers and workers. Await init() with the URL,
 * bytes or compiled module of `llmtxt/pack/web.wasm` before the first call.
 * @module pack/web
 */
import { webWasm } from '../web-wasm.js';
import { createPack } from './api.js';

export { init, type InitSource } from '../web-wasm.js';
export type * from './api.js';
export const { build, open } = createPack(webWasm);
