import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { hash_chain_extend_wasm, merkle_root_wasm } from '../../wasm/llmtxt_core.js';

function computeMerkleRoot(leaves: string[]): string {
  return merkle_root_wasm(JSON.stringify(leaves));
}

// ── 1. Merkle root computation ───────────────────────────────────────────────

describe('computeMerkleRoot (WASM)', () => {
  function sha256hex(data: string): string {
    return crypto.createHash('sha256').update(data, 'utf8').digest('hex');
  }

  function pairHash(a: string, b: string): string {
    const h = crypto.createHash('sha256');
    h.update(Buffer.from(a, 'hex'));
    h.update(Buffer.from(b, 'hex'));
    return h.digest('hex');
  }

  it('empty input returns 64 zero chars', () => {
    assert.equal(computeMerkleRoot([]), '0'.repeat(64));
  });

  it('single leaf returns the leaf unchanged', () => {
    const leaf = sha256hex('event:auth.login:user1:none:1000');
    assert.equal(computeMerkleRoot([leaf]), leaf);
  });

  it('two leaves produce SHA-256(left || right)', () => {
    const l1 = sha256hex('e1');
    const l2 = sha256hex('e2');
    const expected = pairHash(l1, l2);
    assert.equal(computeMerkleRoot([l1, l2]), expected);
  });

  it('three leaves uses odd-node duplication', () => {
    const l1 = sha256hex('e1');
    const l2 = sha256hex('e2');
    const l3 = sha256hex('e3');
    const h12 = pairHash(l1, l2);
    const h33 = pairHash(l3, l3); // odd dup
    const expected = pairHash(h12, h33);
    assert.equal(computeMerkleRoot([l1, l2, l3]), expected);
  });

  it('four leaves produce balanced binary tree', () => {
    const l1 = sha256hex('e1');
    const l2 = sha256hex('e2');
    const l3 = sha256hex('e3');
    const l4 = sha256hex('e4');
    const h12 = pairHash(l1, l2);
    const h34 = pairHash(l3, l4);
    const expected = pairHash(h12, h34);
    assert.equal(computeMerkleRoot([l1, l2, l3, l4]), expected);
  });

  it('is deterministic', () => {
    const leaves = [sha256hex('a'), sha256hex('b'), sha256hex('c')];
    assert.equal(computeMerkleRoot(leaves), computeMerkleRoot(leaves));
  });

  it('different leaf order → different root', () => {
    const l1 = sha256hex('first');
    const l2 = sha256hex('second');
    assert.notEqual(computeMerkleRoot([l1, l2]), computeMerkleRoot([l2, l1]));
  });

  it('8-leaf balanced tree byte-identical to Rust implementation', () => {
    // Leaves: sha256([0x00]), sha256([0x01]), ..., sha256([0x07])
    // This vector MUST match the output of crates/llmtxt-core test_eight_leaves.
    const leaves = Array.from({ length: 8 }, (_, i) => {
      return crypto.createHash('sha256').update(Buffer.from([i])).digest('hex');
    });
    const root = computeMerkleRoot(leaves);
    assert.equal(root.length, 64, 'root must be 64 hex chars');
    assert.notEqual(root, '0'.repeat(64), 'root must not be genesis');

    // Recompute manually.
    const h01 = pairHash(leaves[0], leaves[1]);
    const h23 = pairHash(leaves[2], leaves[3]);
    const h45 = pairHash(leaves[4], leaves[5]);
    const h67 = pairHash(leaves[6], leaves[7]);
    const h0123 = pairHash(h01, h23);
    const h4567 = pairHash(h45, h67);
    const expected = pairHash(h0123, h4567);
    assert.equal(root, expected, 'byte-identical to manual computation');
  });
});

describe('Audit range verification', () => {
  function sha256hex(data: string): string {
    return crypto.createHash('sha256').update(data, 'utf8').digest('hex');
  }

  it('computeMerkleRoot matches claimed_root for a valid range', () => {
    // Simulate 3 events with payload_hashes.
    const e1 = sha256hex('id-1|auth.login|alice||1000');
    const e2 = sha256hex('id-2|document.create|alice|doc-abc|2000');
    const e3 = sha256hex('id-3|lifecycle.transition|bob|doc-abc|3000');
    const leaves = [e1, e2, e3];
    const root = computeMerkleRoot(leaves);

    // A range-verify request with the correct root should return valid: true.
    assert.equal(root.length, 64);
    assert.notEqual(root, '0'.repeat(64));

    // Tamper: add a spurious leaf.
    const tampered = computeMerkleRoot([e1, e2, e3, sha256hex('EXTRA')]);
    assert.notEqual(root, tampered, 'extra leaf must change root');
  });

  it('computeMerkleRoot detects missing entry', () => {
    const e1 = sha256hex('id-1|auth.login|alice||1000');
    const e2 = sha256hex('id-2|document.create|alice|doc-abc|2000');
    const e3 = sha256hex('id-3|lifecycle.transition|bob|doc-abc|3000');

    const fullRoot = computeMerkleRoot([e1, e2, e3]);
    const missingRoot = computeMerkleRoot([e1, e3]); // e2 dropped

    assert.notEqual(fullRoot, missingRoot, 'dropping an entry must change root');
  });

  it('computeMerkleRoot detects replaced entry', () => {
    const e1 = sha256hex('id-1|auth.login|alice||1000');
    const e2 = sha256hex('id-2|document.create|alice|doc-abc|2000');
    const eReplaced = sha256hex('id-2|document.DELETE|alice|doc-abc|2000');

    const orig = computeMerkleRoot([e1, e2]);
    const replaced = computeMerkleRoot([e1, eReplaced]);

    assert.notEqual(orig, replaced, 'replaced entry must change root');
  });
});

it('WASM agrees with Node for a ten-event chain and detects a changed event', () => {
  let prev = '0'.repeat(64);
  for (let i = 0; i < 10; i++) {
    const event = JSON.stringify({ i, reviewer: `agent-${i}`, status: 'APPROVED' });
    const expected = crypto.createHash('sha256').update(Buffer.from(prev, 'hex')).update(event).digest('hex');
    assert.equal(hash_chain_extend_wasm(prev, event), expected);
    if (i === 5) assert.notEqual(hash_chain_extend_wasm(prev, 'changed'), expected);
    prev = expected;
  }
});
