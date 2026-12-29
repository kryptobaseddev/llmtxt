/**
 * T857: Linked Markdown bindings (llmtxt/lmd) and package subpath resolution.
 */

import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { describe, it } from 'node:test';

import { expand, graph, lint, map, renderHtml, scan } from '../lmd/index.js';
import type { CorpusDocument, ResolvedDocuments } from '../lmd/index.js';

const doc = (address: string, text: string) => ({ address, text, hash: `hash-${address}` });

describe('lmd scan', () => {
  // The worked example of crates/llmtxt-core/src/lmd/README.md.
  const source = [
    'É @Ada #ops [[slug]] [[team/doc]] [[memory:M1]]',
    '[[project:space/key@3]] [[guide#Plan|notes]] ![[guide#^start|outline]]',
    'supersedes:: [[old]]',
  ].join('\n');
  const spans = [
    [3, 7], [8, 12], [13, 21], [22, 34], [35, 48], [49, 72], [73, 93], [94, 119], [120, 140],
  ];

  it('returns the README spans as UTF-8 bytes by default', () => {
    const { references } = scan(source);
    assert.deepEqual(references.map((r) => [r.span.start, r.span.end]), spans);
    assert.deepEqual(references[7], {
      kind: 'embed',
      address: 'guide',
      scheme: null,
      target: 'guide',
      revision: null,
      fragment: '^start',
      label: null,
      view: 'outline',
      relation: null,
      span: { start: 94, end: 119 },
      line: 2,
    });
  });

  it('returns the README spans as UTF-16 code units', () => {
    const { references } = scan(source, 'utf16');
    assert.deepEqual(
      references.map((r) => [r.span.start, r.span.end]),
      spans.map(([start, end]) => [start - 1, end - 1]),
    );
  });

  it('slices strings with astral characters correctly in both modes', () => {
    const text = '# 🍎 É\n\n🐋 [[a]] 中 ![[b]]\n\n## 🧵 Part\nend ^id\n';
    const bytes = Buffer.from(text);
    const utf8 = scan(text);
    const utf16 = scan(text, 'utf16');
    assert.deepEqual(
      utf16.references.map((r) => text.slice(r.span.start, r.span.end)),
      ['[[a]]', '![[b]]'],
    );
    assert.deepEqual(
      utf8.references.map((r) => bytes.toString('utf8', r.span.start, r.span.end)),
      ['[[a]]', '![[b]]'],
    );
    assert.notDeepEqual(utf8.references[0].span, utf16.references[0].span);
    assert.equal(utf16.sections.map((s) => text.slice(s.span.start, s.span.end)).join(''), text);
    const [block] = utf16.blockIds;
    assert.equal(text.slice(block.span.start, block.span.end), '^id');
  });

  it('rejects an unknown offset unit with an Error', () => {
    assert.throws(() => scan('', 'bytes' as 'utf8'), Error);
  });
});

describe('lmd lint', () => {
  it('locates hidden characters in either unit', () => {
    const text = '🍎\u200b';
    assert.deepEqual(lint(text), [
      { code: 'zeroWidth', address: null, span: { start: 4, end: 7 }, line: 1 },
    ]);
    assert.deepEqual(lint(text, 'utf16')[0].span, { start: 2, end: 3 });
  });
});

describe('lmd expand', () => {
  it('reports a missing embed, then uses it when supplied', () => {
    const source = 'See ![[a]] and [[link]].';
    const first = expand(source);
    assert.equal(first.text, source);
    assert.deepEqual(first.missing, ['a']);
    assert.deepEqual(first.diagnostics.map((d) => d.code), ['missing']);

    const second = expand(source, { resolved: { a: doc('a', 'text') } });
    assert.equal(second.text, 'See text and [[link]].');
    assert.deepEqual(second.missing, []);
    assert.deepEqual(second.diagnostics, []);
    assert.deepEqual(second.sources, [{ address: 'a', hash: 'hash-a' }]);
  });

  it('keeps a known-missing embed visible without asking for it', () => {
    const result = expand('![[a]]', { resolved: { a: null } });
    assert.equal(result.text, '![[a]]');
    assert.deepEqual(result.missing, []);
    assert.deepEqual(result.diagnostics.map((d) => d.code), ['missing']);
  });

  it('reports a cycle', () => {
    const resolved: ResolvedDocuments = { a: doc('a', 'A![[b]]'), b: doc('b', 'B![[a]]') };
    const result = expand('![[a]]', { resolved });
    assert.equal(result.text, 'AB![[a]]');
    assert.deepEqual(result.diagnostics.map((d) => [d.code, d.address]), [['cycle', 'b']]);
  });

  it('reports exhausted byte and depth budgets', () => {
    const resolved = { a: doc('a', '🍎🍎') };
    const bytes = expand('x![[a]]', { resolved, maxBytes: 8 });
    assert.equal(bytes.text, 'x![[a]]');
    assert.deepEqual(bytes.diagnostics.map((d) => d.code), ['byteLimit']);
    const depth = expand('![[a]]', { resolved, maxDepth: 0 });
    assert.deepEqual(depth.diagnostics.map((d) => d.code), ['depthLimit']);
    assert.throws(() => expand('', { maxDepth: 256 }), Error);
  });

  it('applies the default view', () => {
    const resolved = { a: doc('a', '# Title\n\nBody') };
    assert.equal(expand('![[a]]', { resolved, defaultView: 'outline' }).text, '# Title');
  });
});

