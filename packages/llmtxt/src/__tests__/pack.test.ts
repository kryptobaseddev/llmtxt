import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { it } from 'node:test';
import { zstdCompressSync, zstdDecompressSync } from 'node:zlib';
import type { PackApi, PackVersion } from '../pack/index.js';

// Exercise the published entry points without requiring dist during tsc.
const entry = 'llmtxt/pack';
const pack: PackApi = await import(entry);
const web: typeof import('../pack/web.js') = await import(entry + '/web');
const lmdEntry = 'llmtxt/lmd';
const lmd: typeof import('../lmd/index.js') = await import(lmdEntry);
const lmdWeb: typeof import('../lmd/web.js') = await import(lmdEntry + '/web');
const encode = (text: string) => new TextEncoder().encode(text);
const doc = { task: 'notes', slug: 'résumé', mime: 'text/markdown' };
const binary = { task: 'notes', slug: 'data', mime: 'application/octet-stream' };
const versions: PackVersion[] = [
  { ...doc, versionUid: '1', bytes: encode('') },
  { ...doc, versionUid: '2', parentVersionUid: '1', bytes: encode('\uFEFF# Café\r\n東京 🌊\r\n') },
  { ...binary, versionUid: '1', bytes: Uint8Array.of(9, 0xff, 0, 0x80, 8).subarray(1, 4) },
  { ...binary, versionUid: '2', parentVersionUid: '1', bytes: encode('new\r\n') },
  { ...doc, task: 'copy', versionUid: '2', bytes: encode('\uFEFF# Café\r\n東京 🌊\r\n') },
];

function roundTrip(writer: PackApi, reader: PackApi) {
  const data = writer.build(versions);
  assert.ok(data instanceof Uint8Array);
  const archive = reader.open(data);
  try {
    data.fill(0); // The reader owns a snapshot.
    archive.verify();
    const entries = archive.list();
    assert.equal(entries.length, versions.length);
    for (const { bytes, ...version } of versions) {
      const match = entries.find(e => e.task === version.task && e.slug === version.slug
        && e.versionUid === version.versionUid);
      assert.deepEqual(match, {
        ...version,
        parentVersionUid: version.parentVersionUid ?? null,
        byteSize: bytes.length,
        sha256: createHash('sha256').update(bytes).digest('hex'),
        cold: false,
      });
      assert.deepEqual(archive.read(version), bytes);
    }
    assert.deepEqual(
      archive.search(encode('東京 🌊')),
      entries.filter(e => e.slug === doc.slug && e.versionUid === '2'),
    );
    assert.deepEqual(
      archive.search(Uint8Array.of(0xff, 0)),
      entries.filter(e => e.slug === binary.slug && e.versionUid === '1'),
    );
    assert.deepEqual(archive.search(encode('absent')), []);
    assert.deepEqual(archive.search(new Uint8Array()), entries);
    assert.throws(() => archive.read({ ...doc, versionUid: 'missing' }), /version not found/);
    assert.throws(() => archive.search(new Uint8Array(65_537)), /byte limit/);
  } finally {
    archive.close();
  }
}

it('round-trips all versions and shared bodies through llmtxt/pack', () => roundTrip(pack, pack));

it('exchanges packs in both directions with the browser build', async () => {
  assert.throws(() => web.build(versions), /await init/);
  await web.init(readFileSync(new URL(import.meta.resolve('llmtxt/pack/web.wasm'))));
  assert.throws(() => lmdWeb.scan(''), /await init/);
  await lmdWeb.init(readFileSync(new URL(import.meta.resolve('llmtxt/lmd/web.wasm'))));
  assert.deepEqual(lmdWeb.scan('Hello'), lmd.scan('Hello'));
  roundTrip(pack, web);
  roundTrip(web, pack);
});

it('refuses truncated input, excessive lengths and damaged metadata or payloads', () => {
  const data = pack.build(versions);
  assert.throws(() => pack.open(data.subarray(0, 11)), /truncated/);
  const oversized = data.slice();
  oversized.fill(0xff, -48, -40); // Footer index length.
  assert.throws(() => pack.open(oversized), /limit/);
  const damaged = data.slice();
  damaged[damaged.length - 57] ^= 1; // Last index byte.
  assert.throws(() => pack.open(damaged), /digest mismatch/);

  data[12] ^= 1; // First compressed block, after the magic and version.
  const archive = pack.open(data);
  try {
    assert.throws(() => archive.verify(), /codec failed|digest mismatch/);
  } finally {
    archive.close();
  }
});

