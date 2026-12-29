import { setImmediate } from 'node:timers/promises';
import { and, eq, isNotNull, sql } from 'drizzle-orm';
import { db, schema } from '../db/index.js';
import { logger } from '../lib/logger.js';
import { crdtPendingTotal } from '../middleware/metrics.js';
import { crdt_apply_update, crdt_merge_updates } from './primitives.js';

export function sectionLock(documentId: string, sectionId: string) {
  const key = `crdt:${documentId}:${sectionId}`;
  let h = 0xcbf29ce484222325n;
  for (let i = 0; i < key.length; i++) {
    h ^= BigInt(key.charCodeAt(i));
    h = BigInt.asIntN(64, h * 0x00000100000001b3n);
  }
  return sql`SELECT pg_advisory_xact_lock(${h})`;
}

export function checkStored(row: { crdtState: Buffer } | undefined, merged: Buffer): void {
  if (!row || !merged.equals(row.crdtState)) {
    throw new Error('Failed to store verified CRDT snapshot');
  }
}

// wasm-bindgen throws a string. The SDK's compatibility check throws an Error.
function missingDependencies(error: unknown): boolean {
  return (error instanceof Error ? error.message : error) ===
    'Incomplete Loro merge: missing base or pending updates';
}

export function reportPending(documentId: string, sectionId: string, count: number): void {
  crdtPendingTotal.inc(count);
  logger.warn({ documentId, sectionId, count }, 'Retaining CRDT updates awaiting missing dependencies');
}

export interface UpdateRow {
  id: string;
  updateBlob: Buffer;
  pendingHash: string | null;
}

export function pendingRows(documentId: string, sectionId: string, tx = db, idsOnly = false) {
  const u = schema.sectionCrdtUpdates;
  return tx.select(idsOnly ? { id: u.id } : { id: u.id, updateBlob: u.updateBlob, pendingHash: u.pendingHash })
    .from(u).where(and(eq(u.documentId, documentId), eq(u.sectionId, sectionId), isNotNull(u.pendingHash)))
    .orderBy(u.seq, u.id);
}

/** Check coverage before pruning. Yield between WASM calls on the partial recovery path. */
export async function replayUpdates<T extends { updateBlob: Buffer }>(
  base: Buffer, rows: T[],
): Promise<{ state: Buffer; applied: T[] }> {
  let state = base;
  const applied: T[] = [];
  let remaining = rows;
  while (remaining.length) {
    const pending: T[] = [];
    // Bound each packed merge even when replaying a large pre-migration log.
    for (let i = 0; i < remaining.length;) {
      if (i || remaining !== rows) await setImmediate();
      const batch: T[] = [];
      let size = 0;
      do {
        const row = remaining[i++];
        batch.push(row);
        size += row.updateBlob.length;
      } while (i < remaining.length && batch.length < 32 && size < 512 * 1024);

      try {
        state = batch.length === 1
          ? crdt_apply_update(state, batch[0].updateBlob)
          : crdt_merge_updates(batch.map(row => row.updateBlob), state);
        applied.push(...batch);
        continue;
      } catch (err) {
        if (!missingDependencies(err)) throw err;
      }
      if (batch.length === 1) {
        pending.push(batch[0]);
        continue;
      }
      for (const row of batch) {
        await setImmediate();
        try {
          state = crdt_apply_update(state, row.updateBlob);
          applied.push(row);
        } catch (err) {
          if (!missingDependencies(err)) throw err;
          pending.push(row);
        }
      }
    }
    if (pending.length === remaining.length) break;
    remaining = pending;
  }
  return { state, applied };
}
