import assert from "node:assert/strict";
import { VersionVector } from "loro-crdt";
import { describe, it } from "node:test";
import {
	CrdtTextSession,
	crdt_apply_update,
	crdt_convert_text_index,
	crdt_diff_text,
	crdt_get_text,
	crdt_make_incremental_update,
	crdt_make_state,
	crdt_make_text_update,
	crdt_merge_updates,
	crdt_new_doc,
	crdt_state_vector,
} from "../crdt-primitives.js";

function converges(base: Buffer, a: Buffer, b: Buffer, expected: string) {
	for (const [first, second] of [[a, b], [b, a]]) {
		const sequential = crdt_apply_update(crdt_apply_update(base, first), second);
		assert.equal(crdt_get_text(sequential), expected);
		assert.equal(crdt_get_text(crdt_merge_updates([first, second], base)), expected);
	}
}

describe("editing session", () => {
	const insert = (index: number, text: string) => [{ op: "insert", index, text } as const];

	it("keeps the history small and exchanges edits with others", () => {
		const session = new CrdtTextSession();
		for (let i = 0; i < 300; i++) session.edit(insert(i, "a"));
		assert.equal(session.text(), "a".repeat(300));
		const saved = session.state();
		assert.ok(saved.length < 1_000, `${saved.length} bytes`);
		assert.equal(crdt_get_text(saved), session.text());

		// A restart from the saved state, while the first session goes on.
		const restarted = new CrdtTextSession(saved);
		const mine = session.edit(insert(0, "AAAA "));
		const theirs = restarted.edit(insert(300, " BBBBBB"));
		restarted.receive(mine);
		restarted.receive(mine);
		session.receive(theirs);
		assert.equal(session.text(), `AAAA ${"a".repeat(300)} BBBBBB`);
		assert.equal(restarted.text(), session.text());
		// The authors in a version have no fixed order, so equal versions can differ in bytes.
		const version = VersionVector.decode(session.stateVector());
		assert.equal(version.compare(VersionVector.decode(crdt_state_vector(session.state()))), 0);
		// It works together with the separate functions.
		assert.equal(crdt_get_text(crdt_apply_update(crdt_apply_update(saved, theirs), mine)), session.text());
		session.close();
		restarted.close();
	});

	it("reports errors, keeps early updates and refuses use after close", () => {
		const writer = new CrdtTextSession();
		const first = writer.edit(insert(0, "one "));
		const second = writer.edit(insert(4, "two"));
		const reader = new CrdtTextSession();
		assert.throws(() => reader.receive(second), { name: "Error", message: /Missing earlier edits/ });
		reader.receive(first);
		assert.equal(reader.text(), "one two");
		assert.throws(() => reader.edit([{ op: "delete", index: 5, length: 99 }]), { name: "Error", message: /\w/ });
		assert.equal(reader.text(), "one two");
		assert.throws(() => new CrdtTextSession(Buffer.of(1, 2, 3)), { name: "Error", message: /\w/ });
		reader.close();
		reader.close();
		for (let i = 0; i < 3_000; i++) {
			assert.throws(() => reader.text(), /closed/);
			assert.throws(() => writer.edit([{ op: "delete", index: 0, length: 99 }]));
		}
		assert.equal(writer.text(), "one two");
		writer.close();
	});
});

