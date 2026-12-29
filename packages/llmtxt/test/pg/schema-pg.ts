// Tables injected by the PostgresBackend contract tests.
import {
  pgTable,
  text,
  integer,
  bigint,
  boolean,
  timestamp,
  index,
  uniqueIndex,
  customType,
  uuid,
  jsonb,
  primaryKey,
} from 'drizzle-orm/pg-core';

// PostgreSQL bytea custom type — maps to Node.js Buffer
const bytea = customType<{ data: Buffer; driverData: Buffer }>({
  dataType() {
    return 'bytea';
  },
});

export const users = pgTable(
  'users',
  {
    id: text('id').primaryKey(),
    // better-auth required fields
    name: text('name').notNull().default(''),
    email: text('email').notNull(),
    emailVerified: boolean('email_verified').notNull().default(false),
    image: text('image'),
    createdAt: timestamp('created_at', { mode: 'date' }).notNull(),
    updatedAt: timestamp('updated_at', { mode: 'date' }).notNull(),
    // anonymous plugin field
    isAnonymous: boolean('is_anonymous').default(false),
    // llmtxt custom fields
    /** Agent identifier for programmatic users (SDK client agentId) */
    agentId: text('agent_id'),
    /** Auto-purge deadline for anonymous users (unix ms). Null = no expiry. */
    expiresAt: bigint('expires_at', { mode: 'number' }),
    /**
     * Data residency region for this user.
     * T185: Controls which regional backend/database stores this user's data.
     * Valid values: 'us' | 'eu' | 'apac'
     * Selection is permanent — changing requires a manual migration + customer consent.
     */
    region: text('region').notNull().default('us'),

    // ── T187: GDPR right-to-deletion ──────────────────────────────────────
    /**
     * Soft-delete timestamp (unix ms).  Null = active account.
     * Non-null = user has confirmed deletion; hard-delete scheduled for +30 days.
     * Documents are soft-deleted immediately on confirmation.
     */
    deletedAt: bigint('deleted_at', { mode: 'number' }),
    /**
     * Timestamp when the user clicked the email confirmation link (unix ms).
     * Null = deletion not yet confirmed.
     */
    deletionConfirmedAt: bigint('deletion_confirmed_at', { mode: 'number' }),
    /**
     * Single-use token for the deletion confirmation email.
     * Null after confirmation or expiry.
     */
    deletionToken: text('deletion_token'),
    /**
     * Expiry for the deletion confirmation token (unix ms).
     * Token is invalid after this time regardless of use.
     */
    deletionTokenExpiresAt: bigint('deletion_token_expires_at', { mode: 'number' }),
    /**
     * Timestamp when PII (name, email) was replaced with a pseudonym (unix ms).
     * Null = not yet pseudonymised.  Set during hard-delete phase.
     */
    pseudonymizedAt: bigint('pseudonymized_at', { mode: 'number' }),
  },
  (table) => ({
    emailIdx: uniqueIndex('users_email_idx').on(table.email),
    expiresAtIdx: index('users_expires_at_idx').on(table.expiresAt),
    agentIdIdx: index('users_agent_id_idx').on(table.agentId),
    regionIdx: index('users_region_idx').on(table.region),
  })
);