function reseal(payload: Buffer, index: Buffer, footer: Buffer) {
  footer.writeBigUInt64LE(BigInt(payload.length));
  footer.writeBigUInt64LE(BigInt(index.length), 8);
  createHash('sha256').update(index).digest().copy(footer, 16);
  return Buffer.concat([payload, index, footer]);
}

it('refuses an uncacheable block before decoding any chunks', () => {
  const data = Buffer.from(pack.build([{ ...versions[0], bytes: encode('abc') }]));
  const footer = data.subarray(-56);
  const offset = Number(footer.readBigUInt64LE());
  const index = data.subarray(offset, -56);
  // Block offset, compressed length and raw length each take one byte here.
  const pos = index.indexOf('zstd/1') + 6 + 2;
  assert.equal(index[pos], 3);
  const huge = Buffer.from([0x80, 0x80, 0x80, 0x40]); // 128 MiB as unsigned LEB128.
  const changed = Buffer.concat([index.subarray(0, pos), huge, index.subarray(pos + 1)]);
  const oversized = reseal(data.subarray(0, offset), changed, footer);
  assert.throws(() => pack.open(oversized), /block exceeds WASM cache limit/);
});

it('refuses xz/1 at open even with a valid index digest', () => {
  const data = Buffer.from(pack.build(versions));
  const footer = data.subarray(-56);
  const offset = Number(footer.readBigUInt64LE());
  const index = data.subarray(offset, -56);
  const method = index.indexOf('\x06zstd/1');
  assert.ok(method >= 0);
  const changed = Buffer.concat([
    index.subarray(0, method), Buffer.from('\x04xz/1'), index.subarray(method + 7),
  ]);
  const unsupported = reseal(data.subarray(0, offset), changed, footer);
  assert.throws(() => pack.open(unsupported), /unknown LTXP block codec id: xz\/1/);
});

const LIVE_DIGEST = '11611c79adf9c3f0af82d77f423b6ff00d0c7523a940930e4316a477a024cd19';
const ARCHIVE_DIGEST = 'a04fa8f46c84bd3fce32dbb6e8f27eb4fcfd03a3341f9d40b3e6c42c70523992';
const SHORT_DIGEST = '912e7db7bd400c2bf32ea4b0eb5998a9d0f4a062b92e79d3550eff7f860102b0';

it('rejects duplicate keys and oversized or ill-typed versions before building', () => {
  const v = versions[0];
  assert.throws(() => pack.build(Array<PackVersion>(262_145)), /too many/);
  assert.throws(() => pack.build([v, v]), /duplicate pack version/);
  assert.throws(() => pack.build([{ ...v, versionUid: 'é'.repeat(257) }]), /too long/);
  assert.throws(() => pack.build([{ ...v, bytes: new Uint8Array((16 << 20) + 1) }]), /byte limit/);
  const bytes = new Uint8Array(2_000);
  const names = [v.task, v.slug, v.versionUid, v.parentVersionUid ?? '', v.mime].join('');
  const maxBytes = 2_000 + Buffer.byteLength(names);
  assert.throws(() => pack.build([{ ...v, bytes }], { maxBytes: maxBytes - 1 }), /byte limit/);
  pack.build([{ ...v, bytes }], { maxBytes });
  assert.throws(() => pack.build([{ ...v, bytes: new Uint8Array() }], { maxBytes: 0 }), /byte limit/);
  for (const maxBytes of [-1, 1.5, NaN, 512 * 2 ** 20 + 1]) {
    assert.throws(() => pack.build([v], { maxBytes }), /maxBytes/);
  }
  // @ts-expect-error The options are an object.
  assert.throws(() => pack.build([v], 'archive'), /expected options/);
  // @ts-expect-error There are two profiles.
  assert.throws(() => pack.build([v], { profile: 'tiny' }), /unknown pack profile/);
  // @ts-expect-error There are two orders.
  assert.throws(() => pack.build([v], { order: 'random' }), /unknown pack order/);
  // @ts-expect-error JavaScript callers can pass any value.
  assert.throws(() => pack.build([v], { shortAddresses: 1 }), /shortAddresses/);
  for (const blockBytes of [0, 4_095, 4_096.5, NaN, 16 * 2 ** 20 + 1]) {
    assert.throws(() => pack.build([v], { blockBytes }), /blockBytes/);
  }
  // @ts-expect-error A misspelled option is an error, not ignored.
  assert.throws(() => pack.build([v], { shortaddresses: true }), /unknown pack option: shortaddresses/);
  // @ts-expect-error A list is not an object of options.
  assert.throws(() => pack.build([v], []), /expected options/);
  let state = 1;
  const noise = new Uint8Array(400_000).map(() => (state = (state * 48_271) % 2_147_483_647) >> 8);
  assert.throws(
    () => pack.build([{ ...v, bytes: noise }], { blockBytes: 4_096 }),
    { name: 'RangeError', message: /blockBytes is too small/ },
  );
  const archive = pack.open(pack.build([v], { shortAddresses: true }));
  try {
    for (const options of [null, 5, true, [], { fullAddresses: 'yes' }, { fullAddresses: 1 }, { full: true }]) {
      // @ts-expect-error JavaScript callers can pass any value.
      assert.throws(() => archive.list(options), TypeError);
    }
    assert.equal(archive.list({ fullAddresses: undefined })[0].sha256, null);
  } finally {
    archive.close();
  }
  // @ts-expect-error JavaScript callers can pass text in place of a byte view.
  assert.throws(() => pack.build([{ ...v, bytes: 'not bytes' }]), /Uint8Array/);
});

