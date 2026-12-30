/** Synchronous Rust bindings are resolved on first use. */
import { hashContent } from './hash.js';
export { hashBlob, hashContent, fnv1aHash } from './hash.js';
export * from './similarity/primitives.js';
import { core } from './runtime.js';
import { DEFAULT_MAX_DECOMPRESSED_BYTES } from './types.js';
import { withError } from './wasm-error.js';

// ── Compression ─────────────────────────────────────────────────

/**
 * Compress a UTF-8 string using zstd (RFC 8478), level 3.
 *
 * New writes use zstd. Existing zlib-compressed rows are still readable
 * via {@link decompress}, which detects the codec by magic bytes.
 *
 * Delegates to crates/llmtxt-core::compress (Rust WASM).
 */
export async function compress(data: string): Promise<Buffer> {
  const bytes = core().compress(data);
  return Buffer.from(bytes);
}

/**
 * Decompress bytes back to a UTF-8 string.
 *
 * Auto-detects codec by magic bytes:
 * - `0xFD 0x2F 0xB5 0x28` → zstd (new writes)
 * - `0x78 __` → zlib/deflate (legacy rows — backward compatible)
 *
 * Delegates to crates/llmtxt-core::decompress (Rust WASM).
 */
export async function decompress(data: Buffer): Promise<string> {
  return core().decompress(new Uint8Array(data));
}

/** WASM would wrap a negative or huge limit around to another number. */
function checkedLimit(maxLen: number): number {
  if (!Number.isInteger(maxLen) || maxLen < 0 || maxLen > 0xffff_ffff) {
    throw new RangeError('maxLen must be a whole number of bytes below 4 GiB');
  }
  return maxLen;
}

/**
 * Decompress zstd or legacy zlib bytes to UTF-8 with an output limit.
 *
 * @param data - Compressed bytes.
 * @param maxLen - Maximum decompressed bytes (defaults to 128 MiB).
 * @returns Decompressed UTF-8 text.
 * @throws Error if decompression fails or output exceeds `maxLen`.
 */
export async function decompressBounded(
  data: Buffer,
  maxLen = DEFAULT_MAX_DECOMPRESSED_BYTES,
): Promise<string> {
  const limit = checkedLimit(maxLen);
  return withError(() => core().decompress_bounded(new Uint8Array(data), limit));
}

/**
 * Compress raw bytes using zstd, returning compressed bytes.
 *
 * Use this for binary payloads (blobs, CRDT snapshots) where the
 * input is not a UTF-8 string. Delegates to crates/llmtxt-core::zstd_compress_bytes.
 *
 * @param data - Raw bytes to compress.
 * @returns Compressed bytes with zstd magic header.
 */
export function zstdCompressBytes(data: Uint8Array): Uint8Array {
  return core().zstd_compress_bytes(data);
}

/**
 * Decompress raw zstd bytes back to raw bytes.
 *
 * Delegates to crates/llmtxt-core::zstd_decompress_bytes.
 *
 * @param data - zstd-compressed bytes.
 * @returns Decompressed raw bytes.
 */
export function zstdDecompressBytes(data: Uint8Array): Uint8Array {
  return core().zstd_decompress_bytes(data);
}

/**
 * Decompress raw zstd bytes with a maximum output size.
 *
 * @param data - zstd-compressed bytes.
 * @param maxLen - Maximum decompressed bytes.
 * @returns Decompressed raw bytes.
 * @throws Error if decompression fails or output exceeds `maxLen`.
 */
export function zstdDecompressBytesBounded(data: Uint8Array, maxLen: number): Uint8Array {
  const limit = checkedLimit(maxLen);
  return withError(() => core().zstd_decompress_bytes_bounded(data, limit));
}

// ── Base62 ──────────────────────────────────────────────────────

export function encodeBase62(num: number): string {
  return core().encode_base62(BigInt(num));
}

export function decodeBase62(str: string): number {
  return Number(core().decode_base62(str));
}

// ── ID Generation ───────────────────────────────────────────────

export function generateId(): string {
  return core().generate_id();
}

// ── Token Estimation ────────────────────────────────────────────

export function calculateTokens(text: string): number {
  return core().calculate_tokens(text);
}

