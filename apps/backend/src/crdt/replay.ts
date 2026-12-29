import { withRlsContext, type RlsContext } from '../db/rls.js';
import { setImmediate } from 'node:timers/promises';
import { and, eq, inArray, isNull, lt, ne, or, sql } from 'drizzle-orm';
import { db, dbDriver, schema } from '../db/index.js';
import { logger } from '../lib/logger.js';
import { crdtPendingTotal, crdtQuarantinedTotal } from '../middleware/metrics.js';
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

const QUARANTINED = 'quarantined';
const ARCHIVED = 'expired';
export const RETENTION_MS = 7 * 24 * 60 * 60 * 1000;

export function pastDeadline() {
  const cutoff = Date.now() - RETENTION_MS;
  return lt(schema.sectionCrdtUpdates.createdAt, dbDriver === 'postgres' ? new Date(cutoff) : cutoff);
}

export function replayable() {
  const { pendingHash } = schema.sectionCrdtUpdates;
  return or(isNull(pendingHash), ne(pendingHash, QUARANTINED));
}

export class InvalidCrdtUpdate extends Error {}

export function pendingRows(documentId: string, sectionId: string, tx = db, idsOnly = false) {
  const u = schema.sectionCrdtUpdates;
  return tx.select(idsOnly ? { id: u.id } : { id: u.id, updateBlob: u.updateBlob, pendingHash: u.pendingHash })
    .from(u).where(and(eq(u.documentId, documentId), eq(u.sectionId, sectionId), ne(u.pendingHash, QUARANTINED), ne(u.pendingHash, ARCHIVED)))
    .orderBy(u.seq, u.id);
}

/** Only isolate an individual bad input. Base, storage and export errors must still abort. */
export async function replayUpdates(
  documentId: string, sectionId: string, base: Buffer, rows: UpdateRow[], actor: RlsContext, incoming?: UpdateRow,
) {
  let state = base;
  const applied: UpdateRow[] = [];
  const invalid: UpdateRow[] = [];
  // A new writer cannot displace an older edit by reusing its operation IDs.
  let remaining = incoming ? [...rows, incoming] : rows;
  while (remaining.length) {
    const pending: UpdateRow[] = [];
    for (let i = 0; i < remaining.length;) {
      if (i || remaining !== rows) await setImmediate();
      const batch: UpdateRow[] = [];
      let size = 0;
      do {
        const row = remaining[i++];
        batch.push(row);
        size += row.updateBlob.length;
      } while (i < remaining.length && batch.length < 32 && size < 512 * 1024);

      if (batch.length > 1) {
        try {
          state = crdt_merge_updates(batch.map(row => row.updateBlob), state);
          applied.push(...batch);
          continue;
        } catch {
          // An aggregate error cannot identify the bad row. Retry each input below.
        }
      }
      for (const row of batch) {
        if (batch.length > 1) await setImmediate();
        try {
          if (!row.updateBlob.length) throw new InvalidCrdtUpdate('Invalid Loro update: empty');
          state = crdt_apply_update(state, row.updateBlob);
          applied.push(row);
        } catch (err) {
          if (missingDependencies(err)) {
            pending.push(row);
            continue;
          }
          const message = err instanceof Error ? err.message : String(err);
          if (!message.startsWith('Invalid Loro update:')) throw err;
          if (row === incoming || (incoming && applied.includes(incoming) &&
            message === 'Invalid Loro update: conflicting peer history')) {
            throw new InvalidCrdtUpdate(message);
          }
          invalid.push(row);
        }
      }
    }
    if (pending.length === remaining.length) break;
    remaining = pending;
  }

  if (invalid.length) {
    const u = schema.sectionCrdtUpdates;
    const marked = await withRlsContext(db, actor, async (tx: typeof db) => tx.update(u).set({ pendingHash: QUARANTINED }).where(and(
      eq(u.documentId, documentId), eq(u.sectionId, sectionId), replayable(), inArray(u.id, invalid.map(r => r.id)),
    )).returning({ id: u.id }));
    if (marked.length) {
      crdtQuarantinedTotal.inc(marked.length);
      logger.error({ documentId, sectionId, count: marked.length, firstId: marked[0].id }, 'Quarantined CRDT update rows');
    }
  }
  // Only the hot retry window expires. Cold rows keep their original IDs and
  // bytes, and are replayed at compaction even inside the recent-row window.
  const unresolved = remaining.filter(row => row !== incoming);
  if (unresolved.length) {
    const u = schema.sectionCrdtUpdates;
    const archived = await withRlsContext(db, actor, async (tx: typeof db) => tx.update(u).set({ pendingHash: ARCHIVED }).where(and(
      eq(u.documentId, documentId), eq(u.sectionId, sectionId), pastDeadline(),
      ne(u.pendingHash, QUARANTINED), ne(u.pendingHash, ARCHIVED), inArray(u.id, unresolved.map(r => r.id)),
    )).returning({ id: u.id }));
    if (archived.length) {
      logger.warn({ documentId, sectionId, count: archived.length, firstId: archived[0].id },
        'CRDT active retry window expired, retaining updates for compaction');
    }
  }
  return { state, applied, pending: remaining };
}

// Both statements must run after checkStored inside the same transaction. Even
// a legacy replica with BYPASSRLS hits the deletion trigger without this mark.
export function verifiedPrune(tx: typeof db, documentId: string, sectionId: string, ids: string[]) {
  const u = schema.sectionCrdtUpdates;
  const selected = and(eq(u.documentId, documentId), eq(u.sectionId, sectionId), inArray(u.id, ids));
  return {
    mark: tx.update(u).set({ pendingHash: 'verified-prune' }).where(and(selected, replayable())),
    remove: tx.delete(u).where(and(selected, eq(u.pendingHash, 'verified-prune'))),
    check(count: number) {
      if (count !== ids.length) throw new Error(`CRDT prune expected ${ids.length} rows, deleted ${count}`);
      return count;
    },
  };
}
