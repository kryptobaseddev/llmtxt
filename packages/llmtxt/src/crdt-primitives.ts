/**
 * CRDT low-level primitives — T391 / Loro migration / SSoT.
 *
 * These six functions implement the core Loro sync protocol at the binary
 * level. They are the single source of truth for CRDT operations in the
 * backend. All callers MUST import from this module via the
 * `llmtxt/crdt-primitives` subpath rather than importing `yjs` or `loro-crdt`
 * directly.
 *
 * Every section is modelled as a single Loro Doc with a root LoroText named
 * "content". State is stored as Loro binary snapshot bytes (Buffer), exactly
 * matching the `crdt_state` column in section_crdt_states.
 *
 * Binary format: Loro binary (magic header 0x6c 0x6f 0x72 0x6f "loro" + 4-byte
 * version + 16-byte checksum + payload). This format is bitwise INCOMPATIBLE
 * with the previous Yrs lib0 v1 format.
 *
 * All six core functions delegate to the Rust/WASM implementation in
 * crates/llmtxt-core (built with --features crdt). The crdt_get_text helper
 * and test-construction helpers use the loro-crdt npm package for client-side
 * LoroText extraction (crdt_get_text is not exported from WASM).
 *
 * All six functions are synchronous and pure (no side effects).
 */

import type { Loro, LoroText } from "loro-crdt";
import { core, loro } from "./runtime.js";
import { withError } from "./wasm-error.js";
import type { CrdtTextSession as CoreSession } from "../wasm/llmtxt_core.js";

// ── Internal helper ────────────────────────────────────────────────────────────

/**
 * Pack an array of update Buffers into the flat packed format expected by
 * crdt_merge_updates_wasm: `[len1:u32le][bytes1][len2:u32le][bytes2]...`
 */
function packUpdates(updates: Buffer[]): Uint8Array {
	let totalLen = 0;
	for (const u of updates) {
		if (!u.length || totalLen + 4 + u.length > 0xffff_ffff) {
			throw new RangeError("Invalid Loro update length");
		}
		totalLen += 4 + u.length;
	}
	const packed = new Uint8Array(totalLen);
	let offset = 0;
	for (const u of updates) {
		const view = new DataView(packed.buffer, offset, 4);
		view.setUint32(0, u.length, true /* little-endian */);
		offset += 4;
		packed.set(u, offset);
		offset += u.length;
	}
	return packed;
}

// Loro objects stay in WASM memory until free(). A loop never lets the garbage
// collector's finalizers run, so waiting for those runs out of memory. The text
// handle keeps its document alive, so both have to go.
function withText<T>(state: Uint8Array, run: (text: LoroText, doc: Loro) => T): T {
	const doc = new (loro().Loro)();
	let text: LoroText | undefined;
	try {
		if (state.length > 0) doc.import(state);
		text = doc.getText("content");
		return run(text, doc);
	} finally {
		text?.free();
		doc.free();
	}
}

// The committed WASM may predate the pending-import check. Never persist a
// snapshot whose peer counters omit any operation, even if the blob decodes.
function checkedSnapshot(bytes: Uint8Array, inputs: Buffer[]): Buffer {
	if (!bytes.length) throw new Error("Empty Loro merge result");
	const { decodeImportBlobMeta } = loro();
	const end = (blob: Uint8Array) => {
		const meta = decodeImportBlobMeta(blob, true);
		meta.partialStartVersionVector.free();
		return meta.partialEndVersionVector;
	};
	const actual = end(bytes);
	try {
		for (const input of inputs) {
			const required = end(input);
			const order = actual.compare(required) ?? -1;
			required.free();
			if (order < 0) {
				throw new Error("Incomplete Loro merge: missing base or pending updates");
			}
		}
	} finally {
		actual.free();
	}
	return Buffer.from(bytes);
}

// ── 1. crdt_new_doc ──────────────────────────────────────────────────────────

