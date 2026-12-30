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
  const docs = [['a', source]];
  const resolver = {
    resolve: ({ address }) =>
      address === 'doc' ? { text: '**🍎** [[more]]', address, hash: '1' } : null,
  };
  const { blocks, sections } = lmd.scan(source);
  const [first] = blocks;
  const edit = lmd.editBlock(source, first.id, 'é\n', first.sha256, 'utf16');
  return {
    utf8: lmd.scan(source),
    utf16: lmd.scan(source, 'utf16'),
    lint: lmd.lint(source + '\u200b', 'utf16'),
    manifest: lmd.componentManifest(source, 'utf16'),
    expanded: lmd.expand(source, resolver),
    rendered: lmd.renderHtml(source, { resolver, toc: true }),
    citations: lmd.checkCitations(source, resolver),
    map: lmd.map(docs, 1000),
    readerMap: lmd.readerMap(docs, 1000, resolver),
    graph: lmd.graph(docs, 'utf16'),
    readerGraph: lmd.readerGraph(docs, resolver),
    read: lmd.read(docs, `a#${sections[0].id}`),
    edit,
    record: lmd.humanView([lmd.recordLeaf('r', { n: 1 })]),
  };
}

if (input === undefined) {
  await import(entry);
  parentPort.postMessage({ imported });
} else {
  // Node loads its own fetch classes on first use, and they need Buffer.
  await new Response(new Uint8Array(1)).arrayBuffer();
  const { process, Buffer } = globalThis;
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

  // The Node entry loads its WASM on the first call and needs Node for that.
  Object.assign(globalThis, { process, Buffer });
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
