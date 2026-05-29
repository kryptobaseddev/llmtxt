/**
 * Backend — portable interface for all LLMtxt persistence and coordination operations.
 *
 * Every method in this interface MUST be implemented by both LocalBackend and
 * RemoteBackend. LocalBackend provides offline-first SQLite + in-process EventEmitter
 * semantics. RemoteBackend delegates to a running api.llmtxt.my instance via HTTP/WS.
 *
 * Consumers MUST NOT import directly from LocalBackend or RemoteBackend unless they
 * intend to use backend-specific features. All portable code SHOULD depend on this
 * interface only.
 *
 * @see docs/specs/backend-interface.md for RFC 2119 specification
 * @module
 */

import type { DocumentState, StateTransition } from '../sdk/lifecycle.js';
import type { VersionEntry } from '../sdk/versions.js';
import type { Review, ApprovalPolicy, ApprovalResult } from '../sdk/consensus.js';

// Re-export imported types for convenience of Backend implementors
export type { DocumentState, StateTransition } from '../sdk/lifecycle.js';
export type { VersionEntry } from '../sdk/versions.js';
export type { Review, ApprovalPolicy, ApprovalResult } from '../sdk/consensus.js';

// ── Config ─────────────────────────────────────────────────────

/**
 * Configuration for a Backend instance.
 *
 * BackendConfig is passed to the backend constructor. LocalBackend uses
 * storagePath + identityPath; RemoteBackend uses baseUrl + apiKey.
 */
export interface BackendConfig {
  /**
   * Directory where the backend stores its data.
   * For LocalBackend: SQLite DB and large content blobs live here.
   * Defaults to '.llmtxt' relative to the working directory.
   */
  storagePath?: string;

  /**
   * Path to the agent identity keypair JSON file.
   * Defaults to <storagePath>/identity.json.
   */
  identityPath?: string;

  /**
   * Base URL of a remote LLMtxt API instance.
   * Required for RemoteBackend. MUST include scheme (https://).
   */
  baseUrl?: string;

  /**
   * API key for authenticating with the remote instance.
   * Used by RemoteBackend in the Authorization header.
   */
  apiKey?: string;

  /**
   * SQLite WAL mode. Defaults to true.
   * Only relevant for LocalBackend.
   */
  wal?: boolean;

  /**
   * Lease reaper interval in milliseconds. Defaults to 10_000.
   * Only relevant for LocalBackend.
   */
  leaseReaperIntervalMs?: number;

  /**
   * Presence TTL in milliseconds. Defaults to 30_000.
   * Only relevant for LocalBackend.
   */
  presenceTtlMs?: number;

  /**
   * Absolute path to a pre-downloaded crsqlite native extension (.so / .dylib /
   * .dll). When supplied, LocalBackend uses this path instead of resolving the
   * extension via @vlcn.io/crsqlite. Useful in air-gapped or bundled
   * environments where the install-time binary download is not possible.
   *
   * DR-P2-01: If absent, LocalBackend attempts to resolve the path from the
   * @vlcn.io/crsqlite optional peer dependency. If neither is available,
   * LocalBackend opens without cr-sqlite (hasCRR = false, no crash).
   */
  crsqliteExtPath?: string;

  /**
   * When true, LocalBackend.open() throws if cr-sqlite (CRR sync) is
   * unavailable — instead of silently degrading to local-only mode. Set this in
   * any deployment that depends on sync, so a missing / corrupted / ABI-
   * mismatched extension surfaces loudly at open() rather than as silent total
   * sync loss.
   *
   * Defaults to false to preserve the DR-P2-01 graceful-degradation escape
   * hatch: when the cr-sqlite extension cannot be loaded at all (not installed,
   * or no prebuilt binary for this platform), LocalBackend opens in local-only
   * mode (hasCRR = false) with a loud warning.
   *
   * IMPORTANT: This flag only governs CLEAN ABSENCE. A cr-sqlite extension that
   * LOADS but then fails to activate CRR (crsql_as_crr throws, or
   * crsql_db_version() is unavailable afterward) is ALWAYS a hard error
   * regardless of this flag — a half-activated CRR layer is never silently
   * accepted, because it is an undetected partial loss of sync.
   */
  crsqliteRequired?: boolean;

  // ── Blob storage config ──────────────────────────────────────

  /**
   * Maximum blob size in bytes. Defaults to 100 * 1024 * 1024 (100 MB).
   */
  maxBlobSizeBytes?: number;

  /**
   * Blob storage mode for PostgresBackend.
   * 's3' uses S3/R2 object storage (default).
   * 'pg-lo' uses PostgreSQL large objects.
   */
  blobStorageMode?: 's3' | 'pg-lo';

  /** S3/R2 endpoint URL (e.g. "https://s3.us-east-1.amazonaws.com"). */
  s3Endpoint?: string;

  /** S3/R2 bucket name. Required when blobStorageMode = 's3'. */
  s3Bucket?: string;

  /** S3/R2 region (e.g. "us-east-1"). */
  s3Region?: string;

  /** S3/R2 access key ID. */
  s3AccessKeyId?: string;

  /** S3/R2 secret access key. */
  s3SecretAccessKey?: string;
}

// ── Document types ─────────────────────────────────────────────

/** A stored document record. */
export interface Document {
  /** Unique document identifier (nanoid). */
  id: string;
  /** URL-safe slug derived from the title. Unique per backend. */
  slug: string;
  /** Human-readable document title. */
  title: string;
  /** Current lifecycle state. */
  state: DocumentState;
  /** Agent that created the document. */
  createdBy: string;
  /** Creation timestamp (ms since epoch). */
  createdAt: number;
  /** Last modified timestamp (ms since epoch). */
  updatedAt: number;
  /** Current version count. */
  versionCount: number;
  /** Arbitrary metadata labels. */
  labels?: string[];
}