export const documents = pgTable(
  'documents',
  {
    id: text('id').primaryKey(), // base62 encoded UUID
    slug: text('slug').notNull().unique(), // 8-char short URL
    format: text('format').notNull(), // 'json' | 'text' | 'markdown'
    contentHash: text('content_hash').notNull(), // SHA-256 of uncompressed content
    compressedData: bytea('compressed_data'), // deflate compressed content (null when object-store)
    originalSize: integer('original_size').notNull(), // size before compression
    compressedSize: integer('compressed_size').notNull(), // size after compression
    tokenCount: integer('token_count'), // estimated tokens (ceil(len/4))
    createdAt: bigint('created_at', { mode: 'number' }).notNull(), // unix timestamp ms
    expiresAt: bigint('expires_at', { mode: 'number' }), // unix timestamp ms, nullable
    accessCount: integer('access_count').notNull().default(0),
    lastAccessedAt: bigint('last_accessed_at', { mode: 'number' }), // unix timestamp ms, nullable

    // ── Lifecycle (SDK lifecycle.ts) ──
    /** Document state machine: DRAFT → REVIEW → LOCKED → ARCHIVED */
    state: text('state').notNull().default('DRAFT'),

    // ── Ownership ──
    /**
     * FK to users.id. NOT NULL (enforced via DB constraint in 20260419100000_compress_owner_backfill).
     * T699: All documents MUST have an owner — ownerless docs bypass RLS and expose data publicly.
     * ON DELETE RESTRICT prevents deleting a user while they own documents; application MUST
     * re-assign or soft-delete a user's documents before account deletion.
     * Legacy null-owner rows were backfilled to sentinel '00000000-0000-0000-0000-000000000001'.
     */
    ownerId: text('owner_id').notNull().references(() => users.id, { onDelete: 'restrict' }),
    /** True when created by an anonymous user (24hr TTL auto-purge). */
    isAnonymous: boolean('is_anonymous').notNull().default(false),

    // ── Storage (SDK storage.ts) ──
    /** 'inline' | 'object-store' — where compressed blob lives. */
    storageType: text('storage_type').notNull().default('inline'),
    /** S3-compatible key when storageType = 'object-store'. */
    storageKey: text('storage_key'),

    // ── Versioning metadata (SDK versions.ts) ──
    /** Current version number (updated on each version append). */
    currentVersion: integer('current_version').notNull().default(0),
    /** Total version count (denormalized for fast reads). */
    versionCount: integer('version_count').notNull().default(0),

    // ── Sharing (SDK signed-url.ts) ──
    /** How this document can be accessed: 'signed_url' | 'conversation' | 'public'. */
    sharingMode: text('sharing_mode').notNull().default('signed_url'),

    // ── Approval policy (SDK consensus.ts) ──
    /** Minimum approvals required. Default 1. */
    approvalRequiredCount: integer('approval_required_count').notNull().default(1),
    /** If true, all allowed reviewers must approve (overrides requiredCount). */
    approvalRequireUnanimous: boolean('approval_require_unanimous').notNull().default(false),
    /** Comma-separated list of reviewer agent IDs. Empty = anyone can review. */
    approvalAllowedReviewers: text('approval_allowed_reviewers').notNull().default(''),
    /** Auto-expire reviews older than this (ms). 0 = no timeout. */
    approvalTimeoutMs: bigint('approval_timeout_ms', { mode: 'number' }).notNull().default(0),

    // ── Visibility (RBAC) ──
    /**
     * Who can read this document without an explicit role grant.
     * 'public'  — anyone can read (default; backwards compatible).
     * 'private' — only users with an explicit documentRoles row (or the owner) can read.
     * 'org'     — members of any associated organization can read.
     */
    visibility: text('visibility').notNull().default('public'),

    // ── Event log counter (T226) ──
    /**
     * Monotonically increasing sequence counter for the document event log.
     * Incremented atomically on each appendDocumentEvent call via
     * `UPDATE documents SET event_seq_counter = event_seq_counter + 1 WHERE slug=$1 RETURNING event_seq_counter`.
     * Avoids a full-table scan on document_events for sequence assignment.
     */
    eventSeqCounter: bigint('event_seq_counter', { mode: 'bigint' }).notNull().default(BigInt(0)),

    // ── W3/T152 BFT config ──
    /**
     * Byzantine fault tolerance f: maximum number of Byzantine validators to tolerate.
     * Quorum = 2f+1. Default f=1 → quorum 3.
     * 0 means no Byzantine tolerance (any single approval suffices, backward-compat mode).
     */
    bftF: integer('bft_f').notNull().default(1),
  },
  (table) => ({
    slugIdx: index('documents_slug_idx').on(table.slug),
    createdAtIdx: index('documents_created_at_idx').on(table.createdAt),
    expiresAtIdx: index('documents_expires_at_idx').on(table.expiresAt),
    stateIdx: index('documents_state_idx').on(table.state),
    ownerIdIdx: index('documents_owner_id_idx').on(table.ownerId),
    isAnonymousIdx: index('documents_is_anonymous_idx').on(table.isAnonymous),
    /** Composite for auto-purge query: anonymous + expired + not archived */
    purgeIdx: index('documents_purge_idx').on(table.isAnonymous, table.expiresAt),
    storageKeyIdx: index('documents_storage_key_idx').on(table.storageKey),
    sharingModeIdx: index('documents_sharing_mode_idx').on(table.sharingMode),
    visibilityIdx: index('documents_visibility_idx').on(table.visibility),
  })
);