/**
 * Create an empty Loro Doc and return its initial snapshot bytes.
 *
 * NOTE: Unlike the previous Yrs implementation, this returns a full Loro
 * snapshot blob — NOT a Y.js state vector. The returned bytes are an opaque
 * Loro state blob. Callers MUST treat the return value as a state blob and
 * pass it to crdt_state_vector() to get the VersionVector bytes for SyncStep1.
 *
 * The magic header bytes are 0x6c 0x6f 0x72 0x6f ("loro").
 */
export function crdt_new_doc(): Buffer {
	return Buffer.from(core().crdt_new_doc());
}

// ── 2. crdt_encode_state_as_update ──────────────────────────────────────────

/**
 * Encode the full doc state as a Loro snapshot blob.
 *
 * Used to bootstrap a new client: send them the full state so they can import
 * it locally and arrive at the current document content.
 *
 * In Loro, a snapshot serves as the bootstrap update — there is no separate
 * "state-as-update" format; snapshot == full state transfer.
 *
 * @param state - bytes from section_crdt_states.crdt_state (Loro snapshot).
 *   May be empty for a new section; returns the canonical empty-doc snapshot.
 */
export function crdt_encode_state_as_update(state: Buffer): Buffer {
	return Buffer.from(
		core().crdt_encode_state_as_update(new Uint8Array(state)),
	);
}

// ── 3. crdt_apply_update ────────────────────────────────────────────────────

/**
 * Apply a Loro update or snapshot to a state snapshot, returning the new state.
 *
 * Core persistence operation: called before writing to section_crdt_states.
 * Loro import is idempotent — applying the same update twice yields the same
 * result (CRDT property).
 *
 * @param state  - current state bytes (may be empty for a new section).
 *   Empty state is treated as an empty Loro Doc.
 * @param update - incoming Loro update or snapshot bytes from a client.
 * @throws If the update or base is corrupt or lacks dependencies.
 * @returns New Loro snapshot bytes ready for section_crdt_states.crdt_state.
 */
export function crdt_apply_update(state: Buffer, update: Buffer): Buffer {
	if (!update.length) return state;
	return checkedSnapshot(
		withError(() =>
			core().crdt_apply_update(new Uint8Array(state), new Uint8Array(update)),
		),
		state.length ? [state, update] : [update],
	);
}

// ── 4. crdt_merge_updates ───────────────────────────────────────────────────

/**
 * Merge multiple Loro update blobs into a single consolidated snapshot.
 *
 * Used by the compaction job to fold section_crdt_updates into
 * section_crdt_states. Convergence is guaranteed by CRDT invariants.
 *
 * The WASM function expects a packed buffer: `[len1:u32le][bytes1][len2:u32le]...`
 *
 * @param updates - array of Loro update Buffers from section_crdt_updates.
 * @param base - shared snapshot required when updates depend on prior edits.
 * @throws If the batch is corrupt or lacks dependencies.
 * @returns Single Loro snapshot encoding the merged state.
 */
export function crdt_merge_updates(updates: Buffer[], base?: Buffer): Buffer {
	const inputs = base?.length ? [base, ...updates] : updates;
	if (inputs.length === 0) {
		return crdt_new_doc();
	}
	return checkedSnapshot(
		withError(() => core().crdt_merge_updates_wasm(packUpdates(inputs))),
		inputs,
	);
}

// ── 5. crdt_state_vector ────────────────────────────────────────────────────

/**
 * Extract the Loro VersionVector from a state snapshot.
 *
 * Sent as SyncStep1 (0x01 prefix) so the remote can compute the diff update.
 *
 * IMPORTANT: The returned bytes are Loro VersionVector bytes encoded via
 * VersionVector::encode() — they are NOT Y.js state vector bytes and are
 * bitwise INCOMPATIBLE with lib0 v1 state vector encoding. Remote peers MUST
 * call VersionVector::decode() (or the equivalent) on received SyncStep1
 * payloads — they MUST NOT pass these bytes to any Yrs / lib0 decoder.
 *
 * @param state - bytes from section_crdt_states.crdt_state (may be empty).
 *   Empty state gives the VersionVector of an empty Loro Doc.
 */
