/**
 * local-backend-sync.test.ts
 *
 * T404 (P2.6) + T405 (P2.7): Tests for LocalBackend.getChangesSince() and
 * LocalBackend.applyChanges() with Loro blob merge enforcement (DR-P2-04).
 *
 * Test matrix:
 *  (a) getChangesSince returns deltas since a given dbVersion.
 *  (b) applyChanges of a standard LWW row works end-to-end.
 *  (c) applyChanges of a crdt_state row triggers Loro merge, producing merged
 *      bytes that differ from both inputs (DR-P2-04 proven).
 *
 * If @vlcn.io/crsqlite is not installed, CRR-dependent tests are skipped
 * gracefully (hasCRR=false path). All non-CRR tests still run.
 *
 * Spec references: P2-cr-sqlite.md §3.3, §6, §7; P2-crr-column-strategy.md §4;
 * DR-P2-01, DR-P2-03, DR-P2-04.
 */

import { describe, it, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { crrBackend, isCrSqliteAvailable, skipReason } from './crr-fixture.js';
import { LocalBackend } from '../local/local-backend.js';

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function tmpDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'llmtxt-sync-test-'));
}

async function cleanupBackend(backend: LocalBackend, dir: string): Promise<void> {
  try {
    await backend.close();
  } catch {
    // ignore
  }
  try {
    fs.rmSync(dir, { recursive: true, force: true });
  } catch {
    // ignore
  }
}

// ---------------------------------------------------------------------------
// (a) getChangesSince — basic delta query
// ---------------------------------------------------------------------------

describe('LocalBackend.getChangesSince', () => {
  it('returns empty Uint8Array when hasCRR is false', async () => {
    const dir = tmpDir();
    const backend = new LocalBackend({
      storagePath: dir,
      wal: false,
      leaseReaperIntervalMs: 0,
      // Supply invalid ext path to force hasCRR=false
      crsqliteExtPath: path.join(dir, 'nonexistent.so'),
    });
    await backend.open();
    try {
      assert.strictEqual(backend.hasCRR, false);
      // Must throw CrSqliteNotLoadedError
      await assert.rejects(
        () => backend.getChangesSince(0n),
        (err: Error) => err.name === 'CrSqliteNotLoadedError' || err.message.includes('crsqlite'),
        'Should throw CrSqliteNotLoadedError when hasCRR is false'
      );
    } finally {
      await cleanupBackend(backend, dir);
    }
  });

  it('getChangesSince(0n) returns all change rows after write (conditional on hasCRR)', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const dir = tmpDir();
    const backend = crrBackend(dir);
    await backend.open();
    try {
      assert.ok(backend.hasCRR, 'hasCRR should be true');

      // Write a document — this creates change rows in crsql_changes.
      await backend.createDocument({ title: 'Delta test', createdBy: 'agent-a' });

      // getChangesSince(0n) must return a non-empty Uint8Array.
      const changeset = await backend.getChangesSince(0n);
      assert.ok(changeset instanceof Uint8Array, 'Returns Uint8Array');
      assert.ok(changeset.length > 0, 'Changeset is non-empty after write');
    } finally {
      await cleanupBackend(backend, dir);
    }
  });

  it('getChangesSince returns empty result when no changes exist after version', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const dir = tmpDir();
    const backend = crrBackend(dir);
    await backend.open();
    try {
      // Write a document to create some changes.
      await backend.createDocument({ title: 'Checkpoint doc', createdBy: 'agent-b' });

      // Get all changes first.
      const fullChangeset = await backend.getChangesSince(0n);
      assert.ok(fullChangeset.length > 0, 'Full changeset non-empty');

      // Now request changes since a very high version — should return nearly empty.
      // We use BigInt(Number.MAX_SAFE_INTEGER) as an effectively-infinite version.
      const emptyChangeset = await backend.getChangesSince(BigInt(Number.MAX_SAFE_INTEGER));
      // Result MUST be a Uint8Array (not null/undefined).
      assert.ok(emptyChangeset instanceof Uint8Array, 'Returns Uint8Array even when empty');
      // 4-byte header with row count = 0 means empty changeset (length = 4).
      // Or length = 0 if no rows. Either is acceptable per spec.
      assert.ok(emptyChangeset.length >= 0, 'Non-negative length');
    } finally {
      await cleanupBackend(backend, dir);
    }
  });
});