/** Parameters for creating a document. */
export interface CreateDocumentParams {
  title: string;
  createdBy: string;
  labels?: string[];
  /** If supplied, slug is used as-is instead of being derived from title. */
  slug?: string;
}

/** Parameters for listing documents. */
export interface ListDocumentsParams {
  /** Cursor for pagination (document id). */
  cursor?: string;
  /** Maximum number of results. Defaults to 20. */
  limit?: number;
  /** Filter by state. */
  state?: DocumentState;
  /** Filter by creator. */
  createdBy?: string;
}

/** Paginated list result. */
export interface ListResult<T> {
  items: T[];
  /** Cursor to pass for the next page, or null if no more results. */
  nextCursor: string | null;
}

// ── Version types ───────────────────────────────────────────────

/** Parameters for publishing a new version. */
export interface PublishVersionParams {
  documentId: string;
  /** Full content of this version (before patching). */
  content: string;
  /** Unified diff patch text from previous version. Empty string for v1. */
  patchText: string;
  /** Agent creating this version. */
  createdBy: string;
  /** One-line description of the change. */
  changelog: string;
}

/** Parameters for transitioning a document's lifecycle state. */
export interface TransitionParams {
  documentId: string;
  to: DocumentState;
  changedBy: string;
  reason?: string;
}

// ── Event log types ─────────────────────────────────────────────

/** A single document event entry. */
export interface DocumentEvent {
  id: string;
  documentId: string;
  type: string;
  agentId: string;
  payload: Record<string, unknown>;
  createdAt: number;
}

/** Parameters for appending an event. */
export interface AppendEventParams {
  documentId: string;
  type: string;
  agentId: string;
  payload?: Record<string, unknown>;
}

/** Parameters for querying events. */
export interface QueryEventsParams {
  documentId: string;
  /** Filter by event type. */
  type?: string;
  /** Return events after this cursor (event id). */
  since?: string;
  /** Maximum results. Defaults to 50. */
  limit?: number;
}

// ── CRDT types ──────────────────────────────────────────────────

/** A CRDT update payload for a document section. */
export interface CrdtUpdate {
  documentId: string;
  sectionKey: string;
  /** Yjs binary update encoded as base64. */
  updateBase64: string;
  agentId: string;
  createdAt: number;
}

/** Current CRDT state for a section. */
export interface CrdtState {
  documentId: string;
  sectionKey: string;
  /** Serialized Yjs state vector as base64. */
  stateVectorBase64: string;
  /** Current merged document state as base64. */
  snapshotBase64: string;
  updatedAt: number;
}

// ── Lease types ─────────────────────────────────────────────────

/** A distributed lock / lease record. */
export interface Lease {
  id: string;
  /** Resource being locked (e.g. 'document:abc123'). */
  resource: string;
  /** Agent holding the lease. */
  holder: string;
  /** Expiry timestamp (ms since epoch). 0 = never expires. */
  expiresAt: number;
  acquiredAt: number;
}

/** Parameters for acquiring a lease. */
export interface AcquireLeaseParams {
  resource: string;
  holder: string;
  /** Lease TTL in milliseconds. */
  ttlMs: number;
}

// ── Presence types ──────────────────────────────────────────────

/** A presence record for an agent viewing a document. */
export interface PresenceEntry {
  agentId: string;
  documentId: string;
  /** Agent metadata (cursor position, color, etc.). */
  meta?: Record<string, unknown>;
  lastSeen: number;
  /** Expiry timestamp (ms since epoch). */
  expiresAt: number;
}

// ── Scratchpad types ────────────────────────────────────────────

/** A scratchpad message entry. */
export interface ScratchpadMessage {
  id: string;
  /** Recipient agent id. */
  toAgentId: string;
  /** Sender agent id. */
  fromAgentId: string;
  payload: Record<string, unknown>;
  createdAt: number;
  /** Expiry (ms since epoch). 0 = never expires. */
  exp: number;
}

/** Parameters for sending a scratchpad message. */
export interface SendScratchpadParams {
  toAgentId: string;
  fromAgentId: string;
  payload: Record<string, unknown>;
  /** TTL in ms. 0 = never expires. Defaults to 24h. */
  ttlMs?: number;
}

// ── A2A types ───────────────────────────────────────────────────

/** An A2A (Agent-to-Agent) inbox message. */
export interface A2AMessage {
  id: string;
  /** Recipient agent id. */
  toAgentId: string;
  /** Ed25519-signed envelope JSON string. */
  envelopeJson: string;
  createdAt: number;
  /** Expiry (ms since epoch). 0 = never expires. */
  exp: number;
}

// ── Search types ────────────────────────────────────────────────

/** A single semantic search result. */
export interface SearchResult {
  documentId: string;
  slug: string;
  title: string;
  /** Cosine similarity score in [0, 1]. */
  score: number;
  /** Matching snippet (optional). */
  snippet?: string;
}

/** Parameters for semantic search. */
export interface SearchParams {
  query: string;
  /** Maximum results. Defaults to 10. */
  topK?: number;
  /** Minimum similarity score (0–1). Defaults to 0.0. */
  minScore?: number;
}

// ── Identity types ──────────────────────────────────────────────

/** A registered agent public key record. */
export interface AgentPubkeyRecord {
  agentId: string;
  /** Hex-encoded Ed25519 public key. */
  pubkeyHex: string;
  label?: string;
  createdAt: number;
  /** If set, this key has been revoked. */
  revokedAt?: number;
}

