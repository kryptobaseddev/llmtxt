/**
 * T857: Linked Markdown bindings (llmtxt/lmd) and package subpath resolution.
 */

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { existsSync } from 'node:fs';
import { describe, it } from 'node:test';

import {
  agentView,
  akbPin,
  checkCitations,
  cite,
  componentManifest,
  editBlock,
  editBlockAt,
  editSection,
  editTrackedBlock,
  editTrackedSection,
  expand,
  fromAgentView,
  graph,
  humanView,
  leaves,
  lint,
  lookupSubject,
  map,
  read,
  readerGraph,
  readerMap,
  recordLeaf,
  renderHtml,
  rewriteReferences,
  rewriteTrackedReferences,
  scan,
  utf16Span,
} from '../lmd/index.js';
import type {
  BlockIdMap,
  CitationTarget,
  CorpusDocument,
  Diagnostic,
  Resolver,
  Result,
  Span,
} from '../lmd/index.js';

const sha256 = (text: string) => createHash('sha256').update(text).digest('hex');
const slice = (text: string, { start, end }: Span) => text.slice(start, end);
const store = (docs: Record<string, string>): Resolver => ({
  resolve: ({ address }) =>
    address in docs ? { text: docs[address], address, hash: sha256(docs[address]) } : null,
});

function ok<T>(result: Result<T>): T {
  assert.ok(result.ok, JSON.stringify(result));
  return result.value;
}

function conflict<T>(result: Result<T>) {
  assert.ok(!result.ok);
  return result.conflict;
}

function idsOf(source: string): BlockIdMap {
  const blocks = scan(source).blocks.map((b, i) => [`L${i}`, { span: b.span, sha256: b.sha256 }]);
  return { baseSha256: sha256(source), blocks: Object.fromEntries(blocks) };
}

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

  it('returns the README spans in both units', () => {
    const list = (unit?: 'utf16') => scan(source, unit).references.map((r) => [r.span.start, r.span.end]);
    assert.deepEqual(list(), spans);
    assert.deepEqual(list('utf16'), spans.map(([start, end]) => [start - 1, end - 1]));
  });

  it('slices strings with astral characters in UTF-16', () => {
    const text = '# 🍎 É\n\n🐋 [[a|é]] 中 ![[b]]\n\n## 🧵 Part\nend ^id\n';
    const doc = scan(text, 'utf16');
    assert.deepEqual(doc.references.map((r) => slice(text, r.span)), ['[[a|é]]', '![[b]]']);
    assert.equal(slice(text, doc.references[0].labelSpan!), 'é');
    assert.equal(slice(text, doc.headings[1].textSpan), '🧵 Part');
    assert.equal(slice(text, doc.blockIds[0].span), '^id');
    assert.equal(doc.blocks.map((b) => slice(text, b.span)).join(''), text);
    // The helper agrees with the scanner.
    assert.deepEqual(
      scan(text).references.map((r) => utf16Span(text, r.span)),
      doc.references.map((r) => r.span),
    );
    assert.deepEqual(utf16Span('\ufeffé', { start: 3, end: 5 }), { start: 1, end: 2 });
  });

  it('rejects an unknown offset unit with an Error', () => {
    assert.throws(() => scan('', 'bytes' as 'utf8'), Error);
  });

  it('locates hidden characters, components and graph edges in either unit', () => {
    const text = '🍎\u200b\n\n:::note\n[[a]]\n:::\n';
    assert.deepEqual(lint(text), [
      { code: 'zeroWidth', address: null, span: { start: 4, end: 7 }, line: 1 },
    ]);
    assert.deepEqual(lint(text, 'utf16')[0].span, { start: 2, end: 3 });
    const manifest = componentManifest(text, 'utf16');
    assert.equal(slice(text, manifest.components[0].body), '[[a]]\n');
    assert.equal(slice(text, manifest.unresolvedReferences[0].span), '[[a]]');
    assert.deepEqual(manifest.provenance, { sha256: sha256(text), bytes: Buffer.byteLength(text) });
    assert.equal(slice(text, graph([['d', text]], 'utf16').edges[0].span), '[[a]]');
  });
});