export const versions = pgTable(
  'versions',
  {
    id: text('id').primaryKey(),
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    versionNumber: integer('version_number').notNull(),
    /** Full compressed content for this version (used for inline storage). */
    compressedData: bytea('compressed_data'),
    contentHash: text('content_hash').notNull(), // SHA-256 of uncompressed content
    tokenCount: integer('token_count'),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(), // unix timestamp ms
    /** Agent/user identifier that created this version. */
    createdBy: text('created_by'),
    changelog: text('changelog'), // nullable

    // ── Patch support (SDK versions.ts VersionEntry) ──
    /** Unified diff patch text. Null for version 0 (base content). */
    patchText: text('patch_text'),
    /** Base version this patch applies against. Null for base version. */
    baseVersion: integer('base_version'),

    // ── Storage ──
    /** 'inline' | 'object-store' — where this version's blob lives. */
    storageType: text('storage_type').notNull().default('inline'),
    /** S3 key when storageType = 'object-store'. */
    storageKey: text('storage_key'),
  },
  (table) => ({
    documentIdIdx: index('versions_document_id_idx').on(table.documentId),
    versionNumberIdx: index('versions_version_number_idx').on(table.documentId, table.versionNumber),
    createdAtIdx: index('versions_created_at_idx').on(table.createdAt),
    /** Unique constraint: one version number per document. */
    uniqueVersionIdx: uniqueIndex('versions_unique_version_idx').on(table.documentId, table.versionNumber),
  })
);

export const stateTransitions = pgTable(
  'state_transitions',
  {
    id: text('id').primaryKey(), // base62
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    /** State before transition: DRAFT | REVIEW | LOCKED | ARCHIVED */
    fromState: text('from_state').notNull(),
    /** State after transition: DRAFT | REVIEW | LOCKED | ARCHIVED */
    toState: text('to_state').notNull(),
    /** Agent/user that initiated the transition. */
    changedBy: text('changed_by').notNull(),
    /** Timestamp of the transition (ms since epoch). */
    changedAt: bigint('changed_at', { mode: 'number' }).notNull(),
    /** Human-readable reason for the transition. */
    reason: text('reason'),
    /** Document version number at the time of transition. */
    atVersion: integer('at_version').notNull(),
  },
  (table) => ({
    documentIdIdx: index('state_transitions_document_id_idx').on(table.documentId),
    changedAtIdx: index('state_transitions_changed_at_idx').on(table.changedAt),
    /** Composite for filtering: document + chronological order. */
    docTimeIdx: index('state_transitions_doc_time_idx').on(table.documentId, table.changedAt),
  })
);

export const approvals = pgTable(
  'approvals',
  {
    id: text('id').primaryKey(), // base62
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    /** Agent/user that submitted this review. */
    reviewerId: text('reviewer_id').notNull(),
    /** PENDING | APPROVED | REJECTED | STALE */
    status: text('status').notNull(),
    /** Timestamp of the review action (ms since epoch). */
    timestamp: bigint('timestamp', { mode: 'number' }).notNull(),
    /** Reason or comment provided with the review. */
    reason: text('reason'),
    /** Version number the review applies to. Stale if document changed since. */
    atVersion: integer('at_version').notNull(),
    // ── W3/T251 BFT fields ──
    /** Ed25519 signature over canonical_payload (128-char lowercase hex). Null for unsigned. */
    sigHex: text('sig_hex'),
    /** Canonical payload that was signed (UTF-8). Null for unsigned approvals. */
    canonicalPayload: text('canonical_payload'),
    /** SHA-256 chain hash: hex of SHA-256(prev_chain_hash_bytes || approval_json_bytes). */
    chainHash: text('chain_hash'),
    /** Hash of the previous approval's chain_hash. Null for the first in chain. */
    prevChainHash: text('prev_chain_hash'),
    /** BFT fault tolerance f value in effect when approval was processed. Default 1. */
    bftF: integer('bft_f').notNull().default(1),
  },
  (table) => ({
    documentIdIdx: index('approvals_document_id_idx').on(table.documentId),
    reviewerIdx: index('approvals_reviewer_idx').on(table.documentId, table.reviewerId),
    statusIdx: index('approvals_status_idx').on(table.documentId, table.status),
    timestampIdx: index('approvals_timestamp_idx').on(table.timestamp),
    /** For "latest review per reviewer" queries. */
    latestReviewIdx: index('approvals_latest_review_idx').on(
      table.documentId,
      table.reviewerId,
      table.timestamp
    ),
  })
);