// ── Blob error classes ─────────────────────────────────────────
// Re-exported from core/errors.ts as the canonical location.
export {
  BlobTooLargeError,
  BlobNameInvalidError,
  BlobCorruptError,
  BlobNotFoundError,
  BlobAccessDeniedError,
} from './errors.js';

// ── Sub-interfaces ──────────────────────────────────────────────

// ── Blob types ─────────────────────────────────────────────────

/** Parameters for attaching a blob to a document. */
export interface AttachBlobParams {
  /** Document slug the blob is attached to. */
  docSlug: string;
  /** User-visible attachment name (e.g. "diagram.png"). */
  name: string;
  /** MIME content type. */
  contentType: string;
  /** Raw binary data. */
  data: Buffer | Uint8Array;
  /** Agent performing the upload. */
  uploadedBy: string;
}

/** A stored blob attachment record. */
export interface BlobAttachment {
  id: string;
  docSlug: string;
  blobName: string;
  hash: string;           // SHA-256 hex
  size: number;
  contentType: string;
  uploadedBy: string;
  uploadedAt: number;     // unix ms
}

/** Result of fetching a blob. */
export interface BlobData extends BlobAttachment {
  /** Raw blob bytes. Only present when fetched with includeData=true. */
  data?: Buffer;
}

/** Changeset blob reference (bytes omitted — lazy pull). */
export interface BlobRef {
  blobName: string;
  hash: string;
  size: number;
  contentType: string;
  uploadedBy: string;
  uploadedAt: number;
}

/** Blob storage and retrieval operations. */
export interface BlobOps {
  /**
   * Attach a binary blob to a document.
   *
   * MUST compute SHA-256 hash of data and use it as the storage key.
   * MUST validate the attachment name via llmtxt-core blob_name_validate.
   * MUST enforce maxBlobSizeBytes (default 100MB).
   * MUST apply LWW: if a blob with the same name already exists on the document,
   *   it is soft-deleted and the new record becomes active.
   * MUST NOT store duplicate bytes when hash already exists in the store
   *   (content-addressed dedup within the same backend instance).
   * MUST return the new BlobAttachment record.
   */
  attachBlob(params: AttachBlobParams): Promise<BlobAttachment>;

  /**
   * Retrieve a blob attachment, optionally including bytes.
   *
   * MUST return null (not throw) if blobName is not attached to the document.
   * MUST verify hash on read when includeData=true. Return BlobCorruptError if mismatch.
   * Default: includeData = false (manifest metadata only).
   */
  getBlob(
    docSlug: string,
    blobName: string,
    opts?: { includeData?: boolean }
  ): Promise<BlobData | null>;

  /**
   * List all active (non-deleted) blob attachments for a document.
   *
   * MUST return an empty array (not throw) when no blobs are attached.
   * MUST NOT include bytes (manifest metadata only).
   */
  listBlobs(docSlug: string): Promise<BlobAttachment[]>;

  /**
   * Detach (soft-delete) a named blob from a document.
   *
   * MUST return false (not throw) if no active attachment with blobName exists.
   * MUST set deleted_at = now(). Actual byte storage is NOT cleaned up
   *   (orphan collection is a deferred concern).
   * MUST NOT affect other documents sharing the same blob hash.
   */
  detachBlob(docSlug: string, blobName: string, detachedBy: string): Promise<boolean>;

  /**
   * Fetch blob bytes by hash directly (used during lazy sync pull).
   *
   * MUST return null if no blob with this hash exists in the store.
   * MUST verify hash on return.
   * This method bypasses the manifest and is used by the sync layer.
   */
  fetchBlobByHash(hash: string): Promise<Buffer | null>;
}

/** Document CRUD operations. */
export interface DocumentOps {
  /**
   * Create a new document.
   * MUST generate a unique slug from the title if not provided.
   */
  createDocument(params: CreateDocumentParams): Promise<Document>;

  /**
   * Retrieve a document by its id.
   * MUST return null (not throw) when the document does not exist.
   */
  getDocument(id: string): Promise<Document | null>;

  /**
   * Retrieve a document by its slug.
   * MUST return null (not throw) when the document does not exist.
   */
  getDocumentBySlug(slug: string): Promise<Document | null>;

  /**
   * List documents with optional filtering and cursor-based pagination.
   */
  listDocuments(params?: ListDocumentsParams): Promise<ListResult<Document>>;

  /**
   * Delete a document and all associated data.
   * MUST return false (not throw) if the document does not exist.
   */
  deleteDocument(id: string): Promise<boolean>;
}

/** Version stack operations. */
export interface VersionOps {
  /**
   * Publish a new version of a document.
   * MUST compute and store the content hash via llmtxt-core hash_content.
   * MUST increment the document's versionCount.
   */
  publishVersion(params: PublishVersionParams): Promise<VersionEntry>;

  /**
   * Retrieve a version entry by document id and version number.
   * MUST return null when the version does not exist.
   */
  getVersion(documentId: string, versionNumber: number): Promise<VersionEntry | null>;

  /**
   * List all version entries for a document in ascending order.
   */
  listVersions(documentId: string): Promise<VersionEntry[]>;

  /**
   * Transition a document's lifecycle state.
   * MUST validate the transition via sdk/lifecycle.ts validateTransition.
   * MUST return an error result (not throw) for invalid transitions.
   */
  transitionVersion(params: TransitionParams): Promise<{
    success: boolean;
    error?: string;
    document?: Document;
  }>;
}

