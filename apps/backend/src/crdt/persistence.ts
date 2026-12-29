import { withRlsContext, type RlsContext } from '../db/rls.js';
import { and, eq, sql } from 'drizzle-orm';
import { hashBlob } from 'llmtxt';
import { db, dbDriver, schema } from '../db/index.js';
import { crdt_new_doc } from './primitives.js';
import { checkStored, pendingRows, replayUpdates, reportPending, sectionLock, verifiedPrune, type UpdateRow } from './replay.js';

const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = schema;

export const MAX_PENDING_ROWS = 8;
const MAX_PENDING_BYTES = 512 * 1024;

export interface PersistResult {
  seq: bigint;
  newState: Buffer;
}

/** A retained update is acknowledged only after commit. A refused update is never inserted. */
export class PendingCrdtUpdate extends Error {
  constructor(readonly state: Buffer, readonly stored: boolean) {
    super(stored ? 'CRDT update retained pending missing dependencies' : 'CRDT pending limit reached');
  }

  get status() {
    return { status: this.stored ? 'pending_dependencies' : 'pending_limit', stored: this.stored, applied: false };
  }
}

/**
 * Retry only unverified history, regardless of which transport or client sent the dependency.
 * Prepare outside the lock, then recheck the snapshot and immutable row IDs under the lock.
 * A concurrent write or compaction invalidates the plan, never the original bytes.
 */
export async function persistCrdtUpdate(
  documentId: string, sectionId: string, updateBlob: Buffer, clientId: string,
): Promise<PersistResult> {
  if (!updateBlob.length) throw new Error('Empty CRDT update');
  const actor = { userId: clientId };
  const key = { documentId, sectionId };
  const section = and(eq(states.documentId, documentId), eq(states.sectionId, sectionId));
  const log = and(eq(updates.documentId, documentId), eq(updates.sectionId, sectionId));

  for (let attempt = 0; attempt < 8; attempt++) {
    const base = (await loadSectionState(documentId, sectionId, actor))?.crdtState;
    const retained: UpdateRow[] = await withRlsContext(db, actor, async (tx: typeof db) => pendingRows(documentId, sectionId, tx));
    const incoming: UpdateRow = { id: crypto.randomUUID(), updateBlob, pendingHash: null };
    const { state, applied } = await replayUpdates(documentId, sectionId, base ?? Buffer.alloc(0), retained, actor, incoming);
    const newState = state.length ? state : crdt_new_doc();
    const deferred = !applied.includes(incoming);
    const verified = applied.filter(row => row !== incoming).map(row => row.id);

    let refusal: PendingCrdtUpdate | undefined;
    if (deferred) {
      incoming.pendingHash = hashBlob(updateBlob);
      const pending = retained.filter(row => !applied.includes(row));
      const duplicate = pending.some(row =>
        (row.pendingHash || hashBlob(row.updateBlob)) === incoming.pendingHash && updateBlob.equals(row.updateBlob));
      const bytes = pending.reduce((n, row) => n + row.updateBlob.length, updateBlob.length);
      if (duplicate || pending.length >= MAX_PENDING_ROWS || bytes > MAX_PENDING_BYTES) {
        refusal = new PendingCrdtUpdate(base ?? crdt_new_doc(), duplicate);
      }
    }

    const read = (tx: typeof db) => tx.select({ crdtState: states.crdtState, clock: states.clock })
      .from(states).where(section);
    const next = (tx: typeof db) => tx.select({ seq: sql`coalesce(max(${updates.seq}), 0) + 1` })
      .from(updates).where(log);
    const unchanged = (current: Buffer | undefined, ids: { id: string }[]) =>
      (base ? current && base.equals(current) : !current) &&
      ids.length === retained.length && ids.every((row, i) => row.id === retained[i].id);
    const insert = (tx: typeof db, seq: number | bigint) => tx.insert(updates)
      .values({ ...key, ...incoming, clientId, seq }).returning({ id: updates.id });
    const save = (tx: typeof db, clock: number) => {
      const value = {
        crdtState: newState, clock: Math.max(0, clock - verified.length) + 1,
        updatedAt: dbDriver === 'postgres' ? new Date() : Date.now(),
      };
      return tx.insert(states).values({ ...key, ...value })
        .onConflictDoUpdate({ target: [states.documentId, states.sectionId], set: value })
        .returning({ crdtState: states.crdtState });
    };
    const prune = (tx: typeof db) => verifiedPrune(tx, documentId, sectionId, verified);

    const seq = dbDriver === 'postgres'
      ? await withRlsContext(db, actor, async (tx: typeof db) => {
          await tx.execute(sectionLock(documentId, sectionId));
          const [current] = await read(tx);
          if (!unchanged(current?.crdtState, await pendingRows(documentId, sectionId, tx, true))) return;
          if (refusal) throw refusal;
          const [row] = await next(tx);
          const seq = BigInt(row.seq);
          const [inserted] = await insert(tx, seq);
          if (inserted?.id !== incoming.id) throw new Error('Failed to store CRDT update');
          const [stored] = await save(tx, current?.clock ?? 0);
          checkStored(stored, newState);
          if (verified.length) {
            const { mark, remove, check } = prune(tx);
            await mark;
            check((await remove.returning({ id: updates.id })).length);
          }
          return seq;
        })
      : db.transaction((tx: typeof db) => {
          const current = read(tx).get();
          if (!unchanged(current?.crdtState, pendingRows(documentId, sectionId, tx, true).all())) return;
          if (refusal) throw refusal;
          const { seq } = next(tx).get();
          if (insert(tx, seq).get()?.id !== incoming.id) throw new Error('Failed to store CRDT update');
          checkStored(save(tx, current?.clock ?? 0).get(), newState);
          if (verified.length) {
            const { mark, remove, check } = prune(tx);
            mark.run();
            check(remove.run().changes);
          }
          return BigInt(seq);
        }, { behavior: 'immediate' });

    if (seq === undefined) continue;
    if (deferred) {
      reportPending(documentId, sectionId, 1);
      throw new PendingCrdtUpdate(newState, true);
    }
    return { seq, newState };
  }
  throw new Error('CRDT write contention, retry the original update');
}

// ── Load current state ────────────────────────────────────────────────────────

/**
 * Load the consolidated CRDT state for a (documentId, sectionId) pair.
 * Returns null if no state exists yet (section not yet initialized).
 */
export async function loadSectionState(
  documentId: string,
  sectionId: string,
  actor: RlsContext = { userId: '' },
): Promise<{ crdtState: Buffer; clock: number; updatedAt: Date | null } | null> {
  const states = schema.sectionCrdtStates;
  const [row] = await withRlsContext(db, actor, async (tx: typeof db) => tx.select({
    crdtState: states.crdtState, clock: states.clock, updatedAt: states.updatedAt,
  }).from(states)
    .where(and(eq(states.documentId, documentId), eq(states.sectionId, sectionId))).limit(1));
  if (!row) return null;
  return {
    crdtState: Buffer.from(row.crdtState), clock: row.clock,
    updatedAt: row.updatedAt == null ? null : new Date(row.updatedAt),
  };
}