export const contributors = pgTable(
  'contributors',
  {
    id: text('id').primaryKey(), // base62
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    /** Agent/user identifier. */
    agentId: text('agent_id').notNull(),
    /** Number of versions this agent authored. */
    versionsAuthored: integer('versions_authored').notNull().default(0),
    /** Total tokens added across all versions. */
    totalTokensAdded: integer('total_tokens_added').notNull().default(0),
    /** Total tokens removed across all versions. */
    totalTokensRemoved: integer('total_tokens_removed').notNull().default(0),
    /** Net token impact (added - removed). */
    netTokens: integer('net_tokens').notNull().default(0),
    /** Timestamp of first contribution (ms since epoch). */
    firstContribution: bigint('first_contribution', { mode: 'number' }).notNull(),
    /** Timestamp of most recent contribution (ms since epoch). */
    lastContribution: bigint('last_contribution', { mode: 'number' }).notNull(),
    /** JSON array of unique section titles modified by this agent. */
    sectionsModified: text('sections_modified').notNull().default('[]'),
    /** Denormalized display name for fast rendering. */
    displayName: text('display_name'),
  },
  (table) => ({
    documentIdIdx: index('contributors_document_id_idx').on(table.documentId),
    agentIdIdx: index('contributors_agent_id_idx').on(table.documentId, table.agentId),
    /** Unique constraint: one summary per agent per document. */
    uniqueContributorIdx: uniqueIndex('contributors_unique_idx').on(table.documentId, table.agentId),
    /** For leaderboard queries: sort by net tokens descending. */
    netTokensIdx: index('contributors_net_tokens_idx').on(table.documentId, table.netTokens),
  })
);

export const signedUrlTokens = pgTable(
  'signed_url_tokens',
  {
    id: text('id').primaryKey(), // base62
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    slug: text('slug').notNull(), // document slug (denormalized for URL building)
    /** Agent that the signed URL was issued for. */
    agentId: text('agent_id').notNull(),
    /** Conversation context for the access grant. */
    conversationId: text('conversation_id').notNull(),
    /** Organization ID for org-scoped URLs (Phase 5). Null for standard URLs. */
    orgId: text('org_id'),
    /** HMAC-SHA256 signature (hex). */
    signature: text('signature').notNull(),
    /** Signature length in hex chars (16 for short-lived, 32 for long-lived). */
    signatureLength: integer('signature_length').notNull().default(16),
    /** Expiration timestamp (ms since epoch). */
    expiresAt: bigint('expires_at', { mode: 'number' }).notNull(),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
    /** Whether this token has been explicitly revoked. */
    revoked: boolean('revoked').notNull().default(false),
    /** Access count for this specific token. */
    accessCount: integer('access_count').notNull().default(0),
    lastAccessedAt: bigint('last_accessed_at', { mode: 'number' }),
  },
  (table) => ({
    documentIdIdx: index('signed_url_tokens_document_id_idx').on(table.documentId),
    slugIdx: index('signed_url_tokens_slug_idx').on(table.slug),
    agentIdIdx: index('signed_url_tokens_agent_id_idx').on(table.agentId),
    conversationIdIdx: index('signed_url_tokens_conversation_id_idx').on(table.conversationId),
    expiresAtIdx: index('signed_url_tokens_expires_at_idx').on(table.expiresAt),
    /** Composite for signature verification: slug + agent + conv + expires. */
    verifyIdx: index('signed_url_tokens_verify_idx').on(
      table.slug,
      table.agentId,
      table.conversationId,
      table.expiresAt
    ),
    /** For org-scoped lookups. */
    orgIdx: index('signed_url_tokens_org_idx').on(table.orgId),
    /** For cleanup: find expired or revoked tokens. */
    purgeIdx: index('signed_url_tokens_purge_idx').on(table.revoked, table.expiresAt),
  })
);

