import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { it } from 'node:test';
import * as ed from '@noble/ed25519';
import { a2a_build_and_sign, a2a_verify } from '../../wasm/llmtxt_core.js';
import { A2AMessage } from '../sdk/a2a.js';

const fixture = new URL('../../../../tests/fixtures/a2a-vectors.json', import.meta.url);
const { vectors } = JSON.parse(readFileSync(fixture, 'utf8'));

for (const { id, envelope, canonical_bytes } of vectors) {
  it(`SDK and WASM agree on the A2A signature for ${id}`, async () => {
    const sk = ed.utils.randomSecretKey();
    const pk = await ed.getPublicKeyAsync(sk);
    const { from, to, nonce, timestamp_ms, content_type, payload_b64 } = envelope;
    const json = a2a_build_and_sign(from, to, nonce, timestamp_ms, content_type, payload_b64,
      Buffer.from(sk).toString('hex'));
    const msg = new A2AMessage(JSON.parse(json));
    const signature = await ed.signAsync(Buffer.from(canonical_bytes), sk);
    assert.equal(msg.signature, Buffer.from(signature).toString('hex'));
    assert.ok(a2a_verify(json, Buffer.from(pk).toString('hex')));
    assert.ok(await msg.verify(pk));
    assert.equal(await msg.verify(await ed.getPublicKeyAsync(ed.utils.randomSecretKey())), false);
    const changed = new A2AMessage({ ...msg.envelope, payload: 'Y2hhbmdlZA==' });
    assert.equal(await changed.verify(pk), false);
  });
}
