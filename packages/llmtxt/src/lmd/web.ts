/**
 * Linked Markdown for browsers, workers and bundlers.
 *
 * The functions, types and spans are those of `llmtxt/lmd`. Importing this
 * module neither fetches nor instantiates anything, so it is safe during
 * server-side rendering. Await {@link init} before calling the functions.
 *
 * @example
 * ```ts
 * const lmd = await import('llmtxt/lmd/web');
 * await lmd.init(new URL('/assets/lmd.wasm', location.origin));
 * lmd.scan(source, 'utf16');
 * ```
 *
 * @module lmd/web
 */
import { webWasm } from '../web-wasm.js';
import { createLmd } from './api.js';

export { init, type InitSource } from '../web-wasm.js';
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
} = createLmd(webWasm);