describe('lmd expand', () => {
  it('includes authorized documents and hashes what it delivers', () => {
    const result = expand('See ![[a]] and [[a]].', store({ a: 'text' }));
    assert.deepEqual(result, {
      text: 'See text and [[a]].',
      sources: [{ address: 'a', hash: sha256('text') }],
    });
  });

  it('shows nothing of a withheld reference, and tells only the editor', () => {
    const source = 'é ![[secret]] [[secret|label]]';
    let diagnostics: Diagnostic[] = [];
    const result = expand(source, store({}), { onDiagnostics: (d) => (diagnostics = d) });
    assert.deepEqual(result, { text: 'é … …', sources: [] });
    assert.deepEqual(diagnostics.map((d) => d.code), ['missing', 'missing']);
    assert.equal(slice(source, utf16Span(source, diagnostics[0].span)), '![[secret]]');
    for (const output of [
      renderHtml(source, { resolver: store({}), toc: true }),
      readerMap([['d', source]], 1000, store({})),
      readerGraph([['d', source]], store({})),
    ]) {
      assert.doesNotMatch(JSON.stringify(output), /secret|label|diagnostics/);
    }
  });

  it('asks again before delivery and honours a revocation in between', () => {
    let calls = 0;
    const resolver: Resolver = {
      resolve: ({ address }) => (++calls === 1 ? { address, text: 'private', hash: 'h' } : null),
    };
    assert.deepEqual(expand('![[a]]', resolver), { text: '…', sources: [] });
    assert.equal(calls, 2);
    calls = 0;
    assert.doesNotMatch(renderHtml('![[a]]', { resolver }).html, /private/);
    assert.equal(calls, 2);
  });

  it('reports a cycle and exhausted limits', () => {
    const codes: string[] = [];
    const onDiagnostics = (d: Diagnostic[]) => codes.push(...d.map((x) => x.code));
    const docs = store({ a: 'A![[b]]', b: 'B![[a]]', c: '🍎🍎' });
    assert.equal(expand('![[a]]', docs, { onDiagnostics }).text, 'AB…');
    assert.deepEqual(codes, ['cycle']);
    const bytes = expand('![[c]]', docs, { maxBytes: 7 });
    assert.equal(bytes.text, '⟨incomplete⟩');
    assert.equal(bytes.incomplete, 'byteLimit');
    assert.equal(expand('![[c]]', docs, { maxDepth: 0 }).incomplete, 'depthLimit');
    assert.equal(expand('![[d]]', store({ d: '# T\n\nB' }), { defaultView: 'outline' }).text, '# T');
    assert.throws(() => expand('', docs, { maxDepth: 256 }), Error);
  });

  it('fails with the error of the resolver, and refuses a promise', () => {
    const failure = new Error('store is down');
    let calls = 0;
    const broken: Resolver = {
      resolve: () => {
        calls += 1;
        throw failure;
      },
    };
    assert.throws(() => expand('[[a]] [[b]]', broken), (e) => e === failure);
    assert.equal(calls, 1);
    const later = { resolve: async () => null } as unknown as Resolver;
    assert.throws(() => expand('[[a]]', later), /synchronous/);
    const partial = { resolve: () => ({ text: '' }) } as unknown as Resolver;
    assert.throws(() => expand('[[a]]', partial), /resolve: missing field/);
  });
});

describe('lmd renderHtml', () => {
  it('escapes raw HTML and drops a javascript: URL', () => {
    const codes: string[] = [];
    const { html } = renderHtml('<script>x()</script>\n\n[label](javascript:alert(1))\n\na ^x\n\nb ^x', {
      onDiagnostics: (d) => codes.push(...d.map((x) => x.code)),
    });
    assert.ok(!html.includes('<script'));
    assert.ok(html.includes('&lt;script&gt;'));
    assert.ok(!html.includes('javascript:'));
    assert.ok(html.includes('label'));
    assert.deepEqual(codes.sort(), ['duplicateBlockId', 'unsafeUrl']);
  });

  it('returns metadata and a table of contents', () => {
    const page = renderHtml('---\nsummary: Short\n---\n## Notes\n', { toc: true });
    assert.deepEqual(page.toc, [{ level: 2, id: 'lmd-h-notes', title: 'Notes' }]);
    assert.equal(page.title, 'Notes');
    assert.equal(page.summary, 'Short');
    assert.deepEqual(page.frontmatter, { start: 0, end: 23 });
    const large = renderHtml('🍎🍎', { maxBytes: 7 });
    assert.deepEqual([large.html, large.incomplete], ['', 'byteLimit']);
  });
});