/** BFT approval operations. */
export interface ApprovalOps {
  /**
   * Submit a signed approval (or rejection) for a document version.
   * MUST verify the Ed25519 signature before persisting.
   * MUST reject duplicate approvals from the same reviewer.
   */
  submitSignedApproval(params: {
    documentId: string;
    versionNumber: number;
    reviewerId: string;
    status: 'APPROVED' | 'REJECTED';
    reason?: string;
    /** Base64-encoded Ed25519 signature over canonical approval payload. */
    signatureBase64: string;
  }): Promise<{ success: boolean; error?: string; result?: ApprovalResult }>;

  /**
   * Get current approval progress for a document version.
   */
  getApprovalProgress(
    documentId: string,
    versionNumber: number
  ): Promise<ApprovalResult>;

  /**
   * Get or set the approval policy for a document.
   */
  getApprovalPolicy(documentId: string): Promise<ApprovalPolicy>;
  setApprovalPolicy(documentId: string, policy: ApprovalPolicy): Promise<void>;
}

/** Document event log operations. */
export interface EventOps {
  /**
   * Append an event to a document's event log.
   * MUST emit the event on the local bus for subscribeStream consumers.
   */
  appendEvent(params: AppendEventParams): Promise<DocumentEvent>;

  /**
   * Query the event log for a document with optional filtering.
   */
  queryEvents(params: QueryEventsParams): Promise<ListResult<DocumentEvent>>;

  /**
   * Subscribe to the event stream for a document.
   * MUST return an AsyncIterable that yields events as they are appended.
   * MUST clean up listeners when the consumer calls .return() or the iterator is GC'd.
   * LocalBackend uses in-process EventEmitter; RemoteBackend uses SSE.
   */
  subscribeStream(documentId: string): AsyncIterable<DocumentEvent>;
}

/** CRDT section operations. */
export interface CrdtOps {
  /**
   * Apply a Yjs binary update to a document section.
   * MUST merge via llmtxt-core WASM merge_updates.
   * MUST persist the raw update and update the section snapshot.
   */
  applyCrdtUpdate(params: {
    documentId: string;
    sectionKey: string;
    updateBase64: string;
    agentId: string;
  }): Promise<CrdtState>;

  /**
   * Get the current CRDT state for a section.
   * MUST return null when no state exists for the section.
   */
  getCrdtState(documentId: string, sectionKey: string): Promise<CrdtState | null>;

  /**
   * Subscribe to CRDT updates for a document section.
   * LocalBackend uses in-process EventEmitter; RemoteBackend uses WS.
   */
  subscribeSection(
    documentId: string,
    sectionKey: string
  ): AsyncIterable<CrdtUpdate>;
}

/** Distributed lease operations. */
export interface LeaseOps {
  /**
   * Acquire a lease on a resource.
   * MUST fail (return null) if a non-expired lease exists for a different holder.
   * MUST succeed (return existing) if the same holder re-acquires.
   */
  acquireLease(params: AcquireLeaseParams): Promise<Lease | null>;

  /**
   * Renew an existing lease, extending its TTL.
   * MUST return null if the lease does not exist or is held by a different agent.
   */
  renewLease(resource: string, holder: string, ttlMs: number): Promise<Lease | null>;

  /**
   * Release a lease immediately.
   * MUST return false if the lease does not exist or holder mismatch.
   */
  releaseLease(resource: string, holder: string): Promise<boolean>;

  /**
   * Get the current lease for a resource.
   * Returns null if no active lease exists.
   */
  getLease(resource: string): Promise<Lease | null>;
}

/** Presence (real-time who-is-viewing) operations. */
export interface PresenceOps {
  /**
   * Join or update presence for an agent on a document.
   * Presence is NOT persisted across restarts — in-memory only.
   */
  joinPresence(
    documentId: string,
    agentId: string,
    meta?: Record<string, unknown>
  ): Promise<PresenceEntry>;

  /**
   * Remove an agent from a document's presence.
   */
  leavePresence(documentId: string, agentId: string): Promise<void>;

  /**
   * List all non-expired presence entries for a document.
   */
  listPresence(documentId: string): Promise<PresenceEntry[]>;

  /**
   * Refresh the lastSeen timestamp for an agent's presence.
   */
  heartbeatPresence(documentId: string, agentId: string): Promise<void>;
}

/** Scratchpad ephemeral message operations. */
export interface ScratchpadOps {
  /**
   * Send a scratchpad message to an agent.
   * Default TTL is 24 hours. exp=0 means never expires.
   */
  sendScratchpad(params: SendScratchpadParams): Promise<ScratchpadMessage>;

  /**
   * Poll scratchpad messages for an agent.
   * MUST only return non-expired messages.
   * MUST treat exp=0 entries as never-expired.
   */
  pollScratchpad(agentId: string, limit?: number): Promise<ScratchpadMessage[]>;

  /**
   * Delete scratchpad messages for an agent (after consumption).
   */
  deleteScratchpadMessage(id: string, agentId: string): Promise<boolean>;
}

/** A2A (Agent-to-Agent) inbox operations. */
export interface A2AOps {
  /**
   * Deliver a signed A2A message to an agent's inbox.
   * MUST verify the sender's Ed25519 signature before persisting.
   * Default TTL is 48 hours.
   */
  sendA2AMessage(params: {
    toAgentId: string;
    envelopeJson: string;
    ttlMs?: number;
  }): Promise<{ success: boolean; error?: string; message?: A2AMessage }>;

  /**
   * Poll messages from an agent's inbox.
   * MUST only return non-expired messages.
   * @param agentId  Recipient agent ID
   * @param limit    Max messages to return (default 50, max 500)
   * @param since    Only return messages with receivedAt > since (unix ms)
   * @param order    Sort order: 'desc' (newest first, default) or 'asc' (oldest first)
   */
  pollA2AInbox(agentId: string, limit?: number, since?: number, order?: 'asc' | 'desc'): Promise<A2AMessage[]>;

