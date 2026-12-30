import assert from 'node:assert/strict';
import { it } from 'node:test';
import { runInNewContext } from 'node:vm';
import * as rust from '../../wasm/llmtxt_core.js';
import { hashBlob, hashContent, fnv1aHash } from '../hash.js';
import { bodyHashHex } from '../identity/index.js';
import { constantTimeEqHex, verifyContentHash } from '../wasm.js';
import {
  contentSimilarity, extractNgrams, extractWordShingles, jaccardSimilarity,
  minHashFingerprint, rankBySimilarity,
} from '../similarity.js';

const samples = [
  '', 'a', 'abc abc', 'a  b\t\nc', 'a\u0085B\ufeffc', 'ß ΣΟΣ İ\u0301 Ⅲ', '中文 标点！',
  '\u{10000}\ue000😄', 'A\u0000b 👩‍💻', 'Café cafe\u0301', 'foo! bAr. baz!', 'foo bar, baz',
];

it('portable digest and UTF-8 comparison parity with the Rust core', async () => {
  // As in a browser, where Node's crypto module does not exist.
  const { getBuiltinModule } = process;
  Object.assign(process, { getBuiltinModule: undefined });
  const portable: typeof import('../hash.js') = await import(`../hash.js?${'portable'}`);
  Object.assign(process, { getBuiltinModule });
  assert.notEqual(portable.hashBlob, hashBlob);
  const foreign = runInNewContext('new Uint8Array([97, 98, 99])') as Uint8Array;
  for (const hash of [hashBlob, portable.hashBlob]) assert.equal(hash(foreign), hashContent('abc'));
  for (const wrong of ['text', new DataView(new ArrayBuffer(4)), new Uint16Array(2)]) {
    // @ts-expect-error JavaScript callers can pass anything.
    for (const hash of [hashBlob, portable.hashBlob]) assert.throws(() => hash(wrong), TypeError);
  }
  for (const text of [...samples, '\ud800', 'long '.repeat(50_000)]) {
    assert.equal(portable.hashContent(text), rust.hash_content(text));
    const bytes = new TextEncoder().encode(text);
    const hash = rust.hash_content(text);
    assert.equal(hashContent(text), hash);
    assert.equal(hashBlob(bytes), rust.hashBlob(bytes));
    assert.equal(await bodyHashHex(text), rust.identity_body_hash_hex(bytes));
    assert.equal(fnv1aHash(text), rust.fnv1a_hash_wasm(text));
    for (const expected of [hash, hash.toUpperCase(), '', text]) {
      assert.equal(verifyContentHash(text, expected), rust.constant_time_eq_hex(hash, expected));
      assert.equal(constantTimeEqHex(text, expected), rust.constant_time_eq_hex(text, expected));
    }
  }
  const binary = Uint8Array.from({ length: 256 }, (_, i) => i);
  assert.equal(hashBlob(binary), rust.hashBlob(binary));
});

it('portable n-grams, shingling, MinHash, Jaccard and rank parity with Rust', () => {
  for (const count of [0, 1.5, NaN, 2 ** 32 + 3]) {
    assert.equal(JSON.stringify(minHashFingerprint('abc', count)), rust.min_hash_fingerprint_wasm('abc', count, 3));
  }
  const malformed = ['\ud800'];
  assert.match(JSON.parse(rust.rank_by_similarity_wasm('abc', JSON.stringify(malformed), '{}')).error, /Invalid candidates/);
  assert.throws(() => rankBySimilarity('abc', malformed), /Invalid candidates/);
  for (const text of samples) {
    for (const n of [0, 1, 2, 3, 16]) {
      assert.equal(JSON.stringify(extractNgrams(text, n)), rust.extract_ngrams_wasm(text, n));
      assert.equal(JSON.stringify(extractWordShingles(text, n)), rust.extract_word_shingles_wasm(text, n));
      assert.equal(JSON.stringify(minHashFingerprint(text, 17, n)), rust.min_hash_fingerprint_wasm(text, 17, n));
    }
    for (const other of samples) {
      assert.equal(contentSimilarity(text, other), rust.content_similarity_wasm(text, other));
      assert.equal(jaccardSimilarity(text, other), rust.jaccard_similarity_wasm(text, other));
    }
    for (const method of ['ngram', 'shingle'] as const) {
      for (const threshold of [-1, 0, 0.5, 1]) {
        const options = { method, threshold };
        const json = rust.rank_by_similarity_wasm(text, JSON.stringify(samples), JSON.stringify(options));
        assert.deepEqual(rankBySimilarity(text, samples, options), JSON.parse(json));
      }
    }
  }
});