describe('lmd citations', () => {
  const text = 'é hello';
  const target = (extra: Partial<CitationTarget> = {}): CitationTarget => ({
    address: 'key',
    revision: '3',
    text,
    state: { kind: 'current' },
    ...extra,
  });
  const citing = (answer: CitationTarget | null): Resolver => ({
    resolve: () => null,
    resolveCitation: () => answer,
  });

  it('writes a citation from a span in either unit', () => {
    const link = `[[key@3~3:8:${sha256('hello')}]]`;
    assert.equal(cite('key@3', text, { start: 3, end: 8 }), link);
    assert.equal(cite('key@3', text, { start: 2, end: 7 }, 'utf16'), link);
    assert.throws(() => cite('key@3', text, { start: 1, end: 8 }), /invalidSpan/);
    assert.throws(() => cite('key', text, { start: 3, end: 8 }), /invalidAddress/);
    assert.throws(() => cite('key@3', '🍎', { start: 1, end: 2 }, 'utf16'), /invalidSpan/);
  });

  it('reports each outcome', () => {
    const source = `🍎 ${cite('key@3', text, { start: 3, end: 8 })}`;
    const check = (answer: CitationTarget | null) => checkCitations(source, citing(answer), 'utf16')[0];
    const current = check(target());
    assert.deepEqual([current.status, current.text], [{ kind: 'current' }, 'hello']);
    assert.equal(slice(source, current.span), source.slice(3));
    assert.deepEqual(check(target({ state: { kind: 'changed' } })).status, { kind: 'changed' });
    const replaced = { kind: 'replaced', successor: 'new' } as const;
    assert.deepEqual(check(target({ state: replaced })).status, replaced);
    assert.deepEqual(check(target({ text: 'é HELLO' })).status, { kind: 'passageNotFound' });
    assert.deepEqual(check(target({ revision: '4' })).status, { kind: 'missing' });
    assert.deepEqual(check(null).status, { kind: 'missing' });
    assert.equal(expand(`!${source.slice(3)}`, citing(target())).text, 'hello');
  });

  it('checks digest pins of documents and sections', () => {
    const section = { id: 'a', text: 'Hello.', title: '' };
    const pin = sha256(JSON.stringify(section));
    const state = { kind: 'current' } as const;
    const resolver = (title?: string): Resolver => ({
      resolve: () => null,
      resolveDigest: () => ({ kind: 'section', address: 'a', id: 'a', text: 'Hello.', title, state }),
    });
    const status = (source: string, r: Resolver) => checkCitations(source, r)[0].status.kind;
    assert.equal(status(`[[ref:a@${pin}]]`, resolver('')), 'current');
    assert.equal(status(`[[ref:a@${pin}]]`, resolver()), 'digestMismatch');
    const digest = sha256(text);
    const link = `[[ref:a@${digest}]]`;
    assert.equal(status(link, citing(target({ revision: digest }))), 'current');
    assert.equal(status(link, citing(target({ revision: digest, text: 'other' }))), 'digestMismatch');
    assert.deepEqual(akbPin(`ref:a@${digest}`), { kind: 'digest', value: digest });
    assert.deepEqual(akbPin('project:space/key@3'), { kind: 'revision', value: 3 });
    assert.equal(akbPin('key@rev'), null);
  });

  it('answers a subject only from its single current record', () => {
    const record = (address: string, state: CitationTarget['state']) => ({
      subject: 's',
      scope: 'x',
      address,
      target: target({ state }),
    });
    const old = record('a@1', { kind: 'changed' });
    const now = record('a@3', { kind: 'current' });
    assert.deepEqual(lookupSubject([old, now], 's', 'x'), {
      kind: 'found',
      address: 'a@3',
      revision: '3',
      text,
    });
    assert.deepEqual(lookupSubject([old], 's', 'x'), { kind: 'missing' });
    assert.deepEqual(lookupSubject([now, record('a@2', { kind: 'current' })], 's', 'x'), {
      kind: 'conflict',
      addresses: ['a@2', 'a@3'],
    });
  });
});

