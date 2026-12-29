/**
 * Linked Markdown v1: scanning, linting, embed expansion, safe HTML rendering,
 * corpus maps and link graphs.
 *
 * All logic lives in `crates/llmtxt-core/src/lmd` (Rust/WASM). This module only
 * adds types and passes JSON across the boundary.
 *
 * @remarks
 * A `Span` counts UTF-8 bytes unless the function takes an offset unit and got
 * `'utf16'`. {@link utf16Span} converts the others. Line numbers start at 1.
 *
 * `expand`, `renderHtml` with a resolver, `readerMap` and `readerGraph` return
 * only what the resolver allows. All other functions show the whole source.
 *
 * This entry loads its WASM on import and needs Node. Browsers use
 * `llmtxt/lmd/web`, which has the same functions.
 *
 * @module lmd
 */
import * as wasmModule from '../../wasm/llmtxt_core.js';
import { createLmd } from './api.js';

export type * from './types.js';
export { utf16Span } from './api.js';

export const {
  scan,
  lint,
  componentManifest,
  expand,
  renderHtml,
  checkCitations,
  cite,
  akbPin,
  lookupSubject,
  map,
  readerMap,
  graph,
  readerGraph,
  read,
  editSection,
  editBlock,
  editBlockAt,
  rewriteReferences,
  editTrackedSection,
  editTrackedBlock,
  rewriteTrackedReferences,
  leaves,
  recordLeaf,
  humanView,
  agentView,
  fromAgentView,
} = createLmd(() => wasmModule);
