/**
 * mesh-5-peer.test.ts — T421 (P3.9): Multi-peer mesh integration test
 *
 * Five LocalBackend instances each backed by a separate cr-sqlite SQLite file,
 * each running a SyncEngine with UnixSocketTransport on a separate socket path.
 *
 * Test structure:
 *   1. Smoke: if cr-sqlite is absent, skip CRR-dependent sub-tests cleanly.
 *   2. Write phase: each of 5 peers writes 20 documents independently (100 total).
 *   3. Sync phase: 3 explicit sync rounds via full SyncEngine + UnixSocket mesh.
 *   4. Convergence: all 5 databases produce identical SHA-256 of sorted id::title rows.
 *   5. Reachability: every document written by any peer is reachable on all 5 peers.
 *   6. Stats: bytes-exchanged and sync-round counts are collected and printed.
 *   7. Chaos: peer 3 is stopped after writes, survivors sync, peer 3 restarts and re-syncs.
 *
 * Design notes:
 *   - Trigger each round explicitly and wait for every receiver to finish applying it.
 *   - UnixSocket transport provides the actual socket layer (no HTTP server needed).
 *   - PeerRegistry is an in-memory stub (avoids file-based TTL and disk I/O race).
 *
 * Acceptance criteria (T421):
 *   [A1] 5 SyncEngine instances each backed by a separate LocalBackend write
 *        independently (each creates 20 documents).
 *   [A2] After writes stop, 3 sync cycles converge all 5 databases to identical state.
 *   [A3] All 5 databases produce the same SHA-256 hash of sorted id::title rows.
 *   [A4] Killing peer 3 mid-test and restarting it converges within 2 sync cycles.
 *   [A5] Test output includes bytes-exchanged and sync-round counts per peer pair.
 *
 * Spec: docs/specs/P3-p2p-mesh.md §11, §12
 * Task: T421
 */

import { describe, it, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { crrBackend, isCrSqliteAvailable, skipReason } from './crr-fixture.js';
import { LocalBackend } from '../local/local-backend.js';
import { AgentIdentity } from '../identity.js';
import { SyncEngine, type PeerInfo, type PeerRegistry } from '../mesh/sync-engine.js';
import { UnixSocketTransport, type TransportIdentity } from '../transport/index.js';
import * as ed from '@noble/ed25519';
import { sha512 } from '@noble/hashes/sha2.js';

ed.hashes.sha512 = sha512;

// ── Constants ─────────────────────────────────────────────────────────────────

const PEER_COUNT = 5;
const DOCS_PER_PEER = 20;
const SYNC_ROUNDS = 3;

// ── Helpers ───────────────────────────────────────────────────────────────────

function tmpDir(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), `llmtxt-mesh5-${prefix}-`));
}

function rmDir(dir: string): void {
  try {
    fs.rmSync(dir, { recursive: true, force: true });
  } catch {
    // best-effort
  }
}

function sockPath(dir: string, idx: number): string {
  return path.join(dir, `peer-${idx}.sock`);
}

/**
 * Compute SHA-256 fingerprint of all documents in a backend.
 * Sorted by id to produce a stable, order-independent hash.
 */
async function fingerprint(backend: LocalBackend): Promise<string> {
  const result = await backend.listDocuments({ limit: 2000 });
  const sorted = result.items
    .map((d) => `${d.id}::${d.title}`)
    .sort()
    .join('\n');
  return crypto.createHash('sha256').update(sorted).digest('hex');
}

async function syncRounds(nodes: PeerNode[], rounds: number): Promise<void> {
  for (let round = 0; round < rounds; round++) {
    // A successful socket send can precede verification and application by many ticks.
    const received = nodes.map(node => new Promise<void>((resolve, reject) => {
      const pending = new Set(nodes.filter(other => other !== node).map(other => other.agentId));
      const timer = setTimeout(() => {
        node.engine.off('applied', onApplied);
        reject(new Error(`Peer ${node.idx} missing ${pending.size} deliveries in round ${round + 1}`));
      }, 30_000);
      function onApplied({ peerId }: { peerId: string }): void {
        pending.delete(peerId);
        if (pending.size) return;
        clearTimeout(timer);
        node.engine.off('applied', onApplied);
        resolve();
      }
      node.engine.on('applied', onApplied);
    }));
    await Promise.all([...received, ...nodes.map(node => node.engine.syncNow())]);
  }
}