export function crdt_state_vector(state: Buffer): Buffer {
	return Buffer.from(core().crdt_state_vector(new Uint8Array(state)));
}

// ── 6. crdt_diff_update ─────────────────────────────────────────────────────

/**
 * Compute the diff update between server state and a remote Loro VersionVector.
 *
 * SyncStep2: returns only the Loro operations the remote is missing.
 *
 * @param state    - server state bytes from section_crdt_states.crdt_state.
 * @param remoteSv - the client's Loro VersionVector bytes (from crdt_state_vector).
 *   Empty remoteSv means "give me everything" (full snapshot).
 *
 * NOTE: `remoteSv` MUST be Loro VersionVector bytes (from crdt_state_vector or
 * sent via SyncStep1 0x01 framing). Do NOT pass Y.js state vector bytes here.
 */
export function crdt_diff_update(state: Buffer, remoteSv: Buffer): Buffer {
	return Buffer.from(
		core().crdt_diff_update(
			new Uint8Array(state),
			new Uint8Array(remoteSv),
		),
	);
}

// ── 7. crdt_get_text ────────────────────────────────────────────────────────

/**
 * Extract the plain text string from a Loro state snapshot.
 *
 * Used by HTTP fallback endpoints and tests. Delegates to the loro-crdt npm
 * package (crdt_get_text is not available in the WASM build — it is marked
 * #[cfg(not(target_arch = "wasm32"))] in Rust).
 *
 * @param state - Loro snapshot bytes from section_crdt_states.crdt_state (may be empty).
 * @returns Plain text string from the "content" LoroText root.
 */
export function crdt_get_text(state: Buffer): string {
	if (state.length === 0) {
		return "";
	}
	return withText(new Uint8Array(state), (text) => text.toString());
}

// ── Helpers re-exported for test construction ────────────────────────────────

/**
 * Create a new Loro Doc, insert `content` into the "content" LoroText root,
 * and return its full state as a Loro snapshot Buffer.
 *
 * This helper exists so that test files can construct seed states without
 * importing `loro-crdt` directly.
 */
export function crdt_make_state(content: string): Buffer {
	return withText(new Uint8Array(), (text, doc) => {
		text.insert(0, content);
		doc.commit();
		return Buffer.from(doc.export({ mode: "snapshot" }));
	});
}

/**
 * Append `content` to an existing Loro Doc represented as a state Buffer,
 * then return an incremental update Buffer (the delta only, not a full state).
 *
 * Useful in tests to generate realistic incremental updates.
 *
 * @param state   - current Loro snapshot bytes.
 * @param content - string to append.
 * @returns       - incremental Loro update bytes (NOT full snapshot).
 */
export function crdt_make_incremental_update(
	state: Buffer,
	content: string,
): Buffer {
	return withText(new Uint8Array(state), (text, doc) => {
		// Capture current version before change
		const from = doc.version();
		try {
			text.insert(text.length, content);
			doc.commit();
			// Export only the new operations since then
			return Buffer.from(doc.export({ mode: "update", from }));
		} finally {
			from.free();
		}
	});
}

/**
 * Apply a Loro update directly to a local Loro Doc and return the resulting
 * full state. Used by tests that need to simulate a client-side doc receiving
 * a server diff.
 *
 * @param docState - current full Loro snapshot bytes of the local doc.
 * @param update   - incoming Loro update bytes.
 * @returns        - new full Loro snapshot bytes after applying the update.
 */
export function crdt_apply_to_local_doc(
	docState: Buffer,
	update: Buffer,
): Buffer {
	return crdt_apply_update(docState, update);
}

/** Scalar values are native Loro offsets. Browser selections count UTF-16 units. */
export type CrdtIndexUnit = "scalar" | "utf8" | "utf16";

/** Zero-based scalar offset and deletion length in the unchanged base text. */
export type CrdtTextOp =
	| { op: "insert"; index: number; text: string }
	| { op: "delete"; index: number; length: number };