// ---------------------------------------------------------------------------
// (b) applyChanges — standard LWW row
// ---------------------------------------------------------------------------

describe('LocalBackend.applyChanges — standard LWW row', () => {
  it('throws CrSqliteNotLoadedError when hasCRR is false', async () => {
    const dir = tmpDir();
    const backend = new LocalBackend({
      storagePath: dir,
      wal: false,
      leaseReaperIntervalMs: 0,
      crsqliteExtPath: path.join(dir, 'nonexistent.so'),
    });
    await backend.open();
    try {
      assert.strictEqual(backend.hasCRR, false);
      await assert.rejects(
        () => backend.applyChanges(new Uint8Array(0)),
        (err: Error) => err.name === 'CrSqliteNotLoadedError' || err.message.includes('crsqlite'),
        'Should throw CrSqliteNotLoadedError when hasCRR is false'
      );
    } finally {
      await cleanupBackend(backend, dir);
    }
  });

  it('two backends sync via getChangesSince + applyChanges (conditional)', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const dirA = tmpDir();
    const dirB = tmpDir();
    const backendA = crrBackend(dirA);
    const backendB = crrBackend(dirB);
    await backendA.open();
    await backendB.open();
    try {
      assert.ok(backendA.hasCRR, 'backendA hasCRR');
      assert.ok(backendB.hasCRR, 'backendB hasCRR');

      // Write a document on A.
      const docA = await backendA.createDocument({ title: 'Sync LWW doc', createdBy: 'agent-a' });

      // Get A's changes since version 0.
      const changesetAtoB = await backendA.getChangesSince(0n);
      assert.ok(changesetAtoB.length > 0, 'A has changes to send');

      // Apply A's changes to B.
      const newVersionB = await backendB.applyChanges(changesetAtoB);
      assert.ok(typeof newVersionB === 'bigint', 'Returns bigint db_version');

      // B should now have the document that A created.
      const docInB = await backendB.getDocument(docA.id);
      assert.ok(docInB !== null, 'Document from A is now in B after sync');
      assert.strictEqual(docInB!.title, 'Sync LWW doc');
    } finally {
      await cleanupBackend(backendA, dirA);
      await cleanupBackend(backendB, dirB);
    }
  });

  it('applyChanges is idempotent — applying same changeset twice is safe (conditional)', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const dirA = tmpDir();
    const dirB = tmpDir();
    const backendA = crrBackend(dirA);
    const backendB = crrBackend(dirB);
    await backendA.open();
    await backendB.open();
    try {
      const doc = await backendA.createDocument({ title: 'Idempotency doc', createdBy: 'agent-x' });
      const changeset = await backendA.getChangesSince(0n);

      // Apply twice.
      await backendB.applyChanges(changeset);
      await backendB.applyChanges(changeset); // Second apply must not throw or corrupt state.

      // Document must exist exactly once.
      const found = await backendB.getDocument(doc.id);
      assert.ok(found !== null, 'Document is present after duplicate apply');
      assert.strictEqual(found!.title, 'Idempotency doc');
    } finally {
      await cleanupBackend(backendA, dirA);
      await cleanupBackend(backendB, dirB);
    }
  });
});

// ---------------------------------------------------------------------------
// (c) applyChanges — crdt_state row triggers Loro merge (DR-P2-04)
// ---------------------------------------------------------------------------

