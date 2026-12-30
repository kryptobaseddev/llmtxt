// Exercise package self-references in clean Node processes, including CommonJS requires.
import assert from 'node:assert/strict';
import { createHook } from 'node:async_hooks';
import { execFileSync, spawnSync } from 'node:child_process';
import { registerHooks } from 'node:module';
import { fileURLToPath } from 'node:url';
import manifest from '../package.json' with { type: 'json' };

const [, script, mode, name] = process.argv;
if (mode === 'time') {
  const start = performance.now();
  await import(name);
  console.log(performance.now() - start);
} else if (mode === 'graph') {
  // The first descriptor walk itself materializes Node's lazy Web APIs and
  // Undici dispatcher. Do it before installing hooks and taking the baseline.
  Object.getOwnPropertyDescriptors(globalThis);
  const urls = new Set();
  registerHooks({
    load(url, context, next) {
      const mod = next(url, context);
      urls.add(url);
      return mod;
    },
  });
  for (const method of ['Module', 'Instance', 'instantiate', 'instantiateStreaming', 'compile', 'compileStreaming']) {
    WebAssembly[method] = function () { assert.fail(name + ' initialized WebAssembly via ' + method); };
  }
  const listeners = () => process.eventNames().map(event => [event, process.listenerCount(event)]);
  const original = listeners();
  const registry = globalThis.__zod_globalRegistry;
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  const timers = [];
  const hook = createHook({ init(_, type) {
    if (type === 'Timeout' || type === 'Immediate') timers.push(type);
  } }).enable();
  const api = await import(name);
  hook.disable();
  assert.deepEqual(timers, [], name + ' scheduled a timer');
  const after = Object.getOwnPropertyDescriptors(globalThis);
  for (const key of new Set([...Reflect.ownKeys(globals), ...Reflect.ownKeys(after)])) {
    const a = globals[key], b = after[key];
    assert(a && b && Object.keys(a).every(k => Object.is(a[k], b[k])), name + ' changed global ' + String(key));
  }
  assert.equal(globalThis.__zod_globalRegistry, registry, name + ' initialized the Zod registry');
  assert.deepEqual(listeners(), original, name + ' registered a process listener');
  const files = [...urls].filter(url => url.startsWith('file:')).map(url => fileURLToPath(url));
  const deps = new Set(files.map(file => file.split('/node_modules/').at(-1))
    .filter(file => !file.startsWith('/')).map(file => file.match(/^(?:@[^/]+\/)?[^/]+/)[0]));
  const builtins = [...urls].filter(url => url.startsWith('node:'));
  const core = files.some(file => file.endsWith('/wasm/llmtxt_core.js'));
  const crdt = files.some(file => /\/dist\/crdt(?:-primitives)?\.js$/.test(file));
  const forbidden = ['zod', 'loro-crdt', 'yjs', 'onnxruntime-node', 'postgres'];
  if (name !== 'llmtxt/local') forbidden.push('drizzle-orm');
  if (['llmtxt/disclosure', 'llmtxt/graph'].includes(name)) forbidden.push('@noble/hashes');
  assert(!core && !builtins.includes('node:sqlite'), name + ' eagerly loaded the core or SQLite');
  assert(!crdt || ['llmtxt/crdt', 'llmtxt/crdt-primitives'].includes(name), name + ' loaded the CRDT entry');
  for (const pkg of forbidden) assert(!deps.has(pkg), name + ' loaded ' + pkg);
  if (deps.has('@noble/ed25519')) assert.equal((await import('@noble/ed25519')).hashes.sha512, undefined);
  if (name === 'llmtxt' || name === 'llmtxt/hash') {
    assert.equal(api.hashContent('abc'), api.hashBlob(new TextEncoder().encode('abc')));
    assert.equal(api.fnv1aHash('hello'), 0x4f9f2cab);
  }
  if (name === 'llmtxt') assert(api.verifyContentHash('abc', api.hashContent('abc')));
  if (name === 'llmtxt/blob') assert.equal(api.hashBlob(new Uint8Array()).length, 64);
  if (name === 'llmtxt/similarity') {
    assert.equal(api.textSimilarity, api.jaccardSimilarity);
    assert.equal(api.contentSimilarity('one two', 'one two'), 1);
    assert.equal(api.minHashFingerprint('abc').length, 64);
  }
  if (name === 'llmtxt/identity') {
    assert.equal((await api.bodyHashHex('abc')).length, 64);
    const identity = await api.identityFromSeed(new Uint8Array(32));
    const message = new Uint8Array([1, 2, 3]);
    assert(await identity.verify(message, await identity.sign(message)));
  }
  if (['llmtxt/identity', 'llmtxt/hash', 'llmtxt/similarity'].includes(name)) {
    for (const url of urls) {
      assert.doesNotMatch(url, /\/(?:wasm|loro-crdt|yjs|crdt(?:-primitives)?)(?:\/|\.js$)|\.wasm$/);
    }
  }
  // The original synchronous schema API still works on first access.
  if (name === 'llmtxt') {
    assert.deepEqual(api.promptV1Schema.parse({ messages: [{ role: 'user', content: 'ok' }] }),
      { messages: [{ role: 'user', content: 'ok' }] });
    assert.equal(api.getPredefinedSchema('prompt-v1'), api.promptV1Schema);
    assert.deepEqual(api.topologyConfigSchema.parse({ topology: 'standalone' }), { topology: 'standalone' });
    assert('shape' in api.compressRequestSchema);
    assert(Object.keys(api.compressRequestSchema.shape).includes('content'));
    const { z } = await import('zod');
    const { loadZod } = await import('../dist/deferred-schema.js');
    assert.equal(await loadZod(), z, 'synchronous schemas and the consumer must share Zod');
    assert.equal(api.promptV1Schema.constructor, z.ZodObject);
    assert(api.promptV1Schema instanceof z.ZodObject);
  }
  if (name === 'llmtxt/local') {
    const { z } = await import('zod');
    assert.equal(api.schema.insertDocumentSchema.safeParse({}).success, false);
    assert('slug' in api.schema.selectDocumentSchema.shape);
    assert.equal(api.schema.selectDocumentSchema.constructor, z.ZodObject);
  }
  console.log(JSON.stringify({ count: files.length, deps: [...deps].sort(), builtins, core, crdt }));
} else {
  console.log('Node', process.version, process.platform, process.arch);
  // A cleared timer must still fail even though it leaves no active handle.
  for (const [source, failure] of [
    ['clearTimeout(setTimeout(() => {}, 10))', /scheduled a timer/],
    ['globalThis.__entryPointProbe = 1', /changed global __entryPointProbe/],
  ]) {
    const url = 'data:text/javascript,' + encodeURIComponent(source);
    const result = spawnSync(process.execPath, [script, 'graph', url], { encoding: 'utf8' });
    assert.equal(result.status, 1, source);
    assert.match(result.stderr, failure);
  }
  for (const required of ['transport', 'embeddings', 'disclosure', 'crdt', 'crdt-primitives', 'identity', 'similarity', 'hash']) {
    assert(Object.hasOwn(manifest.exports, './' + required), 'Missing llmtxt/' + required);
  }
  for (const key of Object.keys(manifest.exports)) {
    if (key.includes('*') || /\.(?:wasm|json)$/.test(key)) continue;
    const specifier = manifest.name + key.slice(1);
    const run = arg => JSON.parse(execFileSync(process.execPath, [script, arg, specifier], { encoding: 'utf8' }));
    const graph = run('graph');
    const ms = [run('time'), run('time'), run('time')].sort((a, b) => a - b)[1];
    console.log('entry', specifier, ms.toFixed(2), JSON.stringify(graph));
  }

  // In the parent process WASM is enabled. Exercise the published root
  // forwarders, including subscribeSection's synchronous socket contract.
  const root = await import('llmtxt');
  // Exercise the opposite order: async validation imports Zod before any sync access.
  await assert.rejects(root.createBackend({}), root.TopologyConfigError);
  const { z } = await import('zod');
  const { loadZod } = await import('../dist/deferred-schema.js');
  assert.equal(await loadZod(), z);
  assert.equal(root.promptV1Schema.constructor, z.ZodObject);
  const baseUrl = 'https://api.example.test';
  let socket;
  globalThis.WebSocket = class {
    static CONNECTING = 0;
    readyState = 0;
    constructor() { socket = this; }
    close() { this.readyState = 3; }
  };
  const unsubscribe = root.subscribeSection('doc', 'intro', () => {}, { baseUrl });
  assert.equal(socket.readyState, 0);
  unsubscribe();
  assert.equal(socket.readyState, 3);
  const { crdt_make_state } = await import('llmtxt/crdt-primitives');
  const { loro } = await import('../dist/runtime.js');
  assert.equal(loro().Loro, (await import('loro-crdt')).Loro);
  const stateBase64 = crdt_make_state('hello').toString('base64');
  globalThis.fetch = async () => Response.json({ stateBase64 });
  assert.equal(await root.getSectionText('doc', 'intro', { baseUrl }), 'hello');
}