describe('lmd edits', () => {
  const source = '🍎 one\n\n## 中\nsame\n\nsame\n';

  it('replaces a section only when its hash matches', () => {
    const { id, sha256: hash, span } = scan(source, 'utf16').sections[1];
    const edit = ok(editSection(source, id, '## New\n', hash, 'utf16'));
    assert.equal(edit.source, '🍎 one\n\n## New\n');
    assert.deepEqual(edit.oldSpan, span);
    assert.equal(slice(edit.source, edit.newSpan), '## New\n');
    assert.deepEqual(conflict(editSection(source, id, '', sha256('stale'))), {
      kind: 'hashMismatch',
      currentSha256: hash,
    });
    assert.equal(conflict(editSection(source, 'h-none', '', hash)).kind, 'unknownSection');
  });

  it('refuses identical blocks by id and accepts one by position', () => {
    const copies = scan(source, 'utf16').blocks.filter((b) => slice(source, b.span) === 'same\n');
    assert.equal(copies.length, 2);
    const [, last] = copies;
    assert.equal(conflict(editBlock(source, last.id, 'x\n', last.sha256)).kind, 'ambiguous');
    const edit = ok(editBlockAt(source, last.span, 'é\n', last.sha256, 'utf16'));
    assert.ok(edit.source.endsWith('same\n\né\n'));
    assert.equal(slice(edit.source, edit.newSpan), 'é\n');
    const [first] = scan(source).blocks;
    assert.ok(ok(editBlock(source, first.id, 'x\n', first.sha256)).source.startsWith('x\n'));
  });

  it('rewrites one kind and scheme of reference', () => {
    const text = '🍎 [[old]] @old [[task:old]]';
    const edit = ok(rewriteReferences(text, { old: 'né' }, { offsets: 'utf16' }));
    assert.equal(edit.source, '🍎 [[né]] @old [[task:old]]');
    assert.equal(slice(text, edit.changes[0].oldSpan), 'old');
    assert.equal(slice(edit.source, edit.changes[0].newSpan), 'né');
    assert.equal(ok(rewriteReferences(text, { old: 'new' }, { scheme: 'task' })).source, '🍎 [[old]] @old [[task:new]]');
    assert.equal(ok(rewriteReferences(text, { old: 'new' }, { kind: 'mention' })).source, '🍎 [[old]] @new [[task:old]]');
    const bad = conflict(rewriteReferences(text, { old: 'a]]' }, { offsets: 'utf16' }));
    assert.ok(bad.kind === 'invalidTarget' && slice(text, bad.span) === 'old');
  });

  it('carries caller ids over an edit', () => {
    const text = '🍎 [[a]]\n\nlast\n';
    const ids = idsOf(text);
    const edit = ok(editTrackedBlock(ids, text, 'L0', '[[b]]\n', ids.blocks.L0.sha256, 'utf16'));
    assert.equal(edit.source, '[[b]]\n\nlast\n');
    assert.deepEqual(edit.newSpan, { start: 0, end: 6 });
    assert.deepEqual(edit.preserved, idsOf(edit.source));
    assert.deepEqual(edit.deleted, []);
    // The returned map addresses the next revision as it is.
    const next = ok(rewriteTrackedReferences(edit.preserved, edit.source, { b: 'é' }));
    assert.deepEqual(next.preserved, idsOf('[[é]]\n\nlast\n'));
    const [section] = scan(text).sections;
    const cleared = ok(editTrackedSection(ids, text, section.id, '', section.sha256));
    assert.deepEqual(cleared.deleted, ['L0', 'L1', 'L2']);
    assert.equal(conflict(editTrackedBlock(ids, edit.source, 'L0', '', '')).kind, 'baseMismatch');
  });
});

