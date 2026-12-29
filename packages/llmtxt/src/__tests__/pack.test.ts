import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { it } from 'node:test';
import type { PackApi, PackVersion } from '../pack/index.js';

// Exercise the published entry points without requiring dist during tsc.
const entry = 'llmtxt/pack';
const pack: PackApi = await import(entry);
const web: typeof import('../pack/web.js') = await import(entry + '/web');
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
  footer.writeBigUInt64LE(BigInt(changed.length), 8);
  createHash('sha256').update(changed).digest().copy(footer, 16);
  const unsupported = Buffer.concat([data.subarray(0, offset), changed, footer]);
  assert.throws(() => pack.open(unsupported), /unknown LTXP block codec id: xz\/1/);
});

it('rejects duplicate keys and oversized or ill-typed versions before building', () => {
  const v = versions[0];
  assert.throws(() => pack.build(Array<PackVersion>(16_385)), /too many/);
  assert.throws(() => pack.build([v, v]), /duplicate pack version/);
  assert.throws(() => pack.build([{ ...v, versionUid: 'é'.repeat(257) }]), /too long/);
  assert.throws(() => pack.build([{ ...v, bytes: new Uint8Array((16 << 20) + 1) }]), /byte limit/);
  // @ts-expect-error JavaScript callers can pass text in place of a byte view.
  assert.throws(() => pack.build([{ ...v, bytes: 'not bytes' }]), /Uint8Array/);
});