// ── Compression Ratio ───────────────────────────────────────────

export function calculateCompressionRatio(
  originalSize: number,
  compressedSize: number,
): number {
  return core().calculate_compression_ratio(originalSize, compressedSize);
}

// ── HMAC Signing ────────────────────────────────────────────────

export function computeSignature(
  slug: string,
  agentId: string,
  conversationId: string,
  expiresAt: number,
  secret: string,
): string {
  return core().compute_signature(slug, agentId, conversationId, expiresAt, secret);
}

export function computeSignatureWithLength(
  slug: string,
  agentId: string,
  conversationId: string,
  expiresAt: number,
  secret: string,
  sigLength: number,
): string {
  return core().compute_signature_with_length(slug, agentId, conversationId, expiresAt, secret, sigLength);
}

export function computeOrgSignature(
  slug: string,
  agentId: string,
  conversationId: string,
  orgId: string,
  expiresAt: number,
  secret: string,
): string {
  return core().compute_org_signature(slug, agentId, conversationId, orgId, expiresAt, secret);
}

export function computeOrgSignatureWithLength(
  slug: string,
  agentId: string,
  conversationId: string,
  orgId: string,
  expiresAt: number,
  secret: string,
  sigLength: number,
): string {
  return core().compute_org_signature_with_length(slug, agentId, conversationId, orgId, expiresAt, secret, sigLength);
}

export function deriveSigningKey(apiKey: string): string {
  return core().derive_signing_key(apiKey);
}


// ── Patching ─────────────────────────────────────────────────────

export function createPatch(original: string, modified: string): string {
  return core().create_patch(original, modified);
}

export function applyPatch(original: string, patchText: string): string {
  return core().apply_patch(original, patchText);
}

export function reconstructVersion(base: string, patchesJson: string, target: number): string {
  return core().reconstruct_version(base, patchesJson, target);
}

export function squashPatchesWasm(base: string, patchesJson: string): string {
  return core().squash_patches(base, patchesJson);
}

// ── Similarity (WASM-backed) ────────────────────────────────────

export function wasmTextSimilarity(a: string, b: string): number {
  return core().text_similarity(a, b);
}

export function wasmTextSimilarityNgram(a: string, b: string, n: number): number {
  return core().text_similarity_ngram(a, b, n);
}

// ── Expiration ──────────────────────────────────────────────────

export function isExpired(expiresAtMs: number): boolean {
  return core().is_expired(expiresAtMs);
}

// ── Diff ────────────────────────────────────────────────────────

export interface DiffResult {
  addedLines: number;
  removedLines: number;
  addedTokens: number;
  removedTokens: number;
}

export function computeDiff(oldText: string, newText: string): DiffResult {
  const result = core().compute_diff(oldText, newText);
  const out: DiffResult = {
    addedLines: result.added_lines,
    removedLines: result.removed_lines,
    addedTokens: result.added_tokens,
    removedTokens: result.removed_tokens,
  };
  result.free();
  return out;
}

// ── Structured Diff ────────────────────────────────────────────

/** A single line in a structured diff with type annotation and line numbers. */
export interface StructuredDiffLine {
  type: 'context' | 'added' | 'removed';
  content: string;
  oldLine: number | null;
  newLine: number | null;
}

/** Full structured diff result with interleaved lines and summary counts. */
export interface StructuredDiffResult {
  lines: StructuredDiffLine[];
  addedLineCount: number;
  removedLineCount: number;
  addedTokens: number;
  removedTokens: number;
}

/** Compute a structured line-level diff between two texts via the Rust LCS algorithm. */
export function structuredDiff(oldText: string, newText: string): StructuredDiffResult {
  const json = core().structured_diff(oldText, newText);
  return JSON.parse(json) as StructuredDiffResult;
}

// ── Multi-way Diff ──────────────────────────────────────────────

/** A single version variant at a divergent line position. */
export interface MultiDiffVariant {
  versionIndex: number;
  content: string;
}

/** One line entry in a multi-way diff result. */
export interface MultiDiffLine {
  lineNumber: number;
  /** "consensus" when all versions agree, "divergent" when versions differ,
   *  "insertion" when a version adds a line not present in the base. */
  type: 'consensus' | 'divergent' | 'insertion';
  content: string;
  /** How many versions have `content` at this position. */
  agreement: number;
  /** Total number of versions (including the base). */
  total: number;
  /** Per-version contents when type is "divergent"; empty for "consensus". */
  variants: MultiDiffVariant[];
}