  /**
   * Delete a message from an agent's inbox.
   */
  deleteA2AMessage(id: string, agentId: string): Promise<boolean>;
}

/** Semantic search operations. */
export interface SearchOps {
  /**
   * Index a document version for semantic search.
   * MUST compute an embedding vector and store it.
   * SHOULD degrade gracefully when onnxruntime-node is not installed.
   */
  indexDocument(documentId: string, content: string): Promise<void>;

  /**
   * Perform semantic search across indexed documents.
   * MUST return results sorted by cosine similarity descending.
   * SHOULD return empty array (not throw) when embedding model is unavailable.
   */
  search(params: SearchParams): Promise<SearchResult[]>;
}

/** Agent identity and pubkey registry operations. */
export interface IdentityOps {
  /**
   * Register an agent's public key.
   * MUST be idempotent — registering the same key twice MUST NOT error.
   */
  registerAgentPubkey(
    agentId: string,
    pubkeyHex: string,
    label?: string
  ): Promise<AgentPubkeyRecord>;

  /**
   * Look up an agent's registered public key.
   * MUST return null when the agent has no registered key.
   */
  lookupAgentPubkey(agentId: string): Promise<AgentPubkeyRecord | null>;

  /**
   * List all active (non-revoked) public key records.
   * SHOULD support optional userId filter when the backend tracks ownership.
   */
  listAgentPubkeys(userId?: string): Promise<AgentPubkeyRecord[]>;

  /**
   * Revoke an agent's public key.
   * MUST set revokedAt on the key record.
   */
  revokeAgentPubkey(agentId: string, pubkeyHex: string): Promise<boolean>;

  /**
   * Record a signature nonce to prevent replay attacks.
   * MUST fail if the nonce has already been recorded.
   */
  recordSignatureNonce(agentId: string, nonce: string, ttlMs?: number): Promise<boolean>;

  /**
   * Check whether a nonce has already been used.
   */
  hasNonceBeenUsed(agentId: string, nonce: string): Promise<boolean>;
}

// ── Contributor types ───────────────────────────────────────────

/** A contributor record tracking per-agent token attribution. */
export interface ContributorRecord {
  documentId: string;
  agentId: string;
  /** Net token contribution (positive = added, negative = removed). */
  netTokens: number;
  /** Number of versions this agent has contributed. */
  versionCount: number;
  lastContributedAt: number;
}

// ── Collection types ────────────────────────────────────────────

/** A named collection of documents. */
export interface Collection {
  id: string;
  slug: string;
  name: string;
  description?: string;
  ownerId: string;
  createdAt: number;
  updatedAt: number;
  /** Ordered list of document slugs in this collection. */
  documentSlugs: string[];
}

/** Parameters for creating a collection. */
export interface CreateCollectionParams {
  name: string;
  description?: string;
  ownerId: string;
  slug?: string;
}

/** Parameters for listing collections. */
export interface ListCollectionsParams {
  ownerId?: string;
  cursor?: string;
  limit?: number;
}

/** Export format for a collection. */
export interface CollectionExport {
  collection: Collection;
  documents: Document[];
  exportedAt: number;
}

// ── Document link types ─────────────────────────────────────────

/** A directed link between two documents. */
export interface DocumentLink {
  id: string;
  sourceDocumentId: string;
  targetDocumentId: string;
  /** Optional link label (e.g., 'references', 'extends'). */
  label?: string;
  createdAt: number;
}

/** Parameters for creating a document link. */
export interface CreateDocLinkParams {
  sourceDocumentId: string;
  targetDocumentId: string;
  label?: string;
}

/** Global knowledge graph result. */
export interface GraphResult {
  nodes: Array<{ id: string; slug: string; title: string; state: string }>;
  edges: Array<{ source: string; target: string; label?: string }>;
}

// ── Webhook types ───────────────────────────────────────────────

/** A webhook registration. */
export interface Webhook {
  id: string;
  ownerId: string;
  url: string;
  /** HMAC signing secret (hex). */
  secret: string;
  /** Subscribed event types. */
  events: string[];
  enabled: boolean;
  createdAt: number;
  updatedAt: number;
}

/** Parameters for creating a webhook. */
export interface CreateWebhookParams {
  ownerId: string;
  url: string;
  secret?: string;
  events: string[];
}

/** Result of a webhook test delivery. */
export interface WebhookTestResult {
  webhookId: string;
  delivered: boolean;
  statusCode?: number;
  responseBody?: string;
  durationMs: number;
}

// ── Signed URL types ─────────────────────────────────────────────

/** A time-limited signed access token for a document. */
export interface SignedUrl {
  token: string;
  documentId: string;
  /** Expiry timestamp (ms since epoch). 0 = never expires. */
  expiresAt: number;
  /** Permission granted by this token. */
  permission: 'read' | 'write';
  createdAt: number;
}

/** Parameters for creating a signed URL. */
export interface CreateSignedUrlParams {
  documentId: string;
  /** TTL in milliseconds. 0 = never expires. Defaults to 24 hours. */
  ttlMs?: number;
  permission?: 'read' | 'write';
}

// ── Access control types ────────────────────────────────────────

/** Document visibility level. */
export type DocumentVisibility = 'public' | 'private' | 'org';

/** A role grant entry. */
export interface RoleGrant {
  userId: string;
  role: 'viewer' | 'editor' | 'approver' | 'owner';
  grantedAt: number;
}

