import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { after, before, it } from 'node:test';
import type { FastifyInstance } from 'fastify';
import { eq, sql } from 'drizzle-orm';
import {
  crdt_apply_update, crdt_diff_update, crdt_get_text, crdt_make_incremental_update, crdt_make_state, crdt_state_vector,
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
const { MAX_PENDING_ROWS, PendingCrdtUpdate, loadSectionState, persistCrdtUpdate } = await import('../crdt/persistence.js');
const { pendingRows } = await import('../crdt/replay.js');
const { crdtPendingTotal, crdtQuarantinedTotal } = await import('../middleware/metrics.js');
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
  statements.push(`INSERT INTO section_crdt_updates(id,document_id,section_id,update_blob,seq,client_id,created_at)
     VALUES ('00000000-0000-0000-0000-000000000001','doc','legacy',${pg ? "decode('616263','hex')" : "X'616263'"},1,'legacy',${pg ? 'now()' : '0'})`);
  if (pg) {
    statements.push(
      'CREATE TABLE documents (id text PRIMARY KEY, slug text, owner_id text, visibility text)',
      "INSERT INTO documents VALUES ('d','doc','owner','private')",
      'CREATE TABLE document_roles (document_id text, user_id text)',
      "INSERT INTO document_roles VALUES ('d','viewer')",
      'CREATE TABLE document_orgs (document_id text, org_id text)',
      'CREATE TABLE org_members (org_id text, user_id text)',
    );
    // Exercise the real visibility policies, including their cross-table lookups.
    for (const name of ['20260418220000_rls_documents', '20260418250000_rls_crdt_tables', '20260418260000_rls_remaining_tables']) {
      const file = new URL(`../db/migrations-pg/${name}/migration.sql`, import.meta.url);
      statements.push(...readFileSync(file, 'utf8').split('--> statement-breakpoint').filter(stmt =>
        /(?:ALTER TABLE|CREATE POLICY \w+ ON) (?:documents|document_roles|section_crdt_states|section_crdt_updates)\b/.test(stmt)));
    }
  }
  const migration = new URL(`../db/migrations${pg ? '-pg' : ''}/20261228000000_crdt_pending/migration.sql`, import.meta.url);
  statements.push(...readFileSync(migration, 'utf8').split('--> statement-breakpoint'));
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

it('migrates a populated table without rewriting bytes and leaves a valid partial index', async () => {
  const [legacy] = await db.select().from(updates).where(eq(updates.sectionId, 'legacy'));
  assert.equal(legacy.pendingHash, '');
  assert.equal(Buffer.from(legacy.updateBlob).toString(), 'abc');
  if (pg) {
    const [index] = await db.execute(sql`SELECT indisvalid, indpred IS NOT NULL AS partial FROM pg_index
      WHERE indexrelid = 'section_crdt_updates_pending_idx'::regclass`);
    assert.ok(index.indisvalid && index.partial);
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

async function retained(sectionId: string) {
  return (await pendingRows('doc', sectionId)).map((row: { updateBlob: Buffer }) => Buffer.from(row.updateBlob));
}

async function read(sectionId: string) {
  const [state] = await db.select().from(states).where(eq(states.sectionId, sectionId));
  const rows = await db.select().from(updates).where(eq(updates.sectionId, sectionId));
  return { text: crdt_get_text(state.crdtState), clock: state.clock, pending: rows.length };
}

it('quarantines a reused peer counter instead of pruning a different edit', async () => {
  const { Loro } = createRequire(import.meta.resolve('llmtxt/crdt-primitives'))('loro-crdt');
  const edit = (value: string) => {
    const doc = new Loro();
    doc.import(base);
    doc.setPeerId(42n);
    const from = doc.version();
    doc.getText('content').insert(0, value);
    return Buffer.from(doc.export({ mode: 'update', from }));
  };
  const left = edit('L');
  const right = edit('R');
  await seed('older-edit', [left]);
  await assert.rejects(persistCrdtUpdate('doc', 'older-edit', right, 'owner'), /conflicting peer history/);
  assert.deepEqual(await retained('older-edit'), [left]);
  assert.equal(await compactSection('doc', 'older-edit'), 1);
  assert.equal((await read('older-edit')).text, 'Loriginal');
  // Even if a new snapshot supplies the missing base and a competing ID,
  // the earlier acknowledgement must remain recoverable.
  await assert.rejects(persistCrdtUpdate('doc', 'orphan-collision', left, 'owner'), PendingCrdtUpdate);
  await assert.rejects(persistCrdtUpdate('doc', 'orphan-collision', crdt_apply_update(base, right), 'owner'),
    /conflicting peer history/);
  assert.deepEqual(await retained('orphan-collision'), [left]);
  const healed = await persistCrdtUpdate('doc', 'orphan-collision', base, 'owner');
  assert.equal(crdt_get_text(healed.newState), 'Loriginal');
  await seed('collision', [left, right]);
  assert.equal(await compactSection('doc', 'collision'), 1);
  assert.equal((await read('collision')).text, 'Loriginal');
  const [row] = await db.select().from(updates).where(eq(updates.sectionId, 'collision'));
  assert.equal(row.pendingHash, 'quarantined');
  assert.ok(right.equals(row.updateBlob));
  await assert.rejects(persistCrdtUpdate('doc', 'collision', right, 'owner'), /conflicting peer history/);
});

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
  assert.deepEqual(await retained('pending'), [orphan]);
  assert.equal(await compactSection('doc', 'pending'), 0);
  await persistCrdtUpdate('doc', 'pending', a, 'client');
  const expected = crdt_get_text(crdt_apply_update(crdt_apply_update(missing, orphan), b));
  assert.match(expected, /dependent/);
  assert.deepEqual(await retained('pending'), []);
  assert.equal((await read('pending')).text, expected);
  assert.equal(await compactSection('doc', 'pending'), 1);
  assert.deepEqual(await read('pending'), { text: expected, clock: 0, pending: 0 });
});

it('isolates undecodable legacy rows without losing bytes or blocking a valid write', async () => {
  const observed = async () => (await crdtQuarantinedTotal.get()).values[0].value;
  const before = await observed();
  const corrupt = Buffer.from('invalid');
  await seed('corrupt', [corrupt, a, Buffer.alloc(0)]);
  const { newState } = await persistCrdtUpdate('doc', 'corrupt', b, 'owner');
  assert.equal(crdt_get_text(newState), crdt_get_text(crdt_apply_update(crdt_apply_update(base, a), b)));
  assert.equal(await observed(), before + 2);
  assert.equal(await compactSection('doc', 'corrupt'), 1);
  assert.equal(await compactSection('doc', 'corrupt'), 0);
  assert.equal(await observed(), before + 2);
  const rows = await db.select().from(updates).where(eq(updates.sectionId, 'corrupt')).orderBy(updates.seq);
  assert.equal(rows.length, 2);
  assert.equal(rows[0].pendingHash, 'quarantined');
  assert.deepEqual(Buffer.from(rows[0].updateBlob), corrupt);
  assert.equal(rows[1].updateBlob.length, 0);
  await assert.rejects(persistCrdtUpdate('doc', 'corrupt', corrupt, 'owner'), /Invalid Loro update/);
});

it('keeps a damaged WS section connected and heals it from an authorized SyncStep2', async (t) => {
  const { auth } = await import('../auth.js');
  const { wsCrdtRoutes, hasSectionSessions } = await import('../routes/ws-crdt.js');
  t.mock.method(auth.api, 'getSession', async () => ({ user: { id: 'owner' } }));
  const client = crdt_apply_update(base, a);
  const orphan = crdt_make_incremental_update(client, ' dependent');
  const live = crdt_make_incremental_update(crdt_apply_update(client, orphan), ' live');
  await seed('ws', [Buffer.from('undecodable'), orphan]);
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
  const opening = connect(socket, { params: { slug: 'doc', sid: 'ws' }, headers: {}, query: {} });
  assert.equal(typeof handlers.message, 'function', 'install the listener synchronously');
  await opening;
  try {
    assert.ok(hasSectionSessions('doc', 'ws'));
    assert.equal(frames.at(-1)?.[0], 1);
    assert.deepEqual(await retained('ws'), [orphan]);
    assert.equal(await observed(), before + 1);
    await handlers.message(Buffer.concat([Buffer.from([3]), live]));
    assert.deepEqual(await retained('ws'), [orphan, live]);
    assert.equal(await observed(), before + 2);
    assert.deepEqual(JSON.parse(frames.at(-2)!.toString()), {
      type: 'crdt_status', status: 'pending_dependencies', stored: true, applied: false,
    });
    const request = frames.at(-1)!;
    assert.equal(request[0], 1);
    const diff = crdt_diff_update(client, request.subarray(1));
    await handlers.message(Buffer.concat([Buffer.from([2]), diff]));
    const text = 'original edit-A dependent live';
    assert.deepEqual(await retained('ws'), []);
    assert.equal((await read('ws')).text, text);
    assert.equal(await compactSection('doc', 'ws'), 1);
    assert.deepEqual(await read('ws'), { text, clock: 0, pending: 1 });
    assert.equal(socket.close.mock.callCount(), 0);
    assert.equal(crdt_get_text(crdt_apply_update(base, frames.at(-1)!.subarray(1))), text);

    let local = crdt_apply_update(base, frames.at(-1)!.subarray(1));
    const burst = [];
    const start = frames.length;
    for (let i = 0; i < MAX_PENDING_ROWS + 4; i++) {
      const update = crdt_make_incremental_update(local, String(i));
      local = crdt_apply_update(local, update);
      burst.push(handlers.message(Buffer.concat([Buffer.from([3]), update])));
    }
    await Promise.all(burst);
    assert.equal((await read('ws')).text, crdt_get_text(local));
    const receipts = frames.slice(start).filter(frame => frame[0] === 123).map(frame => JSON.parse(frame.toString()));
    assert.equal(receipts.length, burst.length);
    assert.ok(receipts.every(r => r.status === 'applied' && r.applied && r.updateHash.length === 64));
    assert.equal(socket.close.mock.callCount(), 0);
  } finally {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    await handlers.close();
  }
});

it('deduplicates concurrent orphan writes, refuses excess and heals even a full queue', async () => {
  const sid = 'limits';
  const missing = crdt_apply_update(base, a);
  await persistCrdtUpdate('doc', sid, base, 'writer');
  const orphans = Array.from({ length: MAX_PENDING_ROWS + 1 }, (_, i) =>
    crdt_make_incremental_update(missing, ` [${i}]`));
  const send = (blob: Buffer, stored: boolean) => assert.rejects(
    persistCrdtUpdate('doc', sid, blob, 'writer'),
    (err: unknown) => err instanceof PendingCrdtUpdate && err.stored === stored,
  );
  await Promise.all([send(orphans[0], true), send(orphans[0], true)]);
  for (const update of orphans.slice(1, -1)) await send(update, true);
  await send(orphans[0], true);
  await send(orphans.at(-1)!, false);
  assert.deepEqual(await retained(sid), orphans.slice(0, -1));
  const { newState } = await persistCrdtUpdate('doc', sid, a, 'other-session');
  assert.deepEqual(await retained(sid), []);
  const expected = orphans.slice(0, -1).reduce(crdt_apply_update, missing);
  assert.equal(crdt_get_text(newState), crdt_get_text(expected));
  assert.equal(await compactSection('doc', sid), 2);
  assert.equal((await read(sid)).text, crdt_get_text(expected));
});

it('reports retained HTTP posts and publishes all edits when the dependency arrives', async () => {
  const { crdtRoutes } = await import('../routes/crdt.js');
  const { subscribeCrdtUpdates } = await import('../realtime/redis-pubsub.js');
  const sid = 'http';
  await persistCrdtUpdate('doc', sid, base, 'owner');
  const missing = crdt_apply_update(base, a);
  const orphan = crdt_make_incremental_update(missing, ' dependent');
  const broadcasts: Buffer[] = [];
  const unsubscribe = subscribeCrdtUpdates('doc', sid, (_doc, _sec, bytes) => broadcasts.push(bytes));
  const state = (snapshot: Buffer) => ({
    snapshotBase64: snapshot.toString('base64'), stateVectorBase64: crdt_state_vector(snapshot).toString('base64'),
  });
  const server = { backendCore: {
    getDocumentBySlug: async () => ({ ownerId: 'owner' }),
    getCrdtState: async () => state((await loadSectionState('doc', sid))!.crdtState),
    applyCrdtUpdate: async ({ updateBase64 }: { updateBase64: string }) =>
      state((await persistCrdtUpdate('doc', sid, Buffer.from(updateBase64, 'base64'), 'owner')).newState),
  } };
  let post!: (req: unknown, reply: unknown) => Promise<{ code: number; status: string; stored: boolean; applied: boolean }>;
  await crdtRoutes({
    get() {}, post: (_url: string, _opts: unknown, handler: typeof post) => { post = handler; }, log: console,
  } as unknown as FastifyInstance);
  const send = (blob: Buffer) => post({
    server, params: { slug: 'doc', sid }, user: { id: 'owner' }, body: { updateBase64: blob.toString('base64') },
  }, { status: (code: number) => ({ send: (body: object) => ({ code, ...body }) }) });
  try {
    assert.equal((await send(Buffer.from('invalid'))).code, 400);
    const deferred = await send(orphan);
    assert.deepEqual(deferred, {
      code: 202, status: 'pending_dependencies', stored: true, applied: false,
      stateVectorBase64: crdt_state_vector(base).toString('base64'),
    });
    assert.deepEqual(await retained(sid), [orphan]);
    const unrelated = crdt_make_state('unrelated');
    for (let i = 1; i < MAX_PENDING_ROWS; i++) {
      assert.equal((await send(crdt_make_incremental_update(unrelated, String(i)))).code, 202);
    }
    assert.deepEqual(await send(crdt_make_incremental_update(unrelated, 'overflow')), {
      code: 429, status: 'pending_limit', stored: false, applied: false,
      stateVectorBase64: crdt_state_vector(base).toString('base64'),
    });
    assert.equal((await retained(sid)).length, MAX_PENDING_ROWS);
    assert.equal(broadcasts.length, 0);
    assert.equal((await send(a)).code, 200);
    assert.equal((await retained(sid)).length, MAX_PENDING_ROWS - 1);
    assert.equal((await read(sid)).text, 'original edit-A dependent');
    assert.equal(broadcasts.length, 1);
    assert.equal(crdt_get_text(crdt_apply_update(base, broadcasts[0])), 'original edit-A dependent');
  } finally {
    unsubscribe();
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

it('never acknowledges a retained edit when its insert was ignored', { skip: Boolean(pg) }, async () => {
  await persistCrdtUpdate('doc', 'ignore-insert', base, 'owner');
  sqlite.exec(`CREATE TRIGGER ignore_insert BEFORE INSERT ON section_crdt_updates
    WHEN NEW.section_id = 'ignore-insert' BEGIN SELECT RAISE(IGNORE); END`);
  const orphan = crdt_make_incremental_update(crdt_apply_update(base, a), ' dependent');
  await assert.rejects(persistCrdtUpdate('doc', 'ignore-insert', orphan, 'owner'), /Failed to store CRDT update/);
  assert.deepEqual(await retained('ignore-insert'), []);
  assert.deepEqual(await read('ignore-insert'), { text: 'original', clock: 1, pending: 1 });
});

it('rolls back the SQLite log insert if the state upsert fails', { skip: Boolean(pg) }, async () => {
  await persistCrdtUpdate('doc', 'rollback', base, 'client');
  sqlite.exec(`CREATE TRIGGER reject_write BEFORE UPDATE ON section_crdt_states
    WHEN NEW.section_id = 'rollback' BEGIN SELECT RAISE(ABORT, 'reject write'); END`);
  await assert.rejects(persistCrdtUpdate('doc', 'rollback', a, 'client'));
  assert.deepEqual(await read('rollback'), { text: 'original', clock: 1, pending: 1 });
  assert.deepEqual(await retained('rollback'), []);
});

it('blocks legacy compaction and six-hour cleanup after a pending acknowledgement', async () => {
  const sid = 'deploy-overlap';
  await persistCrdtUpdate('doc', sid, base, 'owner');
  const orphan = crdt_make_incremental_update(crdt_apply_update(base, a), ' later');
  await assert.rejects(persistCrdtUpdate('doc', sid, orphan, 'owner'),
    (err: unknown) => err instanceof PendingCrdtUpdate && err.stored);
  const [row] = await db.select().from(updates).where(eq(updates.sectionId, sid)).orderBy(updates.seq).offset(1).limit(1);
  // Legacy compaction targets IDs, cleanup targets a sequence range.
  await assert.rejects(async () => db.delete(updates).where(eq(updates.id, row.id)));
  await assert.rejects(async () => db.delete(updates).where(sql`section_id = ${sid} AND seq < 99`));
  assert.deepEqual(await retained(sid), [orphan]);
  const { newState } = await persistCrdtUpdate('doc', sid, a, 'owner');
  assert.equal(crdt_get_text(newState), 'original edit-A later');
  assert.equal(await compactSection('doc', sid), 2);
});

it('expires a full active queue without losing rows and heals them on periodic replay', async () => {
  const sid = 'old';
  const missing = crdt_apply_update(base, a);
  const old = Array.from({ length: MAX_PENDING_ROWS }, (_, i) => crdt_make_incremental_update(missing, 'old' + i));
  await seed(sid, old);
  await db.update(updates).set({ createdAt: pg ? new Date(0) : 0 }).where(eq(updates.sectionId, sid));
  const fresh = crdt_make_incremental_update(missing, 'fresh');
  await assert.rejects(persistCrdtUpdate('doc', sid, fresh, 'owner'),
    (err: unknown) => err instanceof PendingCrdtUpdate && err.stored);
  assert.deepEqual(await retained(sid), [fresh]);
  const archived = await db.select().from(updates).where(eq(updates.pendingHash, 'expired')).orderBy(updates.seq);
  assert.deepEqual(archived.map((r: { updateBlob: Buffer }) => Buffer.from(r.updateBlob)), old);
  await persistCrdtUpdate('doc', sid, a, 'owner');
  assert.equal(await compactSection('doc', sid, -1n), old.length);
  const { text } = await read(sid);
  for (let i = 0; i < old.length; i++) assert.ok(text.includes('old' + i));
  assert.ok(text.includes('fresh'));
});

if (pg) it('writes and prunes under NOBYPASSRLS and rolls back an invisible delete', async t => {
  const role = namespace + '_writer';
  const scoped = db.transaction.bind(db);
  const { readDocument } = await import('../crdt/access.js');
  const app = {} as FastifyInstance;
  await db.execute(sql.raw(`CREATE ROLE ${role} NOLOGIN NOSUPERUSER NOBYPASSRLS`));
  try {
    await db.execute(sql.raw(`GRANT USAGE ON SCHEMA ${namespace} TO ${role}`));
    await db.execute(sql.raw(`GRANT SELECT ON ALL TABLES IN SCHEMA ${namespace} TO ${role}`));
    await db.execute(sql.raw(`GRANT INSERT, UPDATE, DELETE ON section_crdt_states, section_crdt_updates TO ${role}`));
    t.mock.method(db, 'transaction', (run: (tx: typeof db) => Promise<unknown>) =>
      scoped(async (tx: typeof db) => {
        await tx.execute(sql.raw(`SET LOCAL ROLE ${role}`));
        const [who] = await tx.execute(sql`SELECT current_user AS name`);
        assert.equal(who.name, role);
        return run(tx);
      }));
    assert.equal(await readDocument(app, 'doc', 'outsider'), undefined);
    assert.equal((await readDocument(app, 'doc', 'viewer')).ownerId, 'owner');
    await persistCrdtUpdate('doc', 'rls', base, 'owner');
    assert.equal(await loadSectionState('doc', 'rls', { userId: 'outsider' }), null);
    await assert.rejects(persistCrdtUpdate('doc', 'rls', b, 'outsider'));
    const child = crdt_make_incremental_update(crdt_apply_update(base, a), ' child');
    await assert.rejects(persistCrdtUpdate('doc', 'rls', child, 'owner'), PendingCrdtUpdate);
    const result = await persistCrdtUpdate('doc', 'rls', a, 'owner');
    assert.equal(crdt_get_text(result.newState), 'original edit-A child');
    assert.equal(await compactSection('doc', 'rls'), 2);
    await seed('no-delete', [a]);
    await db.execute(sql.raw('DROP POLICY rls_section_crdt_updates_delete ON section_crdt_updates'));
    await assert.rejects(compactSection('doc', 'no-delete'), /prune expected 1 rows, deleted 0/);
    assert.deepEqual(await read('no-delete'), { text: 'original', clock: 1, pending: 1 });
    assert.deepEqual(await retained('no-delete'), [a]);
  } finally {
    await db.execute(sql.raw(`DROP OWNED BY ${role}`));
    await db.execute(sql.raw(`DROP ROLE ${role}`));
  }
});