/**
 * Build a TransportIdentity from an AgentIdentity.
 * TransportIdentity uses the raw 32-byte Ed25519 pubkey as agentId source,
 * consistent with how the SyncEngine's envelope signing uses pubkeyHex.
 * The transport agentId is SHA-256(pubkey bytes) as hex (P3 spec §2.2).
 */
function toTransportIdentity(agentIdentity: AgentIdentity): TransportIdentity {
  const agentId = crypto.createHash('sha256').update(agentIdentity.pk).digest('hex');
  return {
    agentId,
    publicKey: agentIdentity.pk,
    privateKey: agentIdentity.sk,
  };
}

/**
 * In-memory PeerRegistry that holds a mutable list of peers.
 * Allows runtime removal (chaos test) and re-addition without touching disk.
 */
class InMemoryPeerRegistry implements PeerRegistry {
  private peers: Map<string, PeerInfo> = new Map();
  private inactive: Set<string> = new Set();

  add(peer: PeerInfo): void {
    this.peers.set(peer.agentId, peer);
    this.inactive.delete(peer.agentId);
  }

  remove(agentId: string): void {
    this.peers.delete(agentId);
  }

  setActive(agentId: string): void {
    this.inactive.delete(agentId);
  }

  async discover(): Promise<PeerInfo[]> {
    return [...this.peers.values()].filter((p) => !this.inactive.has(p.agentId));
  }

  markInactive(agentId: string): void {
    this.inactive.add(agentId);
  }
}

/**
 * One peer node: backend + transport + sync engine + discovery + stats.
 */
interface PeerNode {
  idx: number;
  agentId: string;
  dir: string;
  backend: LocalBackend;
  transport: UnixSocketTransport;
  engine: SyncEngine;
  registry: InMemoryPeerRegistry;
  socketPath: string;
  bytesReceived: number;
  bytesSent: number;
}

// ── Suite ─────────────────────────────────────────────────────────────────────