describe('lmd leaves and agent view', () => {
  const source = '# 🍎 Title\n\nFirst [[a@3]]\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\nLast\n';
  const ids = idsOf(source);

  it('restores the source from its leaves', () => {
    const list = ok(leaves(source, ids));
    assert.equal(humanView(list), source);
    assert.deepEqual(list[2].outgoing, ['a@3']);
    assert.deepEqual(agentView({ leaves: list }), agentView({ source, ids }));
  });

  it('applies an edited view and nothing else', () => {
    const view = ok(agentView({ source, ids }));
    const same = ok(fromAgentView(source, ids, view));
    assert.deepEqual([same.source, same.changes, same.preserved], [source, [], ids]);
    const edit = ok(fromAgentView(source, ids, view.replace('Last', 'Énd'), 'utf16'));
    assert.equal(edit.source, source.replace('Last', 'Énd'));
    assert.equal(slice(source, edit.changes[0].oldSpan), 'Last\n');
    assert.equal(slice(edit.source, edit.changes[0].newSpan), 'Énd\n');
    assert.deepEqual(edit.preserved, idsOf(edit.source));
    assert.equal(conflict(fromAgentView(`${source}x`, ids, view)).kind, 'baseMismatch');
    assert.equal(conflict(fromAgentView(source, ids, view.replace('!', '!0'))).kind, 'hashMismatch');
  });

  it('pages through a budget with the cursor', () => {
    const seen: string[] = [];
    let cursor: number | undefined = 0;
    while (cursor !== undefined) {
      const page: string = ok(agentView({ source, ids }, { maxBytes: 130, cursor }));
      assert.ok(Buffer.byteLength(page) <= 130);
      seen.push(...['Title', 'First', '\tA\tB', 'Last'].filter((s) => page.includes(s)));
      const cut = /^!cut remaining=\d+ cursor=(\d+)$/m.exec(page);
      cursor = cut ? Number(cut[1]) : undefined;
    }
    assert.deepEqual(seen, ['Title', 'First', '\tA\tB', 'Last']);
    assert.equal(conflict(agentView({ source, ids }, { maxTokens: 1 })).kind, 'budgetTooSmall');
  });

  it('keeps typed records and refuses a rounded number', () => {
    const leaf = recordLeaf('r', { on: true, n: 1.5 });
    assert.equal(humanView([leaf]), ':::record\n{"n":1.5,"on":true}\n:::\n');
    const text = ':::record\n{"n":1.0}\n:::\n';
    const blocks = idsOf(text);
    assert.ok(ok(agentView({ source: text, ids: blocks })).includes('1.0'));
    assert.throws(() => humanView(ok(leaves(text, blocks))), /does not match its sha256/);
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
    assert.match(rows[4], /^b#h-heading\tHeading\t16 B\t[0-9a-f]{8}\tin=1 out=1$/);
    assert.equal(map(docs, 0), '');
    assert.equal(map(docs, 10).trimEnd(), rows[0]);
    const reader = readerMap(docs, Infinity, store({ a: docs[1][1], b: docs[0][1] })).text;
    assert.match(reader.split('\n')[0], /in=1 out=2$/);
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
    assert.equal(result.truncated, false);
    const reader = readerGraph(docs, store({ a: docs[1][1], b: docs[0][1] }));
    assert.deepEqual(reader.dangling, []);
    assert.equal(reader.edges.length, 3);
  });

  it('reads an address verbatim', () => {
    assert.equal(read(docs, 'b#h-heading'), '## Heading\n[[a]]');
    assert.equal(read(docs, 'a'), docs[1][1]);
    assert.equal(read(docs, 'b#none'), null);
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
    for (const path of ['lmd/web.wasm', 'fixtures/lmd/manifest.json']) {
      assert.ok(existsSync(new URL(import.meta.resolve(`llmtxt/${path}`))), path);
    }
  });

  it('resolves llmtxt/leases', async () => {
    assert.equal(typeof (await load('llmtxt/leases')).LeaseManager, 'function');
  });
});
