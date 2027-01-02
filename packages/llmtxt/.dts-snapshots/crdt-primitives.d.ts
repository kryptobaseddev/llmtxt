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
 * All functions delegate to the Rust/WASM implementation in crates/llmtxt-core
 * (built with --features crdt). Bytes that crash Loro give an error, and the
 * next call gets a new engine.
 *
 * All six functions are synchronous and pure (no side effects).
 */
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
export declare function crdt_new_doc(): Buffer;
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
export declare function crdt_encode_state_as_update(state: Buffer): Buffer;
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
export declare function crdt_apply_update(state: Buffer, update: Buffer): Buffer;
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
export declare function crdt_merge_updates(updates: Buffer[], base?: Buffer): Buffer;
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
export declare function crdt_state_vector(state: Buffer): Buffer;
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
export declare function crdt_diff_update(state: Buffer, remoteSv: Buffer): Buffer;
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
export declare function crdt_get_text(state: Buffer): string;
/**
 * Create a new Loro Doc, insert `content` into the "content" LoroText root,
 * and return its full state as a Loro snapshot Buffer.
 *
 * This helper exists so that test files can construct seed states without
 * importing `loro-crdt` directly.
 */
export declare function crdt_make_state(content: string): Buffer;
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
export declare function crdt_make_incremental_update(state: Buffer, content: string): Buffer;
/**
 * Apply a Loro update directly to a local Loro Doc and return the resulting
 * full state. Used by tests that need to simulate a client-side doc receiving
 * a server diff.
 *
 * @param docState - current full Loro snapshot bytes of the local doc.
 * @param update   - incoming Loro update bytes.
 * @returns        - new full Loro snapshot bytes after applying the update.
 */
export declare function crdt_apply_to_local_doc(docState: Buffer, update: Buffer): Buffer;
/** Scalar values are native Loro offsets. Browser selections count UTF-16 units. */
export type CrdtIndexUnit = "scalar" | "utf8" | "utf16";
/** Zero-based scalar offset and deletion length in the unchanged base text. */
export type CrdtTextOp = {
    op: "insert";
    index: number;
    text: string;
} | {
    op: "delete";
    index: number;
    length: number;
};
/**
 * Convert a grapheme boundary between Unicode scalars, UTF-8 bytes and UTF-16 units.
 * Convert both range endpoints before subtracting. Invalid boundaries throw.
 */
export declare function crdt_convert_text_index(text: string, index: number, from: CrdtIndexUnit, to: CrdtIndexUnit): number;
/**
 * Compute a shortest insert/delete script over whole graphemes.
 * Returns "too_large" if either input exceeds 4096 UTF-8 bytes.
 * Use the exact text of the base snapshot as before, without normalization.
 */
export declare function crdt_diff_text(before: string, after: string): CrdtTextOp[] | "too_large";
/**
 * Export one section's edits as an incremental Loro update against the base snapshot.
 * Each offset refers to the unchanged base. Deletes precede inserts at the same offset,
 * and tied inserts keep input order. Overlaps, partial graphemes and more than
 * 10,000 operations throw.
 */
export declare function crdt_make_text_update(state: Buffer, operations: readonly CrdtTextOp[]): Buffer;
/**
 * Keeps one section open for many edits.
 *
 * Every edit is stored with an author identity. {@link crdt_make_text_update} needs a new
 * one each time, about 65 bytes per edit. A session uses one for all its edits, so 1,000
 * one-letter edits take about 0.5 KB. The identity never leaves the session. Open a new
 * session after a restart, and one per open editor. Call close() when done, because the
 * section stays in WASM memory until then.
 *
 * After a crash of the engine on damaged data, here or in another call, every method but
 * close() throws. Open a new session from the last saved state.
 */
export declare class CrdtTextSession {
    #private;
    /** @param state - Saved state of the section. Leave it out to start a new one. */
    constructor(state?: Uint8Array);
    /**
     * Edit the current text. Operations as in {@link crdt_make_text_update}.
     * @returns The update to send to the others.
     * @throws If an operation is invalid. The text then stays as it was.
     */
    edit(operations: readonly CrdtTextOp[]): Buffer;
    /**
     * Take in an update or a whole state from someone else, in any order, also repeatedly.
     * @throws If the bytes are invalid, or if earlier edits are missing. The session keeps
     * an early update and applies it as soon as the missing edits arrive. After 16 MiB of
     * early updates it takes in only what it can apply at once.
     */
    receive(update: Uint8Array): void;
    /** The current text. */
    text(): string;
    /** The state to save. It leaves out updates that still wait for earlier edits. */
    state(): Buffer;
    /** The version to send to others, so that they can answer with what is missing here. */
    stateVector(): Buffer;
    /** Release the memory. Calling it again does nothing. */
    close(): void;
}
//# sourceMappingURL=crdt-primitives.d.ts.map