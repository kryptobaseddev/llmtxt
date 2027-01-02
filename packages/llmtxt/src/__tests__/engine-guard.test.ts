import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { it } from 'node:test';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';
import {
  CrdtTextSession, crdt_apply_update, crdt_diff_update, crdt_encode_state_as_update,
  crdt_get_text, crdt_make_incremental_update, crdt_make_state, crdt_make_text_update,
  crdt_merge_updates, crdt_state_vector,
} from '../crdt-primitives.js';
import { guardEngine } from '../engine-guard.js';
import { expand, scan } from '../lmd/index.js';
import { build, open } from '../pack/index.js';

// A valid checksum around damaged operations. Loro panics while it reads them.
const crash = Buffer.from(
  'bG9ybwAAAAAAAAAAAAAAAJkhJ9AABA0BEAFDh6GQ+ae6CwEBAAAAAAAFAQAAAQAGAQQBAgAACAdjb250ZW50AA4BBAIB'
  + 'AAIBAAIBBREQaGVs8J+YgCB3b3JsZA==', 'base64');
const canary = crdt_make_state('canary');
const crashed = { name: 'Error', message: /the engine crashed on this input/ };
const reopen = { name: 'Error', message: /Open this pack or session again/ };

const calls: Record<string, () => unknown> = {
  apply: () => crdt_apply_update(canary, crash),
  'apply to a damaged state': () => crdt_apply_update(crash, canary),
  merge: () => crdt_merge_updates([canary, crash]),
  encode: () => crdt_encode_state_as_update(crash),
  vector: () => crdt_state_vector(crash),
  diff: () => crdt_diff_update(crash, Buffer.alloc(0)),
  text: () => crdt_get_text(crash),
  edit: () => crdt_make_text_update(crash, []),
  increment: () => crdt_make_incremental_update(crash, 'a'),
  open: () => new CrdtTextSession(crash),
  receive: () => {
    const session = new CrdtTextSession(canary);
    try {
      session.receive(crash);
    } finally {
      session.close();
    }
  },
};

it('reports a crash in every function that takes foreign bytes, and goes on', () => {
  for (const [name, call] of Object.entries(calls)) {
    assert.throws(call, crashed, name);
    assert.equal(crdt_get_text(canary), 'canary', name);
  }
});

it('survives thousands of crashes without growing', () => {
  const list = Object.values(calls);
  for (let i = 0; i < 500; i++) assert.throws(list[i % list.length]);
  const before = process.memoryUsage().rss;
  for (let i = 0; i < 5_000; i++) assert.throws(list[i % list.length], crashed);
  const grown = (process.memoryUsage().rss - before) / 1e6;
  assert.ok(grown < 300, `memory grew by ${Math.round(grown)} MB`);
  assert.equal(crdt_get_text(canary), 'canary');
  assert.equal(scan('# Title').sections.length, 1);
});

it('asks to reopen what was open during a crash, and closes it quietly', () => {
  const version = { task: 't', slug: 's', versionUid: '1', mime: 'text/plain', bytes: Buffer.from('hello') };
  const data = build([version]);
  const pack = open(data);
  const session = new CrdtTextSession(canary);
  assert.equal(session.text(), 'canary');
  assert.throws(calls.apply, crashed);
  assert.throws(() => pack.list(), reopen);
  assert.throws(() => pack.verify(), reopen);
  assert.throws(() => session.edit([]), reopen);
  pack.close();
  session.close();
  const again = open(data);
  assert.equal(again.list().length, 1);
  again.close();
});

it('handles a crash inside a callback of another call', () => {
  let inner = 0;
  const source = '![[doc]]';
  const resolver = {
    resolve: ({ address }: { address: string }) => {
      assert.throws(calls.text, crashed);
      inner++;
      return { text: 'inside', address, hash: '1' };
    },
  };
  assert.throws(() => expand(source, resolver), /crashed in a callback/);
  assert.ok(inner > 0);
  assert.equal(crdt_get_text(canary), 'canary');
});

it('recognises crashes of another realm, and no other errors', () => {
  const fail = (code: string) => {
    let retired = 0;
    const engine = guardEngine({ call: () => runInNewContext(code), fine: () => 1 }, () => retired++);
    assert.throws(() => engine.call());
    return { retired, engine };
  };
  const trap = fail('throw new WebAssembly.RuntimeError("unreachable")');
  assert.equal(trap.retired, 1);
  assert.throws(() => trap.engine.fine(), reopen);
  assert.equal(fail('(function f() { f(); })()').retired, 1);
  for (const code of ['throw new Error("no")', 'throw new RangeError("no")', 'throw undefined']) {
    const other = fail(code);
    assert.equal(other.retired, 0, code);
    assert.equal(other.engine.fine(), 1);
  }
});

it('releases an object once when it is disposed', () => {
  let freed = 0;
  class Thing {
    __wbg_ptr = 1;
    __destroy_into_raw() {
      const pointer = this.__wbg_ptr;
      this.__wbg_ptr = 0;
      return pointer;
    }
    free() {
      if (this.__destroy_into_raw()) freed++;
    }
  }
  const raw = Thing.prototype as unknown as Record<symbol, unknown>;
  raw[Symbol.dispose] = Thing.prototype.free;
  const engine = guardEngine({ Thing }, () => {});
  const thing = new engine.Thing() as unknown as Record<symbol, () => void>;
  thing[Symbol.dispose]();
  assert.equal(raw[Symbol.dispose], Thing.prototype.free);
  assert.equal(freed, 1);
});

it('collects objects that nobody closed, before and after a crash', async () => {
  setFlagsFromString('--expose_gc');
  const gc = runInNewContext('gc') as () => void;
  const errors: unknown[] = [];
  const listen = (error: unknown) => errors.push(error);
  process.on('uncaughtException', listen);
  try {
    for (let round = 0; round < 6; round++) {
      for (let i = 0; i < 20; i++) new CrdtTextSession(canary).text();
      if (round % 2) assert.throws(calls.apply, crashed);
      gc();
      await delay(5);
    }
  } finally {
    process.off('uncaughtException', listen);
  }
  assert.deepEqual(errors, []);
  assert.equal(crdt_get_text(canary), 'canary');
});
