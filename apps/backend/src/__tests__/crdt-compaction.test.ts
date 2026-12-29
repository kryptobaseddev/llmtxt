import assert from 'node:assert/strict';
import { after, before, it } from 'node:test';
import type { FastifyInstance } from 'fastify';
import { eq, sql } from 'drizzle-orm';
import {
  crdt_apply_update, crdt_diff_update, crdt_get_text, crdt_make_incremental_update, crdt_make_state,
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
const { loadPendingUpdates, loadSectionState, persistCrdtUpdate } = await import('../crdt/persistence.js');
const { crdtPendingTotal } = await import('../middleware/metrics.js');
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
      id ${pg ? 'uuid DEFAULT gen_random_uuid()' : 'text'} PRIMARY KEY, document_id text, section_id text,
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

it('prunes only verified rows, then compacts retained edits when their dependencies arrive', async () => {
  const missing = crdt_apply_update(base, a);
  const orphan = crdt_make_incremental_update(missing, ' dependent');
  await seed('pending', [orphan, b]);
  assert.equal(await compactSection('doc', 'pending'), 1);
  assert.deepEqual(await read('pending'), { text: 'original edit-B', clock: 1, pending: 1 });
  assert.deepEqual(await loadPendingUpdates('doc', 'pending'), [orphan]);
  assert.equal(await compactSection('doc', 'pending'), 0);
  await persistCrdtUpdate('doc', 'pending', a, 'client');
  assert.equal(await compactSection('doc', 'pending'), 2);
  const expected = crdt_get_text(crdt_apply_update(crdt_apply_update(missing, orphan), b));
  assert.match(expected, /dependent/);
  assert.deepEqual(await read('pending'), { text: expected, clock: 0, pending: 0 });
});

it('aborts compaction on corruption rather than treating it as missing history', async () => {
  await seed('corrupt', [a, Buffer.from('invalid')]);
  await assert.rejects(compactSection('doc', 'corrupt'));
  assert.deepEqual(await read('corrupt'), { text: 'original', clock: 2, pending: 2 });
});

it('keeps a damaged WS section connected and heals it from an authorized SyncStep2', async (t) => {
  const { auth } = await import('../auth.js');
  const { wsCrdtRoutes, hasSectionSessions } = await import('../routes/ws-crdt.js');
  t.mock.method(auth.api, 'getSession', async () => ({ user: { id: 'owner' } }));
  const client = crdt_apply_update(base, a);
  const orphan = crdt_make_incremental_update(client, ' dependent');
  const live = crdt_make_incremental_update(crdt_apply_update(client, orphan), ' live');
  await seed('ws', [orphan]);
  const observed = async () => (await crdtPendingTotal.get()).values[0].value;
  const before = await observed();

  // Invoke the registered route and message handler with real persistence and a recording socket.
  let connect!: (socket: unknown, request: unknown) => Promise<void>;
  const frames: Buffer[] = [];
  const handlers: Record<string, (frame?: Buffer) => Promise<void>> = {};
  const socket = {
    send: (frame: Buffer) => frames.push(frame),
    close: t.mock.fn(),
    on: (event: string, handler: typeof handlers[string]) => { handlers[event] = handler; },
  };
  await wsCrdtRoutes({
    get: (_url: string, _opts: unknown, handler: typeof connect) => { connect = handler; },
    log: console,
    backendCore: {
      getDocumentBySlug: async () => ({ ownerId: 'owner' }),
      getCrdtState: async () => {
        const row = await loadSectionState('doc', 'ws');
        return { snapshotBase64: row?.crdtState.toString('base64') };
      },
      applyCrdtUpdate: async ({ updateBase64 }: { updateBase64: string }) => {
        const result = await persistCrdtUpdate('doc', 'ws', Buffer.from(updateBase64, 'base64'), 'owner');
        return { snapshotBase64: result.newState.toString('base64') };
      },
    },
  } as unknown as FastifyInstance);
  await connect(socket, { params: { slug: 'doc', sid: 'ws' }, headers: {}, query: {} });
  try {
    assert.ok(hasSectionSessions('doc', 'ws'));
    assert.equal(frames.at(-1)?.[0], 1);
    assert.deepEqual(await loadPendingUpdates('doc', 'ws'), [orphan]);
    assert.equal(await observed(), before + 1);
    await handlers.message(Buffer.concat([Buffer.from([3]), live]));
    assert.deepEqual(await loadPendingUpdates('doc', 'ws'), [orphan, live]);
    assert.equal(await observed(), before + 2);
    const request = frames.at(-1)!;
    assert.equal(request[0], 1);
    const diff = crdt_diff_update(client, request.subarray(1));
    await handlers.message(Buffer.concat([Buffer.from([2]), diff]));
    const text = 'original edit-A dependent live';
    assert.deepEqual(await read('ws'), { text, clock: 0, pending: 0 });
    assert.equal(socket.close.mock.callCount(), 0);
    assert.equal(crdt_get_text(frames.at(-1)!.subarray(1)), text);
  } finally {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    await handlers.close();
  }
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

it('serializes writes with compaction and preserves both edits', async () => {
  await persistCrdtUpdate('doc', 'race', base, 'client');
  await Promise.all([
    persistCrdtUpdate('doc', 'race', a, 'a'),
    compactSection('doc', 'race'),
    persistCrdtUpdate('doc', 'race', b, 'b'),
  ]);
  await compactSection('doc', 'race');
  const expected = crdt_get_text(crdt_apply_update(crdt_apply_update(base, a), b));
  assert.deepEqual(await read('race'), { text: expected, clock: 0, pending: 0 });
  assert.ok((await loadSectionState('doc', 'race'))?.updatedAt instanceof Date);
});

it('rolls back the SQLite log insert if the state upsert fails', { skip: Boolean(pg) }, async () => {
  await persistCrdtUpdate('doc', 'rollback', base, 'client');
  sqlite.exec(`CREATE TRIGGER reject_write BEFORE UPDATE ON section_crdt_states
    WHEN NEW.section_id = 'rollback' BEGIN SELECT RAISE(ABORT, 'reject write'); END`);
  await assert.rejects(persistCrdtUpdate('doc', 'rollback', a, 'client'));
  assert.deepEqual(await read('rollback'), { text: 'original', clock: 1, pending: 1 });
  assert.deepEqual(await loadPendingUpdates('doc', 'rollback'), [base]);
});