/** The full access control list for a document. */
export interface AccessControlList {
  documentId: string;
  visibility: DocumentVisibility;
  grants: RoleGrant[];
}

/** Parameters for granting access. */
export interface GrantAccessParams {
  userId: string;
  role: 'viewer' | 'editor' | 'approver' | 'owner';
}

// ── Organization types ──────────────────────────────────────────

/** An organization grouping users and documents. */
export interface Organization {
  id: string;
  slug: string;
  name: string;
  ownerId: string;
  createdAt: number;
  updatedAt: number;
}

/** Parameters for creating an organization. */
export interface CreateOrgParams {
  name: string;
  ownerId: string;
  slug?: string;
}

// ── API key types ───────────────────────────────────────────────

/** An API key record (secret never returned after creation). */
export interface ApiKey {
  id: string;
  userId: string;
  name: string;
  /** Key prefix for display (first 8 chars of hash). Never the full secret. */
  prefix: string;
  createdAt: number;
  /** If set, this key has been revoked. */
  revokedAt?: number;
}

/** Parameters for creating an API key. */
export interface CreateApiKeyParams {
  userId: string;
  name: string;
}

/** Full API key including secret — only returned at creation time. */
export interface ApiKeyWithSecret extends ApiKey {
  /** The full API key secret. Shown ONCE at creation; store securely. */
  secret: string;
}

// ── BFT chain types ─────────────────────────────────────────────

/** An entry in the tamper-evident approval chain. */
export interface ApprovalChainEntry {
  approvalId: string;
  reviewerId: string;
  status: 'APPROVED' | 'REJECTED';
  atVersion: number;
  timestamp: number;
  chainHash: string;
  prevChainHash: string | null;
  sigHex?: string;
}

/** Result of verifying the approval chain for a document. */
export interface ApprovalChainResult {
  valid: boolean;
  length: number;
  firstInvalidAt: number | null;
  entries: ApprovalChainEntry[];
}

// ── Sub-interfaces (new domains) ────────────────────────────────

/** Contributor attribution operations. */
export interface ContributorOps {
  /**
   * List all contributors for a document, ordered by net token contribution.
   * MUST return an empty array (not throw) when no contributors exist.
   */
  listContributors(documentId: string): Promise<ContributorRecord[]>;
}

/** BFT consensus chain operations. */
export interface BftOps {
  /**
   * Retrieve the tamper-evident approval chain for a document.
   * MUST verify each chain link and report the first invalid position.
   * MUST return an empty chain (not throw) when no approvals exist.
   */
  getApprovalChain(documentId: string): Promise<ApprovalChainResult>;
}

/** Collection CRUD and membership operations. */
export interface CollectionOps {
  /**
   * Create a new collection.
   * MUST generate a unique slug from the name if not provided.
   */
  createCollection(params: CreateCollectionParams): Promise<Collection>;

  /**
   * Retrieve a collection by slug.
   * MUST return null (not throw) when the collection does not exist.
   */
  getCollection(slug: string): Promise<Collection | null>;

  /**
   * List collections with optional owner filter and pagination.
   */
  listCollections(params?: ListCollectionsParams): Promise<ListResult<Collection>>;

  /**
   * Add a document to a collection at an optional position.
   * MUST be idempotent — adding the same document twice MUST NOT error.
   */
  addDocToCollection(collectionSlug: string, documentSlug: string, position?: number): Promise<void>;

  /**
   * Remove a document from a collection.
   * MUST return false (not throw) when the document is not in the collection.
   */
  removeDocFromCollection(collectionSlug: string, documentSlug: string): Promise<boolean>;

  /**
   * Reorder documents in a collection.
   * MUST accept the full ordered list of document slugs as the new order.
   */
  reorderCollection(collectionSlug: string, orderedSlugs: string[]): Promise<void>;

  /**
   * Export a collection with all its documents' latest versions.
   */
  exportCollection(collectionSlug: string): Promise<CollectionExport>;
}

/** Cross-document link and graph operations. */
export interface CrossDocOps {
  /**
   * Create a directed link between two documents.
   * MUST be idempotent — duplicate links SHOULD be deduplicated.
   */
  createDocumentLink(params: CreateDocLinkParams): Promise<DocumentLink>;

  /**
   * Get all links originating from or pointing to a document.
   */
  getDocumentLinks(documentId: string): Promise<DocumentLink[]>;

  /**
   * Delete a document link.
   * MUST return false (not throw) if the link does not exist.
   */
  deleteDocumentLink(documentId: string, linkId: string): Promise<boolean>;

  /**
   * Get the global document knowledge graph.
   * SHOULD limit results for large backends (e.g., max 500 nodes).
   */
  getGlobalGraph(params?: { maxNodes?: number }): Promise<GraphResult>;
}

/** Webhook registration and delivery operations. */
export interface WebhookOps {
  /**
   * Register a new webhook endpoint.
   * MUST generate a signing secret if not provided.
   */
  createWebhook(params: CreateWebhookParams): Promise<Webhook>;

  /**
   * List webhooks owned by a user.
   */
  listWebhooks(userId: string): Promise<Webhook[]>;

  /**
   * Delete a webhook.
   * MUST verify ownership before deletion.
   * MUST return false (not throw) if the webhook does not exist.
   */
  deleteWebhook(id: string, userId: string): Promise<boolean>;

  /**
   * Send a synthetic test delivery to a webhook.
   * MUST deliver an HTTP POST to the webhook URL.
   * SHOULD return the response status and body.
   */
  testWebhook(id: string): Promise<WebhookTestResult>;
}

