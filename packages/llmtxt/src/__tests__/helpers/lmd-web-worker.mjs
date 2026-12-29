/**
 * Runs one entry of the package in a plain Node worker and reports what it did.
 *
 * With `input`, the worker removes `process` and `Buffer`, replaces `fetch` with
 * a stub that serves `bytes`, and records every load and WASM instantiation.
 */
import { registerHooks } from 'node:module';
import { parentPort, workerData } from 'node:worker_threads';

const { entry, nodeEntry, input, bytes, sources } = workerData;

const imported = [];
registerHooks({
  resolve(specifier, context, next) {
    const result = next(specifier, context);
    imported.push(result.url);
    return result;
  },
});

function exercise(lmd, source) {
  const resolved = { guide: { text: '**🍎** [[more]]', address: 'guide', hash: '1' } };
  return {
    utf8: lmd.scan(source),
    utf16: lmd.scan(source, 'utf16'),
    lint: lmd.lint(source + '\u200b', 'utf16'),
    expanded: lmd.expand(source, { resolved }),
    rendered: lmd.renderHtml(source, { resolved, toc: true }),
    map: lmd.map([['a', source]], 1000),
    graph: lmd.graph([['a', source]]),
  };
}

if (input === undefined) {
  await import(entry);
  parentPort.postMessage({ imported });
} else {
  // Node loads its own fetch classes on first use, and they need Buffer.
  await new Response(new Uint8Array(1)).arrayBuffer();
  delete globalThis.process;
  delete globalThis.Buffer;
  const activity = [];
  globalThis.fetch = async (url) => {
    activity.push(`fetch ${url}`);
    return new Response(bytes, { headers: { 'content-type': 'application/wasm' } });
  };
  for (const name of ['compile', 'compileStreaming', 'instantiate', 'instantiateStreaming']) {
    const original = WebAssembly[name];
    WebAssembly[name] = (...args) => {
      activity.push(name);
      return original.apply(WebAssembly, args);
    };
  }

  const web = await import(entry);
  const onImport = { imported: [...imported], activity: [...activity] };
  let early;
  try {
    web.scan('');
  } catch (error) {
    early = error instanceof Error ? error.message : `not an Error: ${error}`;
  }
  await Promise.all([web.init(input), web.init(input)]);
  const results = sources.map((source) => exercise(web, source));
  const loaded = [...imported];

  const node = await import(nodeEntry);
  parentPort.postMessage({
    onImport,
    early,
    activity,
    loaded,
    results,
    nodeResults: sources.map((source) => exercise(node, source)),
  });
}
