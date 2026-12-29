/**
 * CRDT persistence helper — write-before-broadcast with advisory locking.
 *
 * Implements T203: Every incoming CRDT update is persisted to
 * section_crdt_updates AND section_crdt_states before the update is
 * broadcast. The seq number is assigned atomically via a Postgres advisory
 * lock (pg_advisory_xact_lock) inside a single transaction.
 *
 * Invariants:
 * - Broadcast NEVER happens before the DB write confirms.
 * - seq is monotonically increasing per (document_id, section_id).
 * - Applying the same update twice is idempotent (Loro guarantee).
 * - If the DB write fails, the caller must close the WS with code 4500.
 *
 * SQLite serializes writers and compaction via synchronous BEGIN IMMEDIATE.
 * A missing dependency defers application, never persistence of the original update.
 */

import { db, dbDriver, pgSchema, schema, sqliteSchema } from '../db/index.js';
import { sql, eq, and } from 'drizzle-orm';
import { crdt_apply_update, crdt_new_doc } from './primitives.js';
import { missingDependencies, reportPending } from './replay.js';

// ── Lock helpers ─────────────────────────────────────────────────────────────

/**
 * Derive a stable 64-bit lock id from (documentId, sectionId).
 * Uses a FNV-1a-like fold into a BigInt so it fits in a signed int8.
 */
function lockId(documentId: string, sectionId: string): bigint {
  const key = `crdt:${documentId}:${sectionId}`;
  let h = 0xcbf29ce484222325n;
  const FNV_PRIME = 0x00000100000001b3n;
  for (let i = 0; i < key.length; i++) {
    h ^= BigInt(key.charCodeAt(i));
    h = BigInt.asIntN(64, h * FNV_PRIME);
  }
  // pg_advisory_xact_lock takes a signed int8 — clamp to that range
  return BigInt.asIntN(64, h);
}

// ── Result types ─────────────────────────────────────────────────────────────

export interface PersistResult {
  seq: bigint;
  newState: Buffer;
}

// Thrown only after the transaction commits the original bytes for later replay.
export class PendingCrdtUpdate extends Error {
  constructor(readonly state: Buffer) {
    super('CRDT update retained pending missing dependencies');
  }
}

function applyOrDefer(current: Buffer, update: Buffer) {
  try {
    return { newState: crdt_apply_update(current, update), pending: false };
  } catch (err) {
    if (!missingDependencies(err)) throw err;
    return { newState: current.length ? current : crdt_new_doc(), pending: true };
  }
}

// ── Core: persist a single CRDT update ──────────────────────────────────────

/**
 * Persist a CRDT update to section_crdt_updates and update section_crdt_states.
 *
 * Steps (all within one transaction):
 *  1. Acquire pg_advisory_xact_lock on the (docId, secId) pair.
 *  2. SELECT MAX(seq)+1 as next seq; default to 1 if no rows.
 *  3. Load current state from section_crdt_states (or empty for new section).
 *  4. Apply the update to derive new state.
 *  5. INSERT into section_crdt_updates (seq, updateBlob, clientId).
 *  6. UPSERT section_crdt_states with the new state.
 *
 * @param documentId - document slug (FK references documents.slug)
 * @param sectionId  - section identifier
 * @param updateBlob - raw Loro update bytes from the client
 * @param clientId   - agent/user ID that produced this update
 * @returns { seq, newState } on success; throws on failure
 */
export async function persistCrdtUpdate(
  documentId: string,
  sectionId: string,
  updateBlob: Buffer,
  clientId: string,
): Promise<PersistResult> {
  const persist = dbDriver === 'postgres' ? persistCrdtUpdatePg : persistCrdtUpdateSqlite;
  const { seq, newState, pending } = await persist(documentId, sectionId, updateBlob, clientId);
  if (pending) {
    reportPending(documentId, sectionId, 1);
    throw new PendingCrdtUpdate(newState);
  }
  return { seq, newState };
}

// ── Postgres path ─────────────────────────────────────────────────────────────

