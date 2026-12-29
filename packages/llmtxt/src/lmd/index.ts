/**
 * Linked Markdown v1: scanning, linting, embed expansion, safe HTML rendering,
 * corpus maps and link graphs.
 *
 * All logic lives in `crates/llmtxt-core/src/lmd` (Rust/WASM). This module only
 * adds types and passes JSON across the boundary.
 *
 * @remarks
 * Every {@link Span} is in UTF-8 bytes unless `'utf16'` is passed to
 * {@link scan} or {@link lint}. Line numbers start at 1.
 *
 * This entry loads its WASM on import and needs Node. Browsers use
 * `llmtxt/lmd/web`, which has the same functions.
 *
 * @module lmd
 */
import * as wasmModule from '../../wasm/llmtxt_core.js';
import { createLmd } from './api.js';

export type * from './api.js';

export const { scan, lint, expand, renderHtml, map, graph } = createLmd(() => wasmModule);
