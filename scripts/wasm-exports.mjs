// Run from the repo root or feed this file to Node in the production image.
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const dir = resolve(process.argv[2] ?? 'packages/llmtxt/wasm');
const binary = new WebAssembly.Module(readFileSync(resolve(dir, 'llmtxt_core_bg.wasm')));
const bindings = await import(pathToFileURL(resolve(dir, 'llmtxt_core.js')));
const functions = WebAssembly.Module.exports(binary).filter(e => e.kind === 'function').map(e => e.name);
const node = Object.keys(bindings).filter(name => typeof bindings[name] === 'function');

if (!functions.length || !node.length) throw new Error('Missing WASM or Node function exports');
console.error(`Loaded ${functions.length} WASM and ${node.length} Node function exports`);
for (const name of functions.sort()) console.log('wasm', name);
for (const name of node.sort()) console.log('node', name);
