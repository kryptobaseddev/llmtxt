// wasm-pack's Node target and Loro expose synchronous APIs. Resolve their CJS
// entry points only on first use, without static edges from browser utilities.
let requireModule: NodeJS.Require | undefined;

function load(id: string) {
  requireModule ??= process.getBuiltinModule('module').createRequire(import.meta.url);
  return requireModule(id);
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
