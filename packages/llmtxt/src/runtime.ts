// Node >=24.16 can synchronously load ESM. Resolve with the consumer's import
// conditions first so a dual package never selects its separate require build.
let requireModule: NodeJS.Require | undefined;
// Resolving takes longer than most calls into the core, so do it once per module.
const loaded = new Map<string, unknown>();

export function load(id: string): any {
  let module = loaded.get(id);
  if (!module) {
    requireModule ??= process.getBuiltinModule('module').createRequire(import.meta.url);
    module = requireModule(process.getBuiltinModule('url').fileURLToPath(import.meta.resolve(id)));
    loaded.set(id, module);
  }
  return module;
}

export function core(): typeof import('../wasm/llmtxt_core.js') {
  return load('../wasm/llmtxt_core.js');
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