describe('T421: 5-peer mesh integration — convergence verified', () => {
  let crSqliteAvail = false;

  /** Socket directory (shared tmp dir for all .sock files). */
  let sockDir: string;

  /** All 5 peer nodes. */
  const peers: PeerNode[] = [];

  before(async () => {
    crSqliteAvail = await isCrSqliteAvailable();
    if (!crSqliteAvail) {
      console.log('[T421] @vlcn.io/crsqlite not available — CRR-dependent tests will be skipped');
      return;
    }

    sockDir = tmpDir('socks');

    // ── Build 5 peers ──────────────────────────────────────────────────────

    // Phase 1: generate identities and open backends.
    const identities: AgentIdentity[] = [];
    const transportIds: TransportIdentity[] = [];

    for (let i = 0; i < PEER_COUNT; i++) {
      const seed = crypto.randomBytes(32);
      const id = await AgentIdentity.fromSeed(new Uint8Array(seed));
      identities.push(id);
      transportIds.push(toTransportIdentity(id));
    }

    // Phase 2: create nodes (backend + transport + registry).
    for (let i = 0; i < PEER_COUNT; i++) {
      const dir = tmpDir(`peer${i}`);
      const backend = crrBackend(dir);
      await backend.open();

      const sp = sockPath(sockDir, i);
      const transport = new UnixSocketTransport({
        identity: transportIds[i]!,
        socketPath: sp,
      });

      const registry = new InMemoryPeerRegistry();

      const node: PeerNode = {
        idx: i,
        agentId: transportIds[i]!.agentId,
        dir,
        backend,
        transport,
        engine: null as unknown as SyncEngine, // set after all nodes created
        registry,
        socketPath: sp,
        bytesReceived: 0,
        bytesSent: 0,
      };
      peers.push(node);
    }

    // Phase 3: wire up peer registries (full mesh — every peer knows every other).
    for (let i = 0; i < PEER_COUNT; i++) {
      for (let j = 0; j < PEER_COUNT; j++) {
        if (i === j) continue;
        peers[i]!.registry.add({
          agentId: peers[j]!.agentId,
          address: `unix:${peers[j]!.socketPath}`,
          pubkeyBase64: Buffer.from(identities[j]!.pk).toString('base64'),
        });
      }
    }

    // Phase 4: create and start sync engines.
    for (let i = 0; i < PEER_COUNT; i++) {
      const node = peers[i]!;
      const engine = new SyncEngine({
        backend: node.backend,
        transport: node.transport,
        discovery: node.registry,
        identity: identities[i]!,
        syncIntervalMs: 600_000, // Keep periodic sends outside these explicit rounds.
        maxPeerFailures: 10, // be tolerant during chaos test
      });

      // Track bytes exchanged.
      engine.on('sent', (e: { peerId: string; bytes: number }) => {
        node.bytesSent += e.bytes;
      });
      engine.on('applied', (e: { peerId: string; bytes: number }) => {
        node.bytesReceived += e.bytes;
      });

      node.engine = engine;
      await engine.start();
    }
  });

  after(async () => {
    if (!crSqliteAvail) return;

    // Stop all engines and close backends.
    for (const node of peers) {
      try { await node.engine.stop(); } catch { /* ignore */ }
      try { await node.backend.close(); } catch { /* ignore */ }
      rmDir(node.dir);
    }
    rmDir(sockDir);
  });

  // ── [A1] Write phase ────────────────────────────────────────────────────────

  it('[A1] each of 5 peers writes 20 documents independently (100 total before sync)', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    for (let i = 0; i < PEER_COUNT; i++) {
      const node = peers[i]!;
      for (let d = 0; d < DOCS_PER_PEER; d++) {
        await node.backend.createDocument({
          title: `Peer-${i} Doc-${d}`,
          createdBy: `agent-${i}`,
        });
      }
    }

    // Each peer should have exactly 20 docs before any sync.
    for (let i = 0; i < PEER_COUNT; i++) {
      const list = await peers[i]!.backend.listDocuments({ limit: 2000 });
      assert.equal(
        list.items.length,
        DOCS_PER_PEER,
        `Peer ${i} must have ${DOCS_PER_PEER} docs before sync (got ${list.items.length})`
      );
    }
  });

  // ── [A2] Sync convergence ───────────────────────────────────────────────────

  it('[A2] after 3 sync rounds all 5 peers converge to 100 documents', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    await syncRounds(peers, SYNC_ROUNDS);

    const expectedDocs = PEER_COUNT * DOCS_PER_PEER;

    for (let i = 0; i < PEER_COUNT; i++) {
      const list = await peers[i]!.backend.listDocuments({ limit: 2000 });
      assert.equal(
        list.items.length,
        expectedDocs,
        `[A2] Peer ${i} must have ${expectedDocs} docs after sync (got ${list.items.length})`
      );
    }
  });

  // ── [A3] Hash convergence ───────────────────────────────────────────────────

  it('[A3] all 5 databases produce identical SHA-256 of sorted id::title', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    const fingerprints: string[] = [];
    for (let i = 0; i < PEER_COUNT; i++) {
      fingerprints.push(await fingerprint(peers[i]!.backend));
    }

    const ref = fingerprints[0]!;
    for (let i = 1; i < PEER_COUNT; i++) {
      assert.equal(
        fingerprints[i],
        ref,
        `[A3] Peer ${i} fingerprint must match peer 0 (convergence not achieved)`
      );
    }
  });

  // ── [A4] Reachability: every write is visible on every peer ────────────────

  it('[A4] every document written by any peer is reachable on all 5 peers', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    // Collect all expected titles.
    const expectedTitles = new Set<string>();
    for (let i = 0; i < PEER_COUNT; i++) {
      for (let d = 0; d < DOCS_PER_PEER; d++) {
        expectedTitles.add(`Peer-${i} Doc-${d}`);
      }
    }

    for (let peerIdx = 0; peerIdx < PEER_COUNT; peerIdx++) {
      const list = await peers[peerIdx]!.backend.listDocuments({ limit: 2000 });
      const titlesOnPeer = new Set(list.items.map((doc) => doc.title));

      for (const title of expectedTitles) {
        assert.ok(
          titlesOnPeer.has(title),
          `[A4] Peer ${peerIdx} is missing document "${title}"`
        );
      }
    }
  });

  // ── [A5] Bytes-exchanged stats ─────────────────────────────────────────────

  it('[A5] bytes-exchanged and sync-round stats are collected and non-zero', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    let totalSent = 0;
    let totalReceived = 0;

    console.log('\n[T421] Mesh stats after convergence:');
    for (let i = 0; i < PEER_COUNT; i++) {
      const node = peers[i]!;
      totalSent += node.bytesSent;
      totalReceived += node.bytesReceived;
      console.log(
        `  Peer ${i} (${node.agentId.slice(0, 8)}...): ` +
          `sent=${node.bytesSent} B, received=${node.bytesReceived} B`
      );
    }

    console.log(
      `  Total: sent=${totalSent} B, received=${totalReceived} B, ` +
        `rounds=${SYNC_ROUNDS}`
    );

    // At least some bytes must have been exchanged (each peer had local changes).
    assert.ok(totalSent > 0, '[A5] totalBytesSent must be > 0');
    assert.ok(totalReceived > 0, '[A5] totalBytesReceived must be > 0');
  });

  // ── [A6] Chaos: kill peer 3, survivors converge, peer 3 restarts ───────────

  it('[A6] killing peer 3 does not corrupt peers 1,2,4,5; after restart peer 3 converges', async (t) => {
    if (!crSqliteAvail) return t.skip(skipReason);

    const victim = peers[3]!;
    const survivors = peers.filter((_, i) => i !== 3);

    // ── Chaos step 1: stop peer 3 ─────────────────────────────────────────
    await victim.engine.stop();

    // Remove peer 3 from all survivor registries so they stop trying to sync to it.
    for (const s of survivors) {
      s.registry.markInactive(victim.agentId);
    }

    // ── Chaos step 2: write 5 more docs from each survivor while peer 3 is down ─
    const chaosDocTitles: string[] = [];
    for (const s of survivors) {
      for (let d = 0; d < 5; d++) {
        const title = `Chaos-Peer-${s.idx} Doc-${d}`;
        chaosDocTitles.push(title);
        await s.backend.createDocument({
          title,
          createdBy: `chaos-agent-${s.idx}`,
        });
      }
    }

    // ── Chaos step 3: allow survivors to sync among themselves ────────────
    await syncRounds(survivors, 2);

    // Verify survivors converged (but peer 3 is still behind).
    const survivorDocs = PEER_COUNT * DOCS_PER_PEER + survivors.length * 5;
    for (const s of survivors) {
      const list = await s.backend.listDocuments({ limit: 2000 });
      assert.equal(
        list.items.length,
        survivorDocs,
        `[A6] Survivor peer ${s.idx} must have ${survivorDocs} docs after chaos sync`
      );
    }

    // Verify survivor fingerprints match.
    const survivorFps = await Promise.all(survivors.map((s) => fingerprint(s.backend)));
    const survivorRef = survivorFps[0]!;
    for (let i = 1; i < survivorFps.length; i++) {
      assert.equal(
        survivorFps[i],
        survivorRef,
        `[A6] Survivor peer ${survivors[i]!.idx} fingerprint must match after chaos`
      );
    }

    // ── Chaos step 4: restart peer 3 and re-add to mesh ──────────────────

    assert.equal((await victim.backend.listDocuments({ limit: 2000 })).items.length, PEER_COUNT * DOCS_PER_PEER);
    await victim.engine.start();
    for (const s of survivors) s.registry.setActive(victim.agentId);
    await syncRounds(peers, 2);

    const victimList = await victim.backend.listDocuments({ limit: 2000 });
    assert.equal(
      victimList.items.length,
      survivorDocs,
      `[A6] After restart, peer 3 must converge to ${survivorDocs} docs (got ${victimList.items.length})`
    );

    const victimFp = await fingerprint(victim.backend);
    assert.equal(
      victimFp,
      survivorRef,
      '[A6] After restart, peer 3 fingerprint must match survivors'
    );

    // Verify chaos docs are present on peer 3.
    const victimTitles = new Set(victimList.items.map((d) => d.title));
    for (const title of chaosDocTitles) {
      assert.ok(victimTitles.has(title), `[A6] Peer 3 missing chaos doc "${title}" after restart`);
    }
  });

  // ── Smoke (no cr-sqlite) ────────────────────────────────────────────────────

  it('no-CRR smoke: LocalBackend opens cleanly when cr-sqlite absent', async () => {
    const dir = tmpDir('nocrr');
    const b = new LocalBackend({
      storagePath: dir,
      wal: false,
      leaseReaperIntervalMs: 0,
      crsqliteExtPath: path.join(dir, 'nonexistent.so'),
    });
    try {
      await b.open();
      assert.strictEqual(b.hasCRR, false, 'hasCRR must be false without cr-sqlite');
    } finally {
      try { await b.close(); } catch { /* ignore */ }
      rmDir(dir);
    }
  });
});