/** The same versions as in the Rust test `fixed_input_gives_fixed_bytes`. */
function fixedInput(): PackVersion[] {
  let state = 1n;
  const word = () => {
    state = BigInt.asUintN(64, state * 6_364_136_223_846_793_005n + 1n);
    return (state >> 48n).toString(16);
  };
  const rows: PackVersion[] = [];
  for (let document = 0; document < 8; document++) {
    const lines = Array.from({ length: 300 }, () => `${word()} ${word()} é\n`);
    for (let version = 0; version < 5; version++) {
      lines[version * 7] = `changed ${word()}\n`;
      rows.push({
        task: 't', slug: `d${document}`, versionUid: `${version}`,
        parentVersionUid: version ? `${version - 1}` : null,
        mime: 'text/plain', bytes: encode(lines.join('')),
      });
    }
  }
  return rows;
}

it('gives the same bytes as the native engine, in any order', () => {
  const rows = fixedInput();
  for (const [profile, digest] of [['live', LIVE_DIGEST], ['archive', ARCHIVE_DIGEST]] as const) {
    for (const input of [rows, [...rows].reverse()]) {
      const data = pack.build(input, { profile });
      assert.equal(createHash('sha256').update(data).digest('hex'), digest, profile);
      const archive = pack.open(data);
      archive.verify();
      archive.close();
    }
  }
});

it('gives the same bytes as the native engine with all other options', () => {
  const options = { shortAddresses: true, order: 'sequence', blockBytes: 64 * 2 ** 10 } as const;
  const rows = fixedInput();
  const data = pack.build(rows, options);
  assert.equal(createHash('sha256').update(data).digest('hex'), SHORT_DIGEST);
  assert.notDeepEqual(pack.build([...rows].reverse(), options), data);
});

it('lists, reads, searches and verifies a pack with short addresses', async () => {
  await web.init(readFileSync(new URL(import.meta.resolve('llmtxt/pack/web.wasm'))));
  for (const [writer, reader] of [[pack, web], [web, pack]] as const) {
    const data = writer.build(versions, { shortAddresses: true });
    assert.ok(data.length < writer.build(versions).length);
    const full = reader.open(writer.build(versions));
    const short = reader.open(data);
    try {
      short.verify();
      const entries = full.list();
      const unknown = entries.map(entry => ({ ...entry, sha256: null }));
      assert.deepEqual(full.list({ fullAddresses: true }), entries);
      assert.deepEqual(short.list(), unknown);
      assert.deepEqual(short.list({ fullAddresses: true }), entries);
      assert.deepEqual(short.search(new Uint8Array()), unknown);
      assert.deepEqual(
        short.search(encode('東京 🌊')),
        full.search(encode('東京 🌊')).map(entry => ({ ...entry, sha256: null })),
      );
      for (const version of versions) assert.deepEqual(short.read(version), version.bytes);
      assert.throws(() => short.read({ ...doc, versionUid: 'missing' }), /version not found/);
    } finally {
      full.close();
      short.close();
    }
    data[12] ^= 1; // First compressed block.
    const damaged = reader.open(data);
    try {
      assert.throws(() => damaged.verify(), /codec failed|digest mismatch/);
      assert.throws(() => damaged.list({ fullAddresses: true }), /codec failed|digest mismatch/);
    } finally {
      damaged.close();
    }
  }
});