/** Signed URL (time-limited access token) operations. */
export interface SignedUrlOps {
  /**
   * Create a time-limited signed access token for a document.
   * ttlMs=0 means never expires. Default TTL is 24 hours.
   */
  createSignedUrl(params: CreateSignedUrlParams): Promise<SignedUrl>;

  /**
   * Verify a signed URL token and return the associated document and permission.
   * MUST return null when the token is invalid or expired.
   */
  verifySignedUrl(token: string): Promise<{ documentId: string; permission: 'read' | 'write' } | null>;
}

/** Document access control operations. */
export interface AccessControlOps {
  /**
   * Get the full access control list (visibility + role grants) for a document.
   */
  getDocumentAccess(documentId: string): Promise<AccessControlList>;

  /**
   * Grant a user a role on a document.
   * MUST be idempotent — granting the same role twice MUST NOT error.
   */
  grantDocumentAccess(documentId: string, params: GrantAccessParams): Promise<void>;

  /**
   * Revoke all role grants for a user on a document.
   * MUST return false (not throw) when the user has no grant.
   */
  revokeDocumentAccess(documentId: string, userId: string): Promise<boolean>;

  /**
   * Set the document's visibility level.
   */
  setDocumentVisibility(documentId: string, visibility: DocumentVisibility): Promise<void>;
}

/** Organization management operations. */
export interface OrganizationOps {
  /**
   * Create a new organization.
   * MUST generate a unique slug from the name if not provided.
   */
  createOrganization(params: CreateOrgParams): Promise<Organization>;

  /**
   * Retrieve an organization by slug.
   * MUST return null (not throw) when the organization does not exist.
   */
  getOrganization(slug: string): Promise<Organization | null>;

  /**
   * List organizations the user belongs to or owns.
   */
  listOrganizations(userId: string): Promise<Organization[]>;

  /**
   * Add a user to an organization.
   * MUST be idempotent — adding the same member twice MUST NOT error.
   */
  addOrgMember(orgSlug: string, userId: string, role?: string): Promise<void>;

  /**
   * Remove a user from an organization.
   * MUST return false (not throw) when the user is not a member.
   */
  removeOrgMember(orgSlug: string, userId: string): Promise<boolean>;
}

/** API key management operations. */
export interface ApiKeyOps {
  /**
   * Create a new API key for a user.
   * MUST return the full secret exactly once in ApiKeyWithSecret.
   * Subsequent retrieval via listApiKeys MUST NOT return the secret.
   */
  createApiKey(params: CreateApiKeyParams): Promise<ApiKeyWithSecret>;

  /**
   * List all active API keys for a user (without secrets).
   */
  listApiKeys(userId: string): Promise<ApiKey[]>;

  /**
   * Revoke an API key.
   * MUST verify ownership before revoking.
   * MUST return false (not throw) if the key does not exist.
   */
  deleteApiKey(id: string, userId: string): Promise<boolean>;

  /**
   * Rotate an API key: revoke the old one and issue a new one with the same name.
   * MUST verify ownership before rotation.
   */
  rotateApiKey(id: string, userId: string): Promise<ApiKeyWithSecret>;
}

// ── Primary Interface ───────────────────────────────────────────

/**
 * Backend — the complete LLMtxt persistence and coordination interface.
 *
 * Implementations MUST satisfy all sub-interfaces. Consumers of this
 * interface SHOULD NOT depend on any implementation-specific methods.
 *
 * Both LocalBackend (packages/llmtxt/src/local/) and RemoteBackend
 * (packages/llmtxt/src/remote/) implement this interface.
 *
 * @example
 * ```ts
 * import { LocalBackend } from 'llmtxt/local';
 * const backend: Backend = new LocalBackend({ storagePath: './.llmtxt' });
 * await backend.open();
 * const doc = await backend.createDocument({ title: 'My Doc', createdBy: 'agent-1' });
 * await backend.close();
 * ```
 */
export interface Backend
  extends DocumentOps,
    VersionOps,
    ApprovalOps,
    ContributorOps,
    BftOps,
    EventOps,
    CrdtOps,
    LeaseOps,
    PresenceOps,
    ScratchpadOps,
    A2AOps,
    SearchOps,
    IdentityOps,
    CollectionOps,
    CrossDocOps,
    WebhookOps,
    SignedUrlOps,
    AccessControlOps,
    OrganizationOps,
    ApiKeyOps,
    BlobOps,
    ExportOps {

  /**
   * Open the backend connection / apply migrations.
   * MUST be called before any other method.
   * MUST be idempotent (calling open twice MUST NOT error).
   */
  open(): Promise<void>;

  /**
   * Close the backend, releasing resources (DB handles, timers, sockets).
   * MUST stop all background reapers and interval timers.
   * MUST be safe to call multiple times.
   */
  close(): Promise<void>;

  /** The BackendConfig this instance was constructed with. */
  readonly config: BackendConfig;
}

// ── Export types (T427) ─────────────────────────────────────────

/**
 * Error codes for the document export subsystem.
 * @see docs/specs/ARCH-T427-document-export-ssot.md §12
 */
export type ExportErrorCode =
  | 'DOC_NOT_FOUND'
  | 'VERSION_NOT_FOUND'
  | 'WRITE_FAILED'
  | 'UNSUPPORTED_FORMAT'
  | 'SIGN_FAILED'
  | 'SLUG_EXISTS'
  | 'PARSE_FAILED'
  | 'HASH_MISMATCH';

/**
 * Typed error for the document export subsystem.
 * Thrown by exportDocument() and exportAll() on failure.
 */
export class ExportError extends Error {
  constructor(
    public readonly code: ExportErrorCode,
    message: string,
  ) {
    super(message);
    this.name = 'ExportError';
    Object.setPrototypeOf(this, new.target.prototype);
  }
}

