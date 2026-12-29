/**
 * CRDT section compaction — T204.
 *
 * Merges all pending section_crdt_updates into section_crdt_states,
 * deletes verified rows, and resets clock to 0 on full compaction.
 * The periodic GC keeps a recent window and preserves the clock.
 *
 * Triggers:
 *  - On WS close, if clock >= CRDT_COMPACT_THRESHOLD (wired in ws-crdt.ts)
 *  - Periodic GC job (crdt-compaction.ts) handles the "idle" threshold
 *
 * Environment overrides:
 *  - CRDT_COMPACT_THRESHOLD (default 100)
 *  - CRDT_COMPACT_IDLE_MS   (default 30000) — used by the periodic job
 */

import { withRlsContext } from '../db/rls.js';
import { and, eq, isNotNull, lt, or } from 'drizzle-orm';
import { db, dbDriver, schema } from '../db/index.js';
import { loadSectionState } from './persistence.js';
import { checkStored, pastDeadline, replayable, replayUpdates, reportPending, sectionLock, verifiedPrune, type UpdateRow } from './replay.js';

// Trusted maintenance only. Never use this context for client reads or writes.
export const maintenance = { userId: '', isAdmin: true } as const;

export const CRDT_COMPACT_THRESHOLD = parseInt(process.env.CRDT_COMPACT_THRESHOLD ?? '100', 10);
export const CRDT_COMPACT_IDLE_MS = parseInt(process.env.CRDT_COMPACT_IDLE_MS ?? '30000', 10);

/** Verify outside the lock. Commit only if the base still matches, pruning exactly the checked IDs. */
export async function compactSection(
  documentId: string, sectionId: string, beforeSeq?: bigint,
): Promise<number> {
  const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = schema;
  const section = and(eq(states.documentId, documentId), eq(states.sectionId, sectionId));
  const log = and(eq(updates.documentId, documentId), eq(updates.sectionId, sectionId));
  const current = await loadSectionState(documentId, sectionId, maintenance);
  if (!current) return 0;

  const rows: UpdateRow[] = await withRlsContext(db, maintenance, async (tx: typeof db) => tx.select().from(updates).where(and(log, replayable(),
    beforeSeq === undefined ? undefined : or(
      lt(updates.seq, dbDriver === 'postgres' ? beforeSeq : Number(beforeSeq)),
      and(isNotNull(updates.pendingHash), pastDeadline()),
    ),
  )).orderBy(updates.seq));
  const { state, applied, pending } = await replayUpdates(documentId, sectionId, current.crdtState, rows, maintenance);
  if (pending.length) reportPending(documentId, sectionId, pending.length);
  if (!applied.length) return 0;

  // A racing writer wins. A later GC pass can retry safely against its newer state.
  const save = (tx: typeof db) => tx.update(states).set({
    crdtState: state,
    clock: beforeSeq === undefined ? pending.length : undefined,
    updatedAt: dbDriver === 'postgres' ? new Date() : Date.now(),
  }).where(section)
    .returning({ crdtState: states.crdtState });
  const prune = (tx: typeof db) => verifiedPrune(tx, documentId, sectionId, applied.map(row => row.id));
  const read = (tx: typeof db) => tx.select({ crdtState: states.crdtState, clock: states.clock })
    .from(states).where(section);
  const unchanged = (row: { crdtState: Buffer; clock: number } | undefined) =>
    row?.clock === current.clock && current.crdtState.equals(row.crdtState);

  if (dbDriver === 'postgres') {
    return withRlsContext(db, maintenance, async (tx: typeof db) => {
      await tx.execute(sectionLock(documentId, sectionId));
      const [row] = await read(tx);
      if (!unchanged(row)) return 0;
      const [stored] = await save(tx);
      checkStored(stored, state);
      const { mark, remove, check } = prune(tx);
      await mark;
      return check((await remove.returning({ id: updates.id })).length);
    });
  }
  return db.transaction((tx: typeof db) => {
    if (!unchanged(read(tx).get())) return 0;
    checkStored(save(tx).get(), state);
    const { mark, remove, check } = prune(tx);
    mark.run();
    return check(remove.run().changes);
  }, { behavior: 'immediate' });
}