/** Aggregate statistics for a multi-way diff. */
export interface MultiDiffStats {
  totalLines: number;
  consensusLines: number;
  divergentLines: number;
  consensusPercentage: number;
}

/** Full result of a multi-way diff. */
export interface MultiDiffResult {
  baseVersion: number;
  versionCount: number;
  lines: MultiDiffLine[];
  stats: MultiDiffStats;
}

/**
 * Compute per-line diff variants across N versions of a document.
 *
 * @param base - Base version content.
 * @param versions - Either an array of version strings (preferred) OR a
 *   JSON-encoded array of strings (legacy, still supported for back-compat).
 * @returns Parsed MultiDiffResult.
 * @throws Error if the Rust core returns an error object.
 */
export function multiWayDiff(base: string, versions: string | string[]): MultiDiffResult {
  const versionsJson = Array.isArray(versions) ? JSON.stringify(versions) : versions;
  const json = core().multi_way_diff_wasm(base, versionsJson);
  const parsed = JSON.parse(json) as MultiDiffResult & { error?: string };
  if (parsed.error) {
    throw new Error(`multiWayDiff failed: ${parsed.error}`);
  }
  return parsed;
}

// ── Cherry-Pick Merge ───────────────────────────────────────────

/** A single provenance entry in the cherry-pick merged output. */
export interface CherryPickProvenance {
  lineStart: number;
  lineEnd: number;
  fromVersion: number;
  fillFrom?: boolean;
}

/** Statistics for a cherry-pick merge operation. */
export interface CherryPickStats {
  totalLines: number;
  sourcesUsed: number;
  sectionsExtracted: number;
  lineRangesExtracted: number;
}

/** Return value of a cherry-pick merge operation. */
export interface CherryPickResult {
  content: string;
  provenance: CherryPickProvenance[];
  stats: CherryPickStats;
}

/**
 * Assemble document content from line ranges and sections across multiple versions.
 *
 * @param base - Base version content (index 0 if not supplied in versionsJson).
 * @param versionsJson - JSON object mapping version index strings to content strings.
 * @param selectionJson - JSON selection spec `{ sources: [...], fillFrom?: number }`.
 * @returns Parsed CherryPickResult.
 * @throws Error if the Rust core returns an error object.
 */
export function cherryPickMerge(
  base: string,
  versionsJson: string,
  selectionJson: string,
): CherryPickResult {
  const json = core().cherry_pick_merge_wasm(base, versionsJson, selectionJson);
  const parsed = JSON.parse(json) as CherryPickResult & { error?: string };
  if (parsed.error) {
    throw new Error(`cherryPickMerge failed: ${parsed.error}`);
  }
  return parsed;
}

// ── 3-Way Merge ─────────────────────────────────────────────────

/** A single conflict region from a 3-way merge. */
export interface Conflict {
  /** 1-based start line of the conflicting region in `ours`. */
  oursStart: number;
  /** 1-based end line of the conflicting region in `ours` (inclusive). */
  oursEnd: number;
  /** 1-based start line of the conflicting region in `theirs`. */
  theirsStart: number;
  /** 1-based end line of the conflicting region in `theirs` (inclusive). */
  theirsEnd: number;
  /** 1-based start line of the conflicting region in the common ancestor. */
  baseStart: number;
  /** 1-based end line of the conflicting region in the common ancestor. */
  baseEnd: number;
  /** The conflicting text from `ours`. */
  oursContent: string;
  /** The conflicting text from `theirs`. */
  theirsContent: string;
  /** The original text from the common ancestor. */
  baseContent: string;
}

/** Statistics for a 3-way merge operation. */
export interface MergeStats {
  /** Total lines in the merged output (including conflict markers). */
  totalLines: number;
  /** Number of lines accepted without conflict. */
  autoMergedLines: number;
  /** Number of distinct conflict regions. */
  conflictCount: number;
}

