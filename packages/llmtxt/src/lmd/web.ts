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
import { createWebWasm } from '../web-wasm.js';
import { createLmd } from './api.js';

export type { InitSource } from '../web-wasm.js';
/**
 * Await this entry's init() before use, even if the other browser entry is
 * ready. Both currently share one load. Later and concurrent calls ignore
 * their source, and the next call retries after a failed load.
 */
const { init, webWasm } = createWebWasm();
export { init };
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
