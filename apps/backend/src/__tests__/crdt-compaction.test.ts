import assert from 'node:assert/strict';
import { after, before, it } from 'node:test';
import { eq, sql } from 'drizzle-orm';
import {
  crdt_apply_update, crdt_get_text, crdt_make_incremental_update, crdt_make_state,
} from '../crdt/primitives.js';

// CI runs this file once per driver. Use isolated tables even on a shared test server.
const pg = process.env.CRDT_PG_TEST_URL;
const namespace = `crdt_test_${crypto.randomUUID().replaceAll('-', '')}`;
if (pg) {
  const url = new URL(pg);
  url.searchParams.set('search_path', namespace);
  process.env.DATABASE_URL = url.href;
  process.env.DATABASE_PROVIDER = 'postgresql';
} else {
  process.env.DATABASE_URL = ':memory:';
  process.env.DATABASE_PROVIDER = 'sqlite';
}

const { db, schema, sqlite } = await import('../db/index.js');
const { compactSection } = await import('../crdt/compaction.js');
const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = schema;

before(async () => {
  if (pg) await db.execute(sql.raw(`CREATE SCHEMA ${namespace}`));
  const binary = pg ? 'bytea' : 'blob';
  const statements = [
    `CREATE TABLE section_crdt_states (
      document_id text, section_id text, crdt_state ${binary} NOT NULL, clock integer,
      updated_at ${pg ? 'timestamptz' : 'integer'}, PRIMARY KEY (document_id, section_id)
    )`,
    `CREATE TABLE section_crdt_updates (
      id ${pg ? 'uuid' : 'text'} PRIMARY KEY, document_id text, section_id text,
      update_blob ${binary} NOT NULL, seq bigint, client_id text,
      created_at ${pg ? 'timestamptz DEFAULT now()' : 'integer'}
    )`,
  ];
  for (const statement of statements) {
    if (pg) await db.execute(sql.raw(statement));
    else sqlite.exec(statement);
  }
});

after(async () => {
  if (pg) {
    await db.execute(sql.raw(`DROP SCHEMA ${namespace} CASCADE`));
    await db.$client.end();
  } else {
    sqlite.close();
  }
});

const base = crdt_make_state('original');
const a = crdt_make_incremental_update(base, ' edit-A');
const b = crdt_make_incremental_update(base, ' edit-B');

async function seed(sectionId: string, blobs: Buffer[]) {
  const key = { documentId: 'doc', sectionId };
  await db.insert(states).values({ ...key, crdtState: base, clock: blobs.length });
  await db.insert(updates).values(blobs.map((updateBlob, index) => ({
    ...key, id: crypto.randomUUID(), updateBlob, clientId: 'client',
    seq: pg ? BigInt(index + 1) : index + 1,
  })));
}

async function read(sectionId: string) {
  const [state] = await db.select().from(states).where(eq(states.sectionId, sectionId));
  const rows = await db.select().from(updates).where(eq(updates.sectionId, sectionId));
  return { text: crdt_get_text(state.crdtState), clock: state.clock, pending: rows.length };
}

it('compacts concurrent deltas against their base before pruning the log', async () => {
  await seed('ok', [a, b]);
  const expected = crdt_get_text(crdt_apply_update(crdt_apply_update(base, a), b));
  assert.match(expected, /edit-A/);
  assert.match(expected, /edit-B/);
  assert.equal(await compactSection('doc', 'ok'), 2);
  assert.deepEqual(await read('ok'), { text: expected, clock: 0, pending: 0 });
});

it('keeps every row and the previous snapshot when even one edit stays pending', async () => {
  const orphan = crdt_make_incremental_update(crdt_make_state('missing'), 'orphan');
  await seed('pending', [a, orphan]);
  await assert.rejects(compactSection('doc', 'pending'));
  assert.deepEqual(await read('pending'), { text: 'original', clock: 2, pending: 2 });
});

it('keeps the recent window during periodic cleanup and tolerates replay', async () => {
  await seed('gc', [a, a, b]);
  assert.equal(await compactSection('doc', 'gc', 3n), 2);
  assert.deepEqual(await read('gc'), { text: 'original edit-A', clock: 3, pending: 1 });
  assert.equal(await compactSection('doc', 'gc'), 1);
  assert.equal((await read('gc')).text, crdt_get_text(crdt_apply_update(crdt_apply_update(base, a), b)));
});

it('never deletes updates if the snapshot write was ignored', { skip: Boolean(pg) }, async () => {
  await seed('ignored', [a]);
  sqlite.exec(`CREATE TRIGGER ignore_write BEFORE UPDATE ON section_crdt_states
    WHEN NEW.section_id = 'ignored' BEGIN SELECT RAISE(IGNORE); END`);
  await assert.rejects(compactSection('doc', 'ignored'), /store verified CRDT snapshot/);
  assert.deepEqual(await read('ignored'), { text: 'original', clock: 1, pending: 1 });
});
