import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { it } from 'node:test';
import { hashBlob } from 'llmtxt';
import { crdt_apply_update, crdt_get_text, crdt_new_doc, crdt_state_vector } from 'llmtxt/crdt-primitives';
import { CrdtSectionWriter } from '../agents/writer-bot.js';

for (const status of ['pending_limit', 'pending_dependencies']) {
  it(`keeps ${status} edits until a matching applied receipt and answers sync`, async t => {
    const dir = mkdtempSync(join(tmpdir(), 'llmtxt-writer-'));
    const original = globalThis.WebSocket;
    const handlers = {};
    const sent = [];
    globalThis.WebSocket = class {
      static OPEN = 1;
      readyState = 1;
      addEventListener(event, callback) { handlers[event] = callback; }
      send(data) { sent.push(Buffer.from(data)); }
    };
    t.after(() => {
      globalThis.WebSocket = original;
      rmSync(dir, { recursive: true, force: true });
    });
    const writer = new CrdtSectionWriter('ws://localhost', 'doc', 'section', 'token', () => {}, dir);
    writer.connect();
    handlers.open();
    const confirmation = writer.sendUpdate('written');
    const edit = sent.at(-1);
    const control = fields => handlers.message({ data: JSON.stringify({ type: 'crdt_status', ...fields }) });
    control({ status, applied: false, stored: status === 'pending_dependencies' });
    control({ status: 'applied', applied: true, updateHash: 'different' });
    assert.equal(readdirSync(dir).length, 1);
    const empty = crdt_new_doc();
    handlers.message({ data: Buffer.concat([Buffer.from([1]), crdt_state_vector(empty)]) });
    assert.equal(sent.at(-2)[0], 2);
    assert.equal(crdt_get_text(crdt_apply_update(empty, sent.at(-2).subarray(1))), 'written');
    assert.deepEqual(sent.at(-1), edit);
    control({ status: 'applied', applied: true, updateHash: hashBlob(edit.subarray(1)) });
    assert.equal(await confirmation, edit.length - 1);
    assert.deepEqual(readdirSync(dir), []);
  });
}