/** Full result of a 3-way merge operation. */
export interface ThreeWayMergeResult {
  /** The merged document content, with conflict markers where applicable. */
  merged: string;
  /** `true` when at least one conflict could not be auto-merged. */
  hasConflicts: boolean;
  /** Details of each conflict region. */
  conflicts: Conflict[];
  /** Summary statistics for the merge. */
  stats: MergeStats;
}

/**
 * Perform a 3-way merge of `base`, `ours`, and `theirs`.
 *
 * Regions modified by only one side are auto-merged.  Regions modified by
 * both sides produce conflict markers in the output:
 * ```
 * <<<<<<< ours
 * …ours content…
 * =======
 * …theirs content…
 * >>>>>>> theirs
 * ```
 *
 * @param base - Common ancestor content.
 * @param ours - Our version of the document.
 * @param theirs - Their version of the document.
 * @returns Parsed ThreeWayMergeResult.
 * @throws Error if the Rust core returns an error object.
 */
export function threeWayMerge(base: string, ours: string, theirs: string): ThreeWayMergeResult {
  const json = core().three_way_merge_wasm(base, ours, theirs);
  const parsed = JSON.parse(json) as ThreeWayMergeResult & { error?: string };
  if (parsed.error) {
    throw new Error(`threeWayMerge failed: ${parsed.error}`);
  }
  return parsed;
}

// ── Vector Normalization ────────────────────────────────────────

/**
 * L2-normalize a vector of numbers to unit length.
 *
 * Delegates to crates/llmtxt-core::normalize::l2_normalize via WASM.
 *
 * @param vecJson - JSON array of numbers, e.g. `"[3.0, 4.0]"`.
 * @returns JSON array string of normalized values, or `"[]"` on parse error.
 */
export function l2Normalize(vecJson: string): string {
  return core().l2_normalize_wasm(vecJson);
}

// ── Webhook Signing ─────────────────────────────────────────────

/**
 * Compute the HMAC-SHA256 webhook signature for a payload.
 *
 * Returns `"sha256=<hex>"` — the canonical format for the
 * `X-LLMtxt-Signature` request header.
 *
 * Delegates to crates/llmtxt-core::crypto::sign_webhook_payload.
 *
 * @param secret - The webhook signing secret.
 * @param payload - The raw request body string to sign.
 * @returns `sha256=<hex HMAC-SHA256>` or empty string on HMAC error.
 */
export function signWebhookPayload(secret: string, payload: string): string {
  return core().sign_webhook_payload(secret, payload);
}

// ── Constant-Time Comparison (S-01, T108.7) ─────────────────────

/**
 * Compare two hex-encoded digest strings in constant time.
 *
 * Use this whenever you need to compare API key hashes, HMAC signatures,
 * or any other secret-derived values. JavaScript `===` on strings is NOT
 * timing-safe and MUST NOT be used for secrets.
 *
 * Uses Node's timingSafeEqual on the same UTF-8 bytes as the Rust core.
 *
 * @param a - First hex digest string (e.g. a SHA-256 hash)
 * @param b - Second hex digest string
 * @returns `true` if and only if `a === b` in constant time
 */
export function constantTimeEqHex(a: string, b: string): boolean {
  const left = Buffer.from(a);
  const right = Buffer.from(b);
  return left.length === right.length && process.getBuiltinModule('crypto').timingSafeEqual(left, right);
}

// ── Content Hash Verification (T-02, T108.9) ─────────────────────

/**
 * Verify that `content` matches an expected SHA-256 hex hash.
 *
 * T-02: Client-side content integrity helper for the SDK.  Computes the
 * SHA-256 hash of the provided content using the portable hash helper and
 * then performs a constant-time comparison against the expected digest.
 *
 * Typical usage: after downloading a document version, call this with the
 * `content_hash` field from the server response to detect tampering in
 * transit.
 *
 * ```ts
 * import { verifyContentHash } from 'llmtxt';
 *
 * const content = await fetchDocumentContent(slug);
 * const { content_hash } = await fetchDocumentMeta(slug);
 * if (!verifyContentHash(content, content_hash)) {
 *   throw new Error('Content hash mismatch — possible tampering detected');
 * }
 * ```
 *
 * @param content      - UTF-8 document content string
 * @param expectedHash - Lowercase hex SHA-256 digest to compare against
 * @returns `true` when `sha256(content) === expectedHash` in constant time
 */