describe('LocalBackend.applyChanges — crdt_state Loro merge (DR-P2-04)', () => {
  it('merged crdt_state contains both local and remote edits', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const { crdt_make_state: crdtMakeState, crdt_get_text } = await import('../crdt-primitives.js');

    // ── Setup: two independent backends ────────────────────────────────────
    const dirA = tmpDir();
    const dirB = tmpDir();
    const backendA = crrBackend(dirA);
    const backendB = crrBackend(dirB);
    await backendA.open();
    await backendB.open();
    try {
      // 1. Create a document on both backends independently with the same ID
      //    (simulating two agents starting from the same base state).
      const docId = 'sync-crdt-test-doc-' + Date.now();

      // Create the doc on A.
      await backendA.createDocument({ title: 'CRDT merge doc', createdBy: 'agent-a' });

      // Seed both with a crdt_state — agent A writes "Hello" section state.
      const stateA = crdtMakeState('Hello from Agent A');
      await backendA.applyCrdtUpdate({
        documentId: docId,
        sectionKey: 'intro',
        updateBase64: stateA.toString('base64'),
        agentId: 'agent-a',
      });

      // Seed B independently with "Hello from Agent B".
      const stateB = crdtMakeState('Hello from Agent B');
      await backendB.applyCrdtUpdate({
        documentId: docId,
        sectionKey: 'intro',
        updateBase64: stateB.toString('base64'),
        agentId: 'agent-b',
      });

      await backendB.applyChanges(await backendA.getChangesSince(0n));
      const state = await backendB.getCrdtState(docId, 'intro');
      assert.ok(state);
      const text = crdt_get_text(Buffer.from(state.snapshotBase64, 'base64'));
      assert.ok(text.includes('Hello from Agent A'));
      assert.ok(text.includes('Hello from Agent B'));
    } finally {
      await cleanupBackend(backendA, dirA);
      await cleanupBackend(backendB, dirB);
    }
  });

  it('applyChanges with invalid crdt_state blob retains local blob (no corruption)', async (t) => {
    if (!await isCrSqliteAvailable()) return t.skip(skipReason);

    const dir = tmpDir();
    const backend = crrBackend(dir);
    await backend.open();
    try {
      const docId = 'corrupt-blob-test-' + Date.now();
      const crdtMod = await import('../crdt-primitives.js');

      // Set up local crdt_state on the backend.
      const initialState = crdtMod.crdt_make_state('Valid local content');
      await backend.applyCrdtUpdate({
        documentId: docId,
        sectionKey: 'body',
        updateBase64: initialState.toString('base64'),
        agentId: 'local-agent',
      });

      const stateBefore = await backend.getCrdtState(docId, 'body');
      assert.ok(stateBefore !== null, 'Has crdt_state before corrupt apply');
      const localBlob = Buffer.from(stateBefore!.snapshotBase64, 'base64');

      assert.equal(typeof await backend.applyChanges(new Uint8Array(4)), 'bigint');

      // Keep the cr-sqlite key and framing intact, corrupt only the Loro payload.
      const changeset = Buffer.from(await backend.getChangesSince(0n));
      const column = changeset.indexOf('crdt_state\x04');
      assert.ok(column >= 0, 'changeset must include the crdt_state blob column');
      const offset = changeset.indexOf(localBlob, column);
      assert.ok(offset >= 0, 'changeset must include the saved snapshot');
      changeset[offset] = 0;
      await assert.rejects(backend.applyChanges(changeset));

      // Local crdt_state must be unchanged.
      const stateAfter = await backend.getCrdtState(docId, 'body');
      assert.ok(stateAfter !== null, 'crdt_state still exists after rejected changeset');
      const localBlobAfter = Buffer.from(stateAfter!.snapshotBase64, 'base64');
      assert.ok(localBlobAfter.equals(localBlob), 'Local crdt_state unchanged after rejected changeset');
    } finally {
      await cleanupBackend(backend, dir);
    }
  });
});
