import { logger } from '../lib/logger.js';
import { crdtPendingTotal } from '../middleware/metrics.js';
import { crdt_apply_update, crdt_merge_updates } from './primitives.js';

// wasm-bindgen throws a string. The SDK's compatibility check throws an Error.
export function missingDependencies(error: unknown): boolean {
  return (error instanceof Error ? error.message : error) ===
    'Incomplete Loro merge: missing base or pending updates';
}

export function reportPending(documentId: string, sectionId: string, count: number): void {
  crdtPendingTotal.inc(count);
  logger.warn({ documentId, sectionId, count }, 'Retaining CRDT updates awaiting missing dependencies');
}

/** Replay the log without ever acknowledging a row omitted by the exported snapshot. */
export function replayUpdates<T extends { updateBlob: Buffer }>(
  documentId: string, sectionId: string, base: Buffer, rows: T[],
): { state: Buffer; applied: T[] } {
  if (!rows.length) return { state: base, applied: [] };
  try {
    // One checked merge normally suffices, even if dependencies arrive out of order.
    return { state: crdt_merge_updates(rows.map(row => row.updateBlob), base), applied: rows };
  } catch (err) {
    if (!missingDependencies(err)) throw err;
  }

  let state = base;
  const applied: T[] = [];
  let remaining = rows;
  while (remaining.length) {
    const pending: T[] = [];
    for (const row of remaining) {
      try {
        state = crdt_apply_update(state, row.updateBlob);
        applied.push(row);
      } catch (err) {
        if (!missingDependencies(err)) throw err;
        pending.push(row);
      }
    }
    if (pending.length === remaining.length) {
      reportPending(documentId, sectionId, pending.length);
      break;
    }
    remaining = pending;
  }
  return { state, applied };
}