it('refuses names that could not be listed again, before it builds', () => {
  const slug = '\u0001'.repeat(1_024); // Six times as long in JSON.
  const rows = Array.from({ length: 12_000 }, (_, i): PackVersion => ({
    ...versions[0], slug, versionUid: `${i}`, parentVersionUid: null, bytes: new Uint8Array(),
  }));
  const before = performance.now();
  assert.throws(() => pack.build(rows, { maxBytes: 64 * 2 ** 20 }), /listing/);
  assert.ok(performance.now() - before < 5_000);
});

it('builds and reads more than the default limit when asked to', () => {
  const big = { ...versions[0], bytes: Buffer.alloc(20 * 2 ** 20, 'twenty MiB of text that repeats ') };
  assert.throws(() => pack.build([big]), /byte limit/);
  const archive = pack.open(pack.build([big], { maxBytes: 32 * 2 ** 20 }));
  try {
    assert.deepEqual(Buffer.from(archive.read(big)), big.bytes);
  } finally {
    archive.close();
  }
});

function checkBadCalls(api: PackApi, scan: typeof lmd.scan) {
  const v = versions[1];
  const archive = api.open(api.build([v]));
  const detached = Uint8Array.of(1);
  structuredClone(detached.buffer, { transfer: [detached.buffer] });
  try {
    for (const bytes of [
      detached,
      Object.defineProperty(Uint8Array.of(1), 'length', { get: () => 0 }),
      Object.defineProperty(Uint8Array.of(1), 'length', { get: () => 100_000 }),
    ]) {
      for (let i = 0; i < 2048; i++) {
        assert.throws(() => api.open(bytes), TypeError);
        assert.throws(() => api.build([{ ...v, bytes }]), TypeError);
        assert.throws(() => archive.search(bytes), TypeError);
      }
      roundTrip(api, api);
      assert.deepEqual(scan('Hello').references, []);
    }
  } finally {
    archive.close();
  }
  archive.close();
  for (let i = 0; i < 2048; i++) {
    assert.throws(() => archive.read(v), /closed/);
    assert.throws(() => archive.list(), /closed/);
    assert.throws(() => archive.search(v.bytes), /closed/);
    assert.throws(() => archive.verify(), /closed/);
  }
  roundTrip(api, api);
  assert.deepEqual(scan('Hello').references, []);
}

it('keeps both WASM instances usable after invalid views and calls after close', async () => {
  checkBadCalls(pack, lmd.scan);
  await web.init(readFileSync(new URL(import.meta.resolve('llmtxt/pack/web.wasm'))));
  await lmdWeb.init(readFileSync(new URL(import.meta.resolve('llmtxt/lmd/web.wasm'))));
  checkBadCalls(web, lmdWeb.scan);
});

it('refuses a resealed manifest with the wrong version length', () => {
  const version = { ...doc, versionUid: 'size-check', bytes: encode('abc') };
  const data = Buffer.from(pack.build([version]));
  const footer = data.subarray(-56);
  const offset = Number(footer.readBigUInt64LE());
  const index = data.subarray(offset, -56);
  // One small block, one-byte table offset and two-byte compressed length.
  const directory = index.lastIndexOf('zstd/1') + 6;
  const start = index[directory];
  const tables = zstdDecompressSync(data.subarray(start, offset));
  // The UID is followed by no parent, MIME index 0, local object 0, size 3.
  const pos = tables.indexOf(version.versionUid) + version.versionUid.length;
  assert.deepEqual([...tables.subarray(pos, pos + 5)], [0, 0, 1, 0, 3]);
  tables[pos + 4] = 4;
  const compressed = zstdCompressSync(tables);
  assert.ok(compressed.length >= 128 && compressed.length < 16_384);
  index[directory + 1] = (compressed.length & 127) | 128;
  index[directory + 2] = compressed.length >> 7;
  createHash('sha256').update(tables).digest().copy(index, index.length - 32);
  const payload = Buffer.concat([data.subarray(0, start), compressed]);
  const archive = pack.open(reseal(payload, index, footer));
  try {
    assert.throws(() => archive.read(version), /length mismatch/);
    assert.throws(() => archive.verify(), /length mismatch/);
  } finally {
    archive.close();
  }
});