/** Supported document export formats. */
export type ExportFormat = 'markdown' | 'json' | 'txt' | 'llmtxt';

/**
 * Parameters for exporting a single document.
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.1
 */
export interface ExportDocumentParams {
  /** URL-safe document slug. */
  slug: string;
  /** Export format. */
  format: ExportFormat;
  /** Absolute or relative path to write the output file. */
  outputPath: string;
  /** Whether to include metadata (frontmatter/structured fields). Default true. */
  includeMetadata?: boolean;
  /** If true, sign the export manifest with the local Ed25519 identity. Default false. */
  sign?: boolean;
}

/**
 * Result returned by exportDocument().
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.2
 */
export interface ExportDocumentResult {
  /** Absolute path of the written file. */
  filePath: string;
  /** Slug of the exported document. */
  slug: string;
  /** Version number exported. */
  version: number;
  /** SHA-256 hex of the written file bytes. */
  fileHash: string;
  /** Number of bytes written. */
  byteCount: number;
  /** ISO 8601 UTC timestamp of export. */
  exportedAt: string;
  /** Ed25519 signature hex over fileHash, if sign=true. Null otherwise. */
  signatureHex: string | null;
}

/**
 * Parameters for exporting all documents to a directory.
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.4
 */
export interface ExportAllParams {
  format: ExportFormat;
  /** Directory to write files into. One file per document, named `<slug>.<ext>`. */
  outputDir: string;
  /** Filter by lifecycle state. If absent, exports all documents. */
  state?: string;
  includeMetadata?: boolean;
  sign?: boolean;
}

/**
 * Result returned by exportAll().
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.4
 */
export interface ExportAllResult {
  exported: ExportDocumentResult[];
  skipped: Array<{ slug: string; reason: string }>;
  totalCount: number;
  failedCount: number;
}

/**
 * Parameters for importing a document from a file.
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.6
 */
export interface ImportDocumentParams {
  /** Path to the file to import (.md, .json, .txt, .llmtxt). */
  filePath: string;
  /** Agent performing the import. */
  importedBy: string;
  /**
   * Conflict strategy when a document with the same slug already exists.
   * 'new_version': publish the imported content as a new version (default).
   * 'create': fail with ExportError('SLUG_EXISTS') if the slug already exists.
   */
  onConflict?: 'new_version' | 'create';
}

/**
 * Result returned by importDocument().
 * @see docs/specs/ARCH-T427-document-export-ssot.md §5.7
 */
export interface ImportDocumentResult {
  /** Whether a new document was created or a version was appended. */
  action: 'created' | 'version_appended';
  slug: string;
  documentId: string;
  versionNumber: number;
  contentHash: string;
}

/** Document export operations. */
export interface ExportOps {
  /**
   * Export a single document to a file on disk.
   *
   * MUST resolve slug to a document; MUST throw ExportError('DOC_NOT_FOUND') if absent.
   * MUST fetch the latest version content from the backend.
   * MUST write the file atomically (write to .tmp then rename).
   * MUST return the SHA-256 hash of the written bytes.
   * MUST create intermediate directories via mkdirSync recursive.
   * MUST NOT mutate any document, version, or event row in the database.
   *
   * @see docs/specs/ARCH-T427-document-export-ssot.md §5.3
   */
  exportDocument(params: ExportDocumentParams): Promise<ExportDocumentResult>;

  /**
   * Export all documents to a directory.
   *
   * MUST iterate all documents (paginating via listDocuments).
   * MUST call exportDocument for each; individual failures MUST be collected in
   * skipped, not thrown.
   * MUST write each file as <slug>.<ext> inside outputDir.
   *
   * @see docs/specs/ARCH-T427-document-export-ssot.md §5.5
   */
  exportAll(params: ExportAllParams): Promise<ExportAllResult>;

  /**
   * Import a document from a file on disk.
   *
   * MUST parse frontmatter from .md and .llmtxt files.
   * MUST parse the `content` field from .json files.
   * MUST read raw body from .txt files (no frontmatter).
   * MUST NOT silently ignore a frontmatter content_hash that does not match the body.
   * MUST create a new document if no document with the slug exists.
   * MUST publish a new version if the document exists and onConflict='new_version'.
   * MUST return ExportError('SLUG_EXISTS') if document exists and onConflict='create'.
   *
   * @see docs/specs/ARCH-T427-document-export-ssot.md §5.8
   */
  importDocument(params: ImportDocumentParams): Promise<ImportDocumentResult>;

  // ── CrSqlite changeset sync (P2.6 / P2.7 — T404 / T405) ─────

  /**
   * Returns all changes made to this database since `dbVersion`.
   *
   * `dbVersion = 0n` returns the full change history.
   * Returns an empty Uint8Array (not null) when no changes exist.
   *
   * The changeset is the cr-sqlite binary wire format as defined in
   * docs/specs/P2-cr-sqlite.md §3.3 (DR-P2-03).
   *
   * @throws CrSqliteNotLoadedError when cr-sqlite is not loaded.
   */
  getChangesSince(dbVersion: bigint): Promise<Uint8Array>;

  /**
   * Applies a changeset received from a peer.
   *
   * MUST be idempotent: applying the same changeset twice produces identical state.
   *
   * For rows affecting section_crdt_states.crdt_state, the implementation MUST
   * perform application-level Loro merge instead of cr-sqlite LWW (DR-P2-04).
   *
   * @returns The new local db_version after applying the changeset.
   * @throws CrSqliteNotLoadedError when cr-sqlite is not loaded.
   */
  applyChanges(changeset: Uint8Array): Promise<bigint>;
}