export function verifyContentHash(content: string, expectedHash: string): boolean {
  return constantTimeEqHex(hashContent(content), expectedHash);
}

// ── Cosine Similarity ───────────────────────────────────────────

/**
 * Compute cosine similarity between two embedding vectors.
 *
 * Delegates to crates/llmtxt-core::semantic::cosine_similarity_wasm.
 *
 * @param a - Embedding vector as a JSON array string, e.g. `"[1.0, 0.0]"`.
 * @param b - Embedding vector as a JSON array string.
 * @returns Cosine similarity in `[-1.0, 1.0]`, or `0.0` on invalid input.
 */
export function cosineSimilarity(aJson: string, bJson: string): number {
  return core().cosine_similarity_wasm(aJson, bJson);
}

// ── Semantic Diff ───────────────────────────────────────────────

/** How a section from version A maps to version B. */
export type SectionAlignment = 'Matched' | 'Renamed' | 'Added' | 'Removed';

/** Per-section similarity record produced by semantic diff. */
export interface SectionSimilarity {
  sectionA: string;
  sectionB: string;
  similarity: number;
  alignment: SectionAlignment;
}

/** A semantic change annotation for a matched/renamed section pair. */
export interface SemanticChange {
  /** One of: "unchanged", "rephrased", "modified", "rewritten". */
  changeType: string;
  section: string;
  similarity: number;
  description: string;
}

/** Full result of a semantic diff between two document versions. */
export interface SemanticDiffResult {
  overallSimilarity: number;
  sectionSimilarities: SectionSimilarity[];
  semanticChanges: SemanticChange[];
}

/**
 * Compute a semantic diff between two sets of pre-embedded document sections.
 *
 * @param sectionsAJson - JSON array of `{ title, content, embedding: number[] }` for version A.
 * @param sectionsBJson - JSON array of `{ title, content, embedding: number[] }` for version B.
 * @returns Parsed SemanticDiffResult.
 * @throws Error if the Rust core returns an error object.
 * @remarks Embedding-based comparison for section-level changes across document versions.
 * Use when comparing two versions of a document to find which sections changed semantically,
 * even if reworded. Requires sections to be pre-embedded (e.g. with LocalEmbeddingProvider).
 * @see semanticConsensus
 */
export function semanticDiff(sectionsAJson: string, sectionsBJson: string): SemanticDiffResult {
  const json = core().semantic_diff_wasm(sectionsAJson, sectionsBJson);
  const parsed = JSON.parse(json) as SemanticDiffResult & { error?: string };
  if (parsed.error) {
    throw new Error(`semanticDiff failed: ${parsed.error}`);
  }
  return parsed;
}

// ── RBAC ────────────────────────────────────────────────────────

/**
 * Return the permissions for a document role as a JSON array of strings.
 *
 * Delegates to crates/llmtxt-core::rbac::role_permissions via WASM.
 *
 * @param role - One of `"owner"`, `"editor"`, `"viewer"`.
 * @returns JSON array string, e.g. `'["read","write","approve"]'`. Returns `"[]"` for unknown roles.
 */
export function rolePermissions(role: string): string {
  return core().role_permissions(role);
}

/**
 * Check whether a document role has a specific permission.
 *
 * Delegates to crates/llmtxt-core::rbac::role_has_permission via WASM.
 *
 * @param role - One of `"owner"`, `"editor"`, `"viewer"`.
 * @param permission - One of `"read"`, `"write"`, `"delete"`, `"manage"`, `"approve"`.
 * @returns `true` when the role grants that permission.
 */
export function roleHasPermission(role: string, permission: string): boolean {
  return core().role_has_permission(role, permission);
}

// ── Slug Generation ─────────────────────────────────────────────

/**
 * Convert a collection or document name to a URL-safe slug.
 *
 * Delegates to crates/llmtxt-core::slugify::slugify via WASM.
 *
 * @param name - The raw name to slugify.
 * @returns A lowercase, hyphen-separated slug (max 80 chars).
 *
 * @example
 * ```ts
 * slugify('Hello World'); // "hello-world"
 * slugify('My Collection 2024'); // "my-collection-2024"
 * ```
 */
