import { guardEngine } from './engine-guard.js';

// Node >=24.16 can synchronously load ESM. Resolve with the consumer's import
// conditions first so a dual package never selects its separate require build.
let requireModule: NodeJS.Require | undefined;
// Resolving takes longer than most calls into the core, so do it once per module.
const loaded = new Map<string, unknown>();

function createRequire(): NodeJS.Require {
  return process.getBuiltinModule('module').createRequire(import.meta.url);
}

function locate(id: string): string {
  return process.getBuiltinModule('url').fileURLToPath(import.meta.resolve(id));
}

export function load(id: string): any {
  let module = loaded.get(id);
  if (!module) {
    requireModule ??= createRequire();
    module = requireModule(locate(id));
    loaded.set(id, module);
  }
  return module;
}

type Core = typeof import('../wasm/llmtxt_core.js');
let engine: Core | undefined;

/** The Rust core. A call that crashes it is reported, and the next call gets a new one. */
export function core(): Core {
  if (!engine) {
    // A new require function each time, because it keeps every module it loaded.
    const requireCore = createRequire();
    const path = locate('../wasm/llmtxt_core.js');
    delete requireCore.cache[path];
    engine = guardEngine(requireCore(path) as Core, () => {
      engine = undefined;
    });
    delete requireCore.cache[path];
  }
  return engine;
}

export function loro(): typeof import('loro-crdt') {
  return load('loro-crdt');
}

export function collaboration(): typeof import('./crdt.js') {
  return load(import.meta.url.endsWith('.ts') ? './crdt.ts' : './crdt.js');
}

// Keep optional database dependencies out of the synchronous blob hashing path.
export function blobTable(): typeof import('./blob/table.js') {
  return load(import.meta.url.endsWith('.ts') ? './blob/table.ts' : './blob/table.js');
}