describe('lmd renderHtml', () => {
  it('escapes raw HTML and drops a javascript: URL', () => {
    const { html, diagnostics } = renderHtml('<script>x()</script>\n\n[label](javascript:alert(1))');
    assert.ok(!html.includes('<script'));
    assert.ok(html.includes('&lt;script&gt;'));
    assert.ok(!html.includes('javascript:'));
    assert.ok(html.includes('label'));
    assert.deepEqual(diagnostics.map((d) => d.code), ['unsafeUrl']);
  });

  it('returns metadata and a table of contents', () => {
    const page = renderHtml('---\nsummary: Short\n---\n## Notes\n', { toc: true });
    assert.deepEqual(page.toc, [{ level: 2, id: 'lmd-h-notes', title: 'Notes' }]);
    assert.equal(page.title, 'Notes');
    assert.equal(page.summary, 'Short');
    assert.deepEqual(page.frontmatter, { start: 0, end: 23 });
  });

  it('rejects a source over the byte budget', () => {
    const page = renderHtml('🍎🍎', { maxBytes: 7 });
    assert.equal(page.html, '');
    assert.deepEqual(page.diagnostics.map((d) => d.code), ['byteLimit']);
  });

  it('asks for references only when a resolved map is given', () => {
    const source = '[[link]]\n\n![[a]]\n';
    assert.deepEqual(renderHtml(source).missing, []);
    const first = renderHtml(source, { resolved: {} });
    assert.deepEqual(first.missing, ['a', 'link']);
    assert.ok(first.html.includes('lmd-missing'));
    const second = renderHtml(source, {
      resolved: { a: doc('a', '**Bold**'), link: doc('link', '') },
    });
    assert.deepEqual(second.missing, []);
    assert.ok(second.html.includes('<strong>Bold</strong>'));
    assert.ok(!second.html.includes('lmd-missing'));
  });
});

describe('lmd corpus', () => {
  const docs: CorpusDocument[] = [
    ['b', '# Beta\n## Heading\n[[a]]'],
    ['a', '# α\n[[b#heading]] [[b]] [[gone]]'],
  ];

  it('maps documents, then sections, within the budget', () => {
    const rows = map(docs, Infinity).trimEnd().split('\n');
    assert.deepEqual(rows.map((row) => row.split('\t')[0]), ['a', 'b', 'a#s0', 'b#s0', 'b#h-heading']);
    assert.match(rows[0], /^a\tα\t33 B\t[0-9a-f]{8}\tin=1 out=3$/);
    assert.match(rows[1], /^b\tBeta\t23 B\t[0-9a-f]{8}\tin=2 out=1$/);
    assert.match(rows[4], /^b#h-heading\tHeading\t16 B\t[0-9a-f]{8}\tin=1 out=1$/);
    assert.equal(map(docs, 0), '');
    assert.equal(map(docs, 10).trimEnd(), rows[0]);
  });

  it('graphs edges, backlinks and dangling targets', () => {
    const result = graph(docs);
    assert.equal(result.edges.length, 4);
    assert.deepEqual(result.edges[0], {
      from: 'a',
      to: 'b',
      kind: 'link',
      relation: null,
      fragment: 'heading',
      span: { start: 5, end: 18 },
    });
    assert.deepEqual(result.backlinks, { a: ['b'], b: ['a'], gone: ['a'] });
    assert.deepEqual(result.dangling, ['gone']);
  });
});

describe('package exports', () => {
  // A variable specifier keeps tsc from needing dist before it is built.
  const load = (specifier: string) => import(specifier) as Promise<Record<string, unknown>>;

  it('resolves llmtxt/lmd', async () => {
    assert.equal(typeof (await load('llmtxt/lmd')).scan, 'function');
  });

  it('resolves llmtxt/lmd/web with its WASM and fixtures', async () => {
    assert.equal(typeof (await load('llmtxt/lmd/web')).init, 'function');
    for (const path of ['lmd/web.wasm', 'fixtures/lmd/v1/manifest.json']) {
      assert.ok(existsSync(new URL(import.meta.resolve(`llmtxt/${path}`))), path);
    }
  });

  it('resolves llmtxt/leases', async () => {
    assert.equal(typeof (await load('llmtxt/leases')).LeaseManager, 'function');
  });
});