// The WASM string encoder would silently replace isolated surrogates with U+FFFD.
function validText(text: string): string {
	if (/[\uD800-\uDFFF]/u.test(text)) throw new RangeError("Unpaired surrogate");
	return text;
}

/**
 * Convert a grapheme boundary between Unicode scalars, UTF-8 bytes and UTF-16 units.
 * Convert both range endpoints before subtracting. Invalid boundaries throw.
 */
export function crdt_convert_text_index(
	text: string,
	index: number,
	from: CrdtIndexUnit,
	to: CrdtIndexUnit,
): number {
	return withError(() => core().crdt_convert_text_index(validText(text), index, from, to));
}

/**
 * Compute a shortest insert/delete script over whole graphemes.
 * Returns "too_large" if either input exceeds 4096 UTF-8 bytes.
 * Use the exact text of the base snapshot as before, without normalization.
 */
export function crdt_diff_text(before: string, after: string): CrdtTextOp[] | "too_large" {
	if (before.length > 4096 || after.length > 4096) return "too_large";
	return JSON.parse(withError(() => core().crdt_diff_text(validText(before), validText(after))));
}

/**
 * Export one section's edits as an incremental Loro update against the base snapshot.
 * Each offset refers to the unchanged base. Deletes precede inserts at the same offset,
 * and tied inserts keep input order. Overlaps, partial graphemes and more than
 * 10,000 operations throw.
 */
export function crdt_make_text_update(
	state: Buffer,
	operations: readonly CrdtTextOp[],
): Buffer {
	const json = JSON.stringify(operations);
	return Buffer.from(withError(() => core().crdt_make_text_update(state, json)));
}

/**
 * Keeps one section open for many edits.
 *
 * Every edit is stored with an author identity. {@link crdt_make_text_update} needs a new
 * one each time, about 65 bytes per edit. A session uses one for all its edits, so 1,000
 * one-letter edits take about 0.5 KB. The identity never leaves the session. Open a new
 * session after a restart, and one per open editor. Call close() when done, because the
 * section stays in WASM memory until then.
 */
export class CrdtTextSession {
	#core: CoreSession | undefined;

	/** @param state - Saved state of the section. Leave it out to start a new one. */
	constructor(state: Uint8Array = new Uint8Array()) {
		this.#core = withError(() => new (core().CrdtTextSession)(new Uint8Array(state)));
	}

	#run<T>(use: (session: CoreSession) => T): T {
		const session = this.#core;
		if (!session) throw new Error("The session is closed");
		return withError(() => use(session));
	}

	/**
	 * Edit the current text. Operations as in {@link crdt_make_text_update}.
	 * @returns The update to send to the others.
	 * @throws If an operation is invalid. The text then stays as it was.
	 */
	edit(operations: readonly CrdtTextOp[]): Buffer {
		const json = JSON.stringify(operations);
		return this.#run((session) => Buffer.from(session.edit(json)));
	}

	/**
	 * Take in an update or a whole state from someone else, in any order, also repeatedly.
	 * @throws If the bytes are invalid, or if earlier edits are missing. The session keeps
	 * an early update and applies it as soon as the missing edits arrive. After 16 MiB of
	 * early updates it takes in nothing new. Then open a new session from a complete state.
	 */
	receive(update: Uint8Array): void {
		const bytes = new Uint8Array(update);
		this.#run((session) => session.receive(bytes));
	}

	/** The current text. */
	text(): string {
		return this.#run((session) => session.text());
	}

	/** The state to save. It leaves out updates that still wait for earlier edits. */
	state(): Buffer {
		return this.#run((session) => Buffer.from(session.state()));
	}

	/** The version to send to others, so that they can answer with what is missing here. */
	stateVector(): Buffer {
		return this.#run((session) => Buffer.from(session.state_vector()));
	}

	/** Release the memory. Calling it again does nothing. */
	close(): void {
		this.#core?.free();
		this.#core = undefined;
	}
}
