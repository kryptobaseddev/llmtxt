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

import { and, eq, inArray, lt, sql } from 'drizzle-orm';
import { db, dbDriver, pgSchema, sqliteSchema } from '../db/index.js';
import { replayUpdates } from './replay.js';

/** FNV-1a derived advisory lock id — mirrors the one in persistence.ts */
function lockId(documentId: string, sectionId: string): bigint {
  const key = `crdt:${documentId}:${sectionId}`;
  let h = 0xcbf29ce484222325n;
  const FNV_PRIME = 0x00000100000001b3n;
  for (let i = 0; i < key.length; i++) {
    h ^= BigInt(key.charCodeAt(i));
    h = BigInt.asIntN(64, h * FNV_PRIME);
  }
  return BigInt.asIntN(64, h);
}

export const CRDT_COMPACT_THRESHOLD = parseInt(process.env.CRDT_COMPACT_THRESHOLD ?? '100', 10);
export const CRDT_COMPACT_IDLE_MS = parseInt(process.env.CRDT_COMPACT_IDLE_MS ?? '30000', 10);

type UpdateRow = { id: string; updateBlob: Buffer };

function checkStored(row: { crdtState: Buffer } | undefined, merged: Buffer): void {
  if (!row || !merged.equals(row.crdtState)) {
    throw new Error('Failed to store verified CRDT snapshot');
  }
}

/** Compact the section atomically, optionally retaining rows from beforeSeq onwards. */
export async function compactSection(
  documentId: string, sectionId: string, beforeSeq?: bigint,
): Promise<number> {
  if (dbDriver !== 'postgres') {
    return compactSectionSqlite(documentId, sectionId, beforeSeq);
  }

  const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = pgSchema;
  return db.transaction(async (tx: typeof db) => {
    // Serialize with persistCrdtUpdatePg for this section.
    await tx.execute(sql`SELECT pg_advisory_xact_lock(${lockId(documentId, sectionId)})`);

    const section = and(eq(states.documentId, documentId), eq(states.sectionId, sectionId));
    const [state] = await tx.select({ crdtState: states.crdtState }).from(states).where(section);
    if (!state) return 0;

    const rows: UpdateRow[] = await tx.select({ id: updates.id, updateBlob: updates.updateBlob })
      .from(updates)
      .where(and(
        eq(updates.documentId, documentId),
        eq(updates.sectionId, sectionId),
        beforeSeq === undefined ? undefined : lt(updates.seq, beforeSeq),
      ))
      .orderBy(updates.seq);

    if (!rows.length) {
      if (beforeSeq === undefined) {
        await tx.update(states).set({ clock: 0, updatedAt: new Date() }).where(section);
      }
      return 0;
    }

    const { state: merged, applied } = replayUpdates(documentId, sectionId, state.crdtState, rows);
    if (!applied.length) return 0;
    const clock = beforeSeq === undefined ? rows.length - applied.length : undefined;
    const [stored] = await tx.update(states)
      .set({ crdtState: merged, clock, updatedAt: new Date() })
      .where(section)
      .returning({ crdtState: states.crdtState });
    checkStored(stored, merged);

    const deleted = await tx.delete(updates)
      .where(inArray(updates.id, applied.map((row) => row.id)))
      .returning({ id: updates.id });
    return deleted.length;
  });
}

function compactSectionSqlite(documentId: string, sectionId: string, beforeSeq?: bigint): number {
  const { sectionCrdtStates: states, sectionCrdtUpdates: updates } = sqliteSchema;
  // node:sqlite commits as soon as the synchronous transaction callback returns.
  return db.transaction((tx: typeof db) => {
    const section = and(eq(states.documentId, documentId), eq(states.sectionId, sectionId));
    const state = tx.select({ crdtState: states.crdtState }).from(states).where(section).get();
    if (!state) return 0;

    const rows: UpdateRow[] = tx.select({ id: updates.id, updateBlob: updates.updateBlob })
      .from(updates)
      .where(and(
        eq(updates.documentId, documentId),
        eq(updates.sectionId, sectionId),
        beforeSeq === undefined ? undefined : lt(updates.seq, Number(beforeSeq)),
      ))
      .orderBy(updates.seq).all();
    if (!rows.length) return 0;

    const { state: merged, applied } = replayUpdates(documentId, sectionId, state.crdtState, rows);
    if (!applied.length) return 0;
    const clock = beforeSeq === undefined ? rows.length - applied.length : undefined;
    const stored = tx.update(states)
      .set({ crdtState: merged, clock, updatedAt: Date.now() })
      .where(section)
      .returning({ crdtState: states.crdtState }).get();
    checkStored(stored, merged);

    return tx.delete(updates).where(inArray(updates.id, applied.map((row) => row.id))).run().changes;
  }, { behavior: 'immediate' });
}
