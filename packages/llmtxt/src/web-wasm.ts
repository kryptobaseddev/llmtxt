// `build:all` generates this package. It is not committed, and a build of the
// Node entry alone, as in the Docker images, works without it.
// @ts-ignore
import instantiate, * as wasmModule from '../wasm-web/llmtxt_core.js';

/**
 * Where {@link init} gets the WASM: a URL to fetch, its bytes, or a compiled
 * module. The file is exported as `llmtxt/lmd/web.wasm` and `llmtxt/pack/web.wasm`.
 */
export type InitSource = string | URL | BufferSource | WebAssembly.Module;

let ready = false;
let pending: Promise<void> | undefined;

async function load(source: InitSource): Promise<void> {
  // Without a source, the generated loader would fetch a URL of its own choice.
  if (source == null) throw new TypeError('llmtxt: init() needs a WASM URL, bytes or module');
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

/** Both browser entries use the same instance and initialization promise. */
export function webWasm() {
  if (!ready) throw new Error('llmtxt: await init() before calling this function');
  return wasmModule;
}