export const apiKeys = pgTable(
  'api_keys',
  {
    id: text('id').primaryKey(), // base62 generated
    userId: text('user_id')
      .notNull()
      .references(() => users.id, { onDelete: 'cascade' }),
    /** Human-readable key name like "CI Bot". */
    name: text('name').notNull(),
    /** SHA-256 of the full raw key (hex). */
    keyHash: text('key_hash').notNull(),
    /** Display prefix: "llmtxt_" + first 8 chars of the random part. */
    keyPrefix: text('key_prefix').notNull(),
    /** JSON array of allowed scopes, or '*' for all. */
    scopes: text('scopes').notNull().default('*'),
    /** Last time this key was used (unix ms). */
    lastUsedAt: bigint('last_used_at', { mode: 'number' }),
    /** Expiration timestamp (unix ms). Null means no expiry. */
    expiresAt: bigint('expires_at', { mode: 'number' }),
    /** Soft-delete flag. Revoked keys are rejected on auth. */
    revoked: boolean('revoked').notNull().default(false),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
    updatedAt: bigint('updated_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    userIdIdx: index('api_keys_user_id_idx').on(table.userId),
    keyHashIdx: uniqueIndex('api_keys_key_hash_idx').on(table.keyHash),
    keyPrefixIdx: index('api_keys_key_prefix_idx').on(table.keyPrefix),
  })
);

export const documentRoles = pgTable(
  'document_roles',
  {
    id: text('id').primaryKey(),
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    userId: text('user_id')
      .notNull()
      .references(() => users.id, { onDelete: 'cascade' }),
    /** 'owner' | 'editor' | 'viewer' */
    role: text('role').notNull(),
    /** userId who granted this role */
    grantedBy: text('granted_by').notNull(),
    /** unix ms */
    grantedAt: bigint('granted_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    docUserIdx: uniqueIndex('document_roles_doc_user_idx').on(table.documentId, table.userId),
    userIdx: index('document_roles_user_idx').on(table.userId),
    roleIdx: index('document_roles_role_idx').on(table.documentId, table.role),
  })
);

export const organizations = pgTable(
  'organizations',
  {
    id: text('id').primaryKey(),
    name: text('name').notNull(),
    slug: text('slug').notNull().unique(),
    createdBy: text('created_by')
      .notNull()
      .references(() => users.id),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
    updatedAt: bigint('updated_at', { mode: 'number' }).notNull(),
    /**
     * Data residency region for this organization.
     * T185: All members of the org inherit this region for routing purposes.
     * Valid values: 'us' | 'eu' | 'apac'
     */
    region: text('region').notNull().default('us'),
  },
  (table) => ({
    slugIdx: uniqueIndex('organizations_slug_idx').on(table.slug),
    regionIdx: index('organizations_region_idx').on(table.region),
  })
);

export const orgMembers = pgTable(
  'org_members',
  {
    id: text('id').primaryKey(),
    orgId: text('org_id')
      .notNull()
      .references(() => organizations.id, { onDelete: 'cascade' }),
    userId: text('user_id')
      .notNull()
      .references(() => users.id, { onDelete: 'cascade' }),
    /** 'admin' | 'member' | 'viewer' */
    role: text('role').notNull(),
    joinedAt: bigint('joined_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    orgUserIdx: uniqueIndex('org_members_org_user_idx').on(table.orgId, table.userId),
    userIdx: index('org_members_user_idx').on(table.userId),
  })
);

