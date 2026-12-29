// Node >=24.16 can synchronously load ESM. Resolve with the consumer's import
// conditions first so a dual package never selects its separate require build.
let requireModule: NodeJS.Require | undefined;

export function load(id: string) {
  requireModule ??= process.getBuiltinModule('module').createRequire(import.meta.url);
  return requireModule(process.getBuiltinModule('url').fileURLToPath(import.meta.resolve(id)));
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
