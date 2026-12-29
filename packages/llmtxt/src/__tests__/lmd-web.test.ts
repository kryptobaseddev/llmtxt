/**
 * T857: the versioned scan fixtures, on both entries, and the web entry
 * (llmtxt/lmd/web) loaded offline in a worker. Needs `pnpm run build:all`.
 */

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { isBuiltin } from 'node:module';
import { describe, it } from 'node:test';
import { Worker } from 'node:worker_threads';

import { scan } from '../lmd/index.js';
import type { LmdDoc } from '../lmd/index.js';
import * as web from '../lmd/web.js';

interface Manifest {
  version: number;
  cases: { name: string; source: string; sha256: string; utf8: string; utf16: string }[];
}

const root = new URL('../../', import.meta.url);
const directory = new URL('fixtures/lmd/v1/', root);
const read = (name: string) => readFileSync(new URL(name, directory));
const manifest = JSON.parse(read('manifest.json').toString()) as Manifest;
const fixtures = manifest.cases.map((c) => {
  const bytes = read(c.source);
  return {
    name: c.name,
    sha256: c.sha256,
    bytes,
    source: bytes.toString('utf8'),
    utf8: JSON.parse(read(c.utf8).toString()) as LmdDoc,
    utf16: JSON.parse(read(c.utf16).toString()) as LmdDoc,
  };
});
const wasm = readFileSync(new URL('wasm-web/llmtxt_core_bg.wasm', root));

async function runWorker(workerData: Record<string, unknown>) {
  const url = new URL('./helpers/lmd-web-worker.mjs', import.meta.url);
  const [report] = await once(new Worker(url, { workerData, execArgv: [] }), 'message');
  return report;
}

describe('lmd fixtures v1', () => {
  it('declares its version and cases', () => {
    assert.equal(manifest.version, 1);
    assert.equal(fixtures.length, 3);
  });

  for (const f of fixtures) {
    it(`${f.name} matches on the Node entry`, () => {
      assert.equal(createHash('sha256').update(f.bytes).digest('hex'), f.sha256);
      assert.deepEqual(scan(f.source), f.utf8);
      assert.deepEqual(scan(f.source, 'utf16'), f.utf16);
      // Both modes address the same text.
      f.utf8.references.forEach((r, i) => {
        const { start, end } = f.utf16.references[i].span;
        assert.equal(f.bytes.toString('utf8', r.span.start, r.span.end), f.source.slice(start, end));
      });
    });
  }
});

describe('lmd web init', () => {
  it('rejects a missing or invalid source, then loads', async () => {
    await assert.rejects(web.init(undefined as unknown as string), TypeError);
    await assert.rejects(web.init(new Uint8Array([0])));
    assert.throws(() => web.scan(''), /await init\(\)/);
    await web.init(wasm);
    assert.deepEqual(web.scan(fixtures[0].source), fixtures[0].utf8);
    assert.throws(() => web.expand('', { maxDepth: 256 }), Error);
  });
});

describe('lmd web entry in a worker', () => {
  const url = 'https://example.invalid/lmd.wasm';
  const inputs = [
    { name: 'bytes', input: wasm, activity: ['instantiate'] },
    { name: 'a compiled module', input: new WebAssembly.Module(wasm), activity: ['instantiate'] },
    { name: 'a URL', input: url, activity: [`fetch ${url}`, 'instantiateStreaming'] },
  ];
  for (const { name, input, activity } of inputs) {
    it(`loads from ${name} and matches the fixtures and the Node entry`, async () => {
      const report = await runWorker({
        entry: new URL('dist/lmd/web.js', root).href,
        nodeEntry: new URL('dist/lmd/index.js', root).href,
        input,
        bytes: wasm,
        sources: fixtures.map((f) => f.source),
      });
      assert.deepEqual(report.onImport.activity, []);
      assert.match(report.early, /await init\(\)/);
      assert.deepEqual(report.activity, activity);
      assert.deepEqual(report.loaded, report.onImport.imported);
      assert.ok(report.loaded.some((u: string) => u.includes('/wasm-web/')));
      assert.deepEqual(report.loaded.filter((u: string) => isBuiltin(u)), []);
      assert.deepEqual(report.results, report.nodeResults);
      fixtures.forEach((f, i) => {
        assert.deepEqual(report.results[i].utf8, f.utf8);
        assert.deepEqual(report.results[i].utf16, f.utf16);
      });
    });
  }

  it('is not loaded by the package root', async () => {
    const { imported } = await runWorker({ entry: new URL('dist/index.js', root).href });
    assert.ok(imported.some((u: string) => u.includes('/dist/')));
    assert.deepEqual(imported.filter((u: string) => u.includes('/wasm-web/')), []);
  });
});