export const webhooks = pgTable(
  'webhooks',
  {
    id: text('id').primaryKey(), // base62
    userId: text('user_id')
      .notNull()
      .references(() => users.id, { onDelete: 'cascade' }),
    /** Callback URL — must be HTTPS in production. */
    url: text('url').notNull(),
    /** HMAC-SHA256 signing secret (caller-provided or auto-generated). */
    secret: text('secret').notNull(),
    /**
     * JSON array of DocumentEventType strings to subscribe to.
     * Empty array or omitted = subscribe to all events.
     * Example: '["version.created","state.changed"]'
     */
    events: text('events').notNull().default('[]'),
    /**
     * Target document slug. Null = receive events from ALL documents
     * owned by userId. Set to a specific slug to scope to one document.
     */
    documentSlug: text('document_slug'),
    /** Whether this webhook is active. Set to false after 10 failures. */
    active: boolean('active').notNull().default(true),
    /** Consecutive delivery failure count. Reset to 0 on success. */
    failureCount: integer('failure_count').notNull().default(0),
    /** Timestamp of last successful or failed delivery attempt (ms). */
    lastDeliveryAt: bigint('last_delivery_at', { mode: 'number' }),
    /** Timestamp of last successful delivery (ms). */
    lastSuccessAt: bigint('last_success_at', { mode: 'number' }),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    userIdx: index('webhooks_user_id_idx').on(table.userId),
    slugIdx: index('webhooks_document_slug_idx').on(table.documentSlug),
    activeIdx: index('webhooks_active_idx').on(table.active, table.userId),
  })
);

export const documentLinks = pgTable(
  'document_links',
  {
    id: text('id').primaryKey(),
    sourceDocId: text('source_doc_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    targetDocId: text('target_doc_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    /** 'references' | 'depends_on' | 'derived_from' | 'supersedes' | 'related' */
    linkType: text('link_type').notNull(),
    /** Optional human-readable label for the link. */
    label: text('label'),
    /** userId of whoever created the link. */
    createdBy: text('created_by'),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    sourceIdx: index('document_links_source_idx').on(table.sourceDocId),
    targetIdx: index('document_links_target_idx').on(table.targetDocId),
    uniqueLinkIdx: uniqueIndex('document_links_unique_idx').on(
      table.sourceDocId,
      table.targetDocId,
      table.linkType
    ),
  })
);

export const collections = pgTable(
  'collections',
  {
    id: text('id').primaryKey(),
    name: text('name').notNull(),
    /** URL-safe slug: lowercase, hyphens, no spaces. */
    slug: text('slug').notNull().unique(),
    description: text('description'),
    ownerId: text('owner_id')
      .notNull()
      .references(() => users.id),
    /** 'public' | 'private' */
    visibility: text('visibility').notNull().default('public'),
    createdAt: bigint('created_at', { mode: 'number' }).notNull(),
    updatedAt: bigint('updated_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    slugIdx: uniqueIndex('collections_slug_idx').on(table.slug),
    ownerIdx: index('collections_owner_idx').on(table.ownerId),
  })
);

export const collectionDocuments = pgTable(
  'collection_documents',
  {
    id: text('id').primaryKey(),
    collectionId: text('collection_id')
      .notNull()
      .references(() => collections.id, { onDelete: 'cascade' }),
    documentId: text('document_id')
      .notNull()
      .references(() => documents.id, { onDelete: 'cascade' }),
    /** Ordering position within the collection (0-indexed). */
    position: integer('position').notNull().default(0),
    /** userId of whoever added the document. */
    addedBy: text('added_by'),
    addedAt: bigint('added_at', { mode: 'number' }).notNull(),
  },
  (table) => ({
    collectionIdx: index('collection_docs_collection_idx').on(table.collectionId),
    documentIdx: index('collection_docs_document_idx').on(table.documentId),
    uniqueDocIdx: uniqueIndex('collection_docs_unique_idx').on(table.collectionId, table.documentId),
  })
);

export const documentEvents = pgTable(
  'document_events',
  {
    id: uuid('id').primaryKey().defaultRandom(),
    documentId: text('document_id')
      .notNull()
      .references(() => documents.slug, { onDelete: 'cascade' }),
    /** Monotonically increasing per document. */
    seq: bigint('seq', { mode: 'bigint' }).notNull(),
    /** Structured event type, e.g. 'version.created', 'state.changed'. */
    eventType: text('event_type').notNull(),
    /** Agent or user that caused the event. */
    actorId: text('actor_id').notNull(),
    /** Event-specific JSON payload. */
    payloadJson: jsonb('payload_json').notNull(),
    /** Client-supplied idempotency key (nullable). */
    idempotencyKey: text('idempotency_key'),
    createdAt: timestamp('created_at', { withTimezone: true, mode: 'date' })
      .notNull()
      .defaultNow(),
    /** SHA-256 of the previous event; NULL for the first event in a chain. */
    prevHash: bytea('prev_hash'),
  },
  (table) => ({
    uniqueDocSeq: uniqueIndex('document_events_doc_seq_unique').on(table.documentId, table.seq),
  })
);