describe("positional section updates through WASM", () => {
	it("releases every document, so a loop does not run out of memory", () => {
		const state = crdt_make_state("x".repeat(2_000_000));
		const before = process.memoryUsage().rss;
		for (let i = 0; i < 40; i++) {
			crdt_get_text(state);
			crdt_make_incremental_update(state, "a");
			crdt_make_state("y".repeat(2_000_000));
		}
		// Without free() each round keeps about 30 MB.
		const grown = (process.memoryUsage().rss - before) / 1e6;
		assert.ok(grown < 500, `memory grew by ${Math.round(grown)} MB`);
	});

	it("keeps both peers' initial text in deterministic order", () => {
		const base = Buffer.alloc(0);
		const first = (text: string) => crdt_make_text_update(base, [{ op: "insert", index: 0, text }]);
		const a = first("left");
		const b = first("right");
		const merged = crdt_get_text(crdt_merge_updates([a, b]));
		assert.match(merged, /^(leftright|rightleft)$/);
		converges(base, a, b, merged);
	});

	it("returns a typed refusal above the UTF-8 budget on either side", () => {
		const exact = "😀".repeat(1024);
		assert.deepEqual(crdt_diff_text(exact, exact), []);
		assert.equal(crdt_diff_text(exact + "x", ""), "too_large");
		assert.equal(crdt_diff_text("", exact + "x"), "too_large");
		assert.equal(crdt_diff_text("", "x".repeat(4097)), "too_large");
	});

	it("preserves a concurrent edit in the middle of a minimal before/after diff", () => {
		const before = "a middle b";
		const base = crdt_make_state(before);
		const ops = crdt_diff_text(before, "XX middle Y");
		assert.ok(Array.isArray(ops));
		assert.deepEqual(ops, [
			{ op: "delete", index: 0, length: 1 },
			{ op: "insert", index: 0, text: "XX" },
			{ op: "delete", index: 9, length: 1 },
			{ op: "insert", index: 9, text: "Y" },
		]);
		const a = crdt_make_text_update(base, ops);
		const b = crdt_make_text_update(base, [{ op: "insert", index: 5, text: "!" }]);
		converges(base, a, b, "XX mid!dle Y");
	});

	it("rejects incomplete history and accepts the same delta twice without advancing", () => {
		const base = crdt_make_state("ac");
		const delta = crdt_make_text_update(base, [{ op: "insert", index: 1, text: "b" }]);
		assert.throws(() => crdt_apply_update(crdt_new_doc(), delta));
		assert.throws(() => crdt_merge_updates([delta]));
		assert.throws(() => crdt_make_text_update(delta, [{ op: "delete", index: 0, length: 1 }]));
		const once = crdt_apply_update(base, delta);
		const twice = crdt_apply_update(once, delta);
		assert.equal(crdt_get_text(twice), "abc");
		const original = VersionVector.decode(crdt_state_vector(once));
		assert.equal(VersionVector.decode(crdt_state_vector(twice)).compare(original), 0);
	});

	it("converges after overlapping deletes or an insertion inside the deleted range", () => {
		const base = crdt_make_state("abcdef");
		const a = crdt_make_text_update(base, [{ op: "delete", index: 1, length: 3 }]);
		const b = crdt_make_text_update(base, [{ op: "delete", index: 3, length: 2 }]);
		const c = crdt_make_text_update(base, [{ op: "insert", index: 2, text: "X" }]);
		converges(base, a, b, "af");
		converges(base, a, c, "aXef");
	});

	it("converts browser ranges and refuses split graphemes and invalid UTF-16", () => {
		const text = "a😀e\u0301z";
		const base = crdt_make_state(text);
		const start = crdt_convert_text_index(text, 3, "utf16", "scalar");
		const end = crdt_convert_text_index(text, 5, "utf16", "scalar");
		assert.deepEqual([start, end], [2, 4]);
		assert.equal(crdt_convert_text_index(text, end, "scalar", "utf8"), 8);
		assert.equal(crdt_convert_text_index(text, 8, "utf8", "utf16"), 5);
		const ops = crdt_diff_text(text, "a😀e\u0308z");
		assert.ok(Array.isArray(ops));
		assert.deepEqual(ops, [
			{ op: "delete", index: start, length: end - start },
			{ op: "insert", index: start, text: "e\u0308" },
		]);
		const delta = crdt_make_text_update(base, ops);
		assert.equal(crdt_get_text(crdt_apply_update(base, delta)), "a😀e\u0308z");
		for (const index of [-1, 1.5, 2, 4, 7, 2 ** 32, NaN]) {
			assert.throws(() => crdt_convert_text_index(text, index, "utf16", "scalar"));
		}
		assert.throws(() => crdt_convert_text_index(text, 2, "utf8", "scalar"));
		assert.throws(() => crdt_diff_text(text, "\ud800"));
		assert.throws(() => crdt_make_text_update(base, [{ op: "insert", index: 1, text: "\udc00" }]));
		assert.throws(() => crdt_make_text_update(base, [{ op: "delete", index: 2, length: 1 }]));
		assert.throws(() => crdt_make_text_update(base, [{ op: "insert", index: 3, text: "x" }]));
	});

	it("uses unchanged base positions and rejects invalid batches atomically", () => {
		const base = crdt_make_state("abc");
		const update = crdt_make_text_update(base, [
			{ op: "insert", index: 3, text: "!" },
			{ op: "insert", index: 1, text: "X" },
			{ op: "insert", index: 1, text: "Y" },
		]);
		assert.equal(crdt_get_text(crdt_apply_update(base, update)), "aXYbc!");
		assert.throws(() => crdt_make_text_update(base, [
			{ op: "delete", index: 0, length: 2 },
			{ op: "insert", index: 1, text: "inside" },
		]));
		assert.throws(() => crdt_make_text_update(base, [{ op: "delete", index: 3, length: 1 }]));
		assert.deepEqual(crdt_diff_text("abc", "abc"), []);
		assert.equal(crdt_get_text(crdt_apply_update(base, crdt_make_text_update(base, []))), "abc");
	});
});