export function slugify(name: string): string {
  return core().slugify(name);
}

// ── Semantic Consensus ──────────────────────────────────────────

/** A cluster of reviewers whose embeddings are mutually similar. */
export interface ReviewCluster {
  members: string[];
  avgSimilarity: number;
}

/** Result of semantic consensus evaluation across a set of reviews. */
export interface SemanticConsensusResult {
  consensus: boolean;
  agreementScore: number;
  clusters: ReviewCluster[];
  outliers: string[];
}

/**
 * Evaluate semantic consensus across a set of pre-embedded reviews.
 *
 * @param reviewsJson - JSON array of `{ reviewerId, content, embedding: number[] }`.
 * @param threshold - Cosine similarity threshold for clustering (e.g. 0.80).
 * @returns Parsed SemanticConsensusResult.
 * @throws Error if the Rust core returns an error object.
 * @example
 * ```ts
 * // Embed reviews first (e.g. with LocalEmbeddingProvider)
 * const reviews = [
 *   { reviewerId: 'agent-1', content: 'This API is well-designed.', embedding: [...] },
 *   { reviewerId: 'agent-2', content: 'The API design is excellent.', embedding: [...] },
 * ];
 *
 * const result = semanticConsensus(JSON.stringify(reviews), 0.80);
 * if (result.consensus) {
 *   console.log('Agreement found:', result.agreementScore);
 * }
 * ```
 */
export function semanticConsensus(
  reviewsJson: string,
  threshold: number,
): SemanticConsensusResult {
  const json = core().semantic_consensus_wasm(reviewsJson, threshold);
  const parsed = JSON.parse(json) as SemanticConsensusResult & { error?: string };
  if (parsed.error) {
    throw new Error(`semanticConsensus failed: ${parsed.error}`);
  }
  return parsed;
}

/**
 * Auto-detect whether a string is JSON, markdown, or plain text.
 *
 * Delegates to crates/llmtxt-core::validation::detect_format.
 *
 * @param content - The string to inspect.
 * @returns `"json"`, `"markdown"`, or `"text"`.
 */
export function detectFormat(content: string): 'json' | 'markdown' | 'text' {
  return core().detect_format(content) as 'json' | 'markdown' | 'text';
}

/**
 * Check for binary content (control chars 0x00–0x08) in the first 8 KB.
 *
 * Delegates to crates/llmtxt-core::validation::contains_binary_content.
 */
export function containsBinaryContent(content: string): boolean {
  return core().contains_binary_content(content);
}

/**
 * Find the 1-based line number of the first line exceeding max_chars.
 * Returns 0 if no overlong line exists.
 *
 * Delegates to crates/llmtxt-core::validation::find_overlong_line.
 */
export function findOverlongLine(content: string, maxChars: number): number {
  return core().find_overlong_line(content, maxChars);
}

export * from './content-tools.js';

// ── TF-IDF Embeddings (WASM-backed, T125) ───────────────────────

/**
 * Embed a single text using TF-IDF into a float vector.
 *
 * Delegates to crates/llmtxt-core::tfidf::tfidf_embed_wasm.
 *
 * @param text - Input text.
 * @param dim - Output dimensionality (default 256, matching LocalEmbeddingProvider).
 * @returns Array of float32 values, L2-normalized.
 */
export function tfidfEmbed(text: string, dim = 256): number[] {
  return JSON.parse(core().tfidf_embed_wasm(text, dim)) as number[];
}

/**
 * Embed a batch of texts using TF-IDF with shared IDF weighting.
 *
 * This matches the `LocalEmbeddingProvider.embed()` TypeScript implementation
 * exactly — IDF is computed across the entire batch, not per-document.
 *
 * Delegates to crates/llmtxt-core::tfidf::tfidf_embed_batch_wasm.
 *
 * @param texts - Array of input strings.
 * @param dim - Output dimensionality (default 256).
 * @returns Array of float32 arrays, each L2-normalized.
 */
export function tfidfEmbedBatch(texts: string[], dim = 256): number[][] {
  return JSON.parse(core().tfidf_embed_batch_wasm(JSON.stringify(texts), dim)) as number[][];
}