async function persistCrdtUpdatePg(
  documentId: string,
  sectionId: string,
  updateBlob: Buffer,
  clientId: string,
): Promise<PersistResult & { pending: boolean }> {
  const lid = lockId(documentId, sectionId);

  // We need raw postgres to run the transaction with advisory lock.
  // drizzle's db.transaction() wraps in BEGIN/COMMIT — advisory xact lock
  // is released automatically at COMMIT.
  const result = await db.transaction(async (tx: typeof db) => {
    // 1. Advisory transaction lock — serialises concurrent writers for this section
    await tx.execute(sql`SELECT pg_advisory_xact_lock(${lid})`);

    // 2. Compute next seq
    const seqResult = await tx.execute(sql`
      SELECT COALESCE(MAX(seq), 0) + 1 AS next_seq
      FROM section_crdt_updates
      WHERE document_id = ${documentId} AND section_id = ${sectionId}
    `);
    // postgres-js / Drizzle execute() returns the rows directly as an array (not seqResult.rows).
    const seqRows = seqResult as unknown as Array<{ next_seq: string | number }>;
    const nextSeq = BigInt(seqRows[0].next_seq);

    // 3. Load current state
    const stateRows = await tx
      .select({ crdtState: pgSchema.sectionCrdtStates.crdtState, clock: pgSchema.sectionCrdtStates.clock })
      .from(pgSchema.sectionCrdtStates)
      .where(
        and(
          eq(pgSchema.sectionCrdtStates.documentId, documentId),
          eq(pgSchema.sectionCrdtStates.sectionId, sectionId),
        ),
      )
      .limit(1);

    const currentState: Buffer = stateRows.length > 0 ? stateRows[0].crdtState : Buffer.alloc(0);
    const currentClock: number = stateRows.length > 0 ? stateRows[0].clock : 0;

    // 4. Derive new state
    const { newState, pending } = applyOrDefer(currentState, updateBlob);

    // 5. INSERT into section_crdt_updates
    await tx.insert(pgSchema.sectionCrdtUpdates).values({
      documentId,
      sectionId,
      updateBlob,
      clientId,
      seq: nextSeq,
    });

    // 6. UPSERT section_crdt_states
    await tx
      .insert(pgSchema.sectionCrdtStates)
      .values({
        documentId,
        sectionId,
        clock: currentClock + 1,
        crdtState: newState,
        updatedAt: new Date(),
      })
      .onConflictDoUpdate({
        target: [pgSchema.sectionCrdtStates.documentId, pgSchema.sectionCrdtStates.sectionId],
        set: {
          crdtState: newState,
          clock: currentClock + 1,
          updatedAt: new Date(),
        },
      });

    return { seq: nextSeq, newState, pending };
  });

  return result;
}

// ── SQLite path (single-writer, no advisory locks needed) ────────────────────

async function persistCrdtUpdateSqlite(
  documentId: string,
  sectionId: string,
  updateBlob: Buffer,
  clientId: string,
): Promise<PersistResult & { pending: boolean }> {
  const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = sqliteSchema;
  return db.transaction((tx: typeof db) => {
    const current = tx.select({ crdtState: states.crdtState, clock: states.clock })
      .from(states)
      .where(and(eq(states.documentId, documentId), eq(states.sectionId, sectionId))).get();
    const { seq } = tx.select({ seq: sql<number>`coalesce(max(${updates.seq}), 0) + 1` })
      .from(updates)
      .where(and(eq(updates.documentId, documentId), eq(updates.sectionId, sectionId))).get();
    const { newState, pending } = applyOrDefer(current?.crdtState ?? Buffer.alloc(0), updateBlob);

    const now = Date.now();
    tx.insert(updates).values({
      id: crypto.randomUUID(), documentId, sectionId, updateBlob, clientId, seq, createdAt: now,
    }).run();

    const state = { crdtState: newState, clock: (current?.clock ?? 0) + 1, updatedAt: now };
    tx.insert(states).values({ documentId, sectionId, ...state })
      .onConflictDoUpdate({ target: [states.documentId, states.sectionId], set: state }).run();
    return { seq: BigInt(seq), newState, pending };
  }, { behavior: 'immediate' });
}

// ── Load current state ────────────────────────────────────────────────────────

/**
 * Load the consolidated CRDT state for a (documentId, sectionId) pair.
 * Returns null if no state exists yet (section not yet initialized).
 */
export async function loadSectionState(
  documentId: string,
  sectionId: string,
): Promise<{ crdtState: Buffer; clock: number; updatedAt: Date | null } | null> {
  const states = schema.sectionCrdtStates;
  const [row] = await db.select({
    crdtState: states.crdtState, clock: states.clock, updatedAt: states.updatedAt,
  }).from(states)
    .where(and(eq(states.documentId, documentId), eq(states.sectionId, sectionId))).limit(1);
  if (!row) return null;
  return {
    crdtState: Buffer.from(row.crdtState), clock: row.clock,
    updatedAt: row.updatedAt == null ? null : new Date(row.updatedAt),
  };
}

/**
 * Load all pending CRDT update blobs for a (documentId, sectionId) pair,
 * ordered by seq ascending.
 */
export async function loadPendingUpdates(
  documentId: string,
  sectionId: string,
): Promise<Buffer[]> {
  const updates = schema.sectionCrdtUpdates;
  const rows = await db.select({ updateBlob: updates.updateBlob }).from(updates)
    .where(and(eq(updates.documentId, documentId), eq(updates.sectionId, sectionId)))
    .orderBy(updates.seq);
  return rows.map((row: { updateBlob: Buffer }) => Buffer.from(row.updateBlob));
}