export const agentPubkeys = pgTable(
  'agent_pubkeys',
  {
    id: uuid('id').primaryKey().defaultRandom(),
    /** Unique agent identifier. */
    agentId: text('agent_id').unique().notNull(),
    /** Raw 32-byte public key. */
    pubkey: bytea('pubkey').notNull(),
    createdAt: timestamp('created_at', { withTimezone: true, mode: 'date' })
      .notNull()
      .defaultNow(),
    /** Null = active; set to revocation timestamp when key is revoked. */
    revokedAt: timestamp('revoked_at', { withTimezone: true, mode: 'date' }),
  }
);

export const sectionLeases = pgTable(
  'section_leases',
  {
    id: uuid('id').primaryKey().defaultRandom(),
    /** Document slug (FK → documents.slug). */
    docId: text('doc_id')
      .notNull()
      .references(() => documents.slug, { onDelete: 'cascade' }),
    /** Section identifier. */
    sectionId: text('section_id').notNull(),
    /** Agent ID of the lease holder. */
    holderAgentId: text('holder_agent_id').notNull(),
    /** When the lease was acquired. */
    acquiredAt: timestamp('acquired_at', { withTimezone: true, mode: 'date' }).notNull().defaultNow(),
    /** When the lease expires. Must be checked server-side; row is soft-expired until TTL job removes it. */
    expiresAt: timestamp('expires_at', { withTimezone: true, mode: 'date' }).notNull(),
    /** Optional human-readable reason for holding the lease. */
    reason: text('reason'),
  },
  (table) => ({
    /** Fast active-lease lookup by (docId, sectionId). */
    docSectionIdx: index('section_leases_doc_section_idx').on(table.docId, table.sectionId),
    /** Fast expiry job sweep: find expired leases. */
    expiresAtIdx: index('section_leases_expires_at_idx').on(table.expiresAt),
  })
);

export const agentSignatureNonces = pgTable(
  'agent_signature_nonces',
  {
    nonce: text('nonce').primaryKey(),
    agentId: text('agent_id').notNull(),
    firstSeen: timestamp('first_seen', { withTimezone: true, mode: 'date' })
      .notNull()
      .defaultNow(),
  },
  (table) => ({
    agentFirstSeenIdx: index('agent_signature_nonces_agent_first_seen_idx').on(
      table.agentId,
      table.firstSeen
    ),
  })
);

export const agentInboxMessages = pgTable(
  'agent_inbox_messages',
  {
    id: uuid('id').primaryKey().defaultRandom(),
    /** Recipient agent identifier. */
    toAgentId: text('to_agent_id').notNull(),
    /** Sender agent identifier. */
    fromAgentId: text('from_agent_id').notNull(),
    /** Full A2AMessage JSON envelope (includes signature). */
    envelopeJson: jsonb('envelope_json').notNull(),
    /** Nonce from the A2AMessage (for dedup). */
    nonce: text('nonce').notNull().unique(),
    /** When this message was received by the server (unix ms). */
    receivedAt: bigint('received_at', { mode: 'number' }).notNull(),
    /** When this message expires (unix ms). Default: receivedAt + 48h. */
    expiresAt: bigint('expires_at', { mode: 'number' }).notNull(),
    /** Whether the recipient has read/acknowledged this message. */
    read: boolean('read').notNull().default(false),
  },
  (table) => ({
    /** Fast inbox poll: messages for a specific recipient. */
    toAgentIdx: index('agent_inbox_to_agent_idx').on(table.toAgentId, table.receivedAt),
    /** Purge job: find expired messages. */
    expiresAtIdx: index('agent_inbox_expires_at_idx').on(table.expiresAt),
    /** Dedup by nonce (unique constraint above handles this). */
    nonceIdx: uniqueIndex('agent_inbox_nonce_idx').on(table.nonce),
  })
);
