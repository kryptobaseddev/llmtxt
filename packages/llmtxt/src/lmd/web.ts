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
// `build:all` generates this package. It is not committed, and a build of the
// Node entry alone, as in the Docker images, works without it.
// @ts-ignore
import instantiate, * as wasmModule from '../../wasm-web/llmtxt_core.js';
import { createLmd } from './api.js';

export type * from './types.js';
export { utf16Span } from './api.js';

/**
 * Where {@link init} gets the WASM: a URL to fetch, its bytes, or a compiled
 * module. The file is exported as `llmtxt/lmd/web.wasm`.
 */
export type InitSource = string | URL | BufferSource | WebAssembly.Module;

let ready = false;
let pending: Promise<void> | undefined;

async function load(source: InitSource): Promise<void> {
  // Without a source, the generated loader would fetch a URL of its own choice.
  if (source == null) throw new TypeError('llmtxt/lmd/web: init() needs a WASM URL, bytes or module');
  await instantiate({ module_or_path: source });
  ready = true;
}

/**
 * Load the WASM. Each worker or page has to do this once.
 *
 * @remarks
 * Later and concurrent calls share the first load and ignore their argument.
 * After a failed load, the next call tries again.
 *
 * @param source - The WASM to load. There is no default.
 * @throws If the WASM cannot be fetched, compiled or instantiated.
 */
export function init(source: InitSource): Promise<void> {
  pending ??= load(source).catch((error: unknown) => {
    pending = undefined;
    throw error;
  });
  return pending;
}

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
} = createLmd(() => {
  if (!ready) throw new Error('llmtxt/lmd/web: await init() before calling this function');
  return wasmModule;
});
