/**
 * @packageDocumentation
 * Primitives and SDK for LLM agent content workflows.
 * Compression, validation, progressive disclosure, signed URLs, caching,
 * collaborative document lifecycle, versioning, and retrieval planning.
 * Provider-agnostic. Native drivers and WebAssembly load on demand.
 */

// ── Compression & Encoding ──────────────────────────────────────
export {
  encodeBase62,
  decodeBase62,
  compress,
  decompress,
  decompressBounded,
  zstdCompressBytes,
  zstdDecompressBytes,
  zstdDecompressBytesBounded,
  generateId,
  hashContent,
  hashBlob,
  calculateTokens,
  calculateCompressionRatio,
  computeDiff,
  structuredDiff,
} from './compression.js';

export type { DiffResult, StructuredDiffLine, StructuredDiffResult } from './compression.js';

// ── Validation ──────────────────────────────────────────────────
export {
  validateJson,
  validateText,
  validateContent,
  autoValidate,
  DEFAULT_MAX_CONTENT_BYTES,
  DEFAULT_MAX_LINE_BYTES,
} from './validation.js';

export type {
  ValidationResult,
  ValidationError,
  ValidateContentOptions,
} from './validation.js';

// ── Schemas ─────────────────────────────────────────────────────
export {
  jsonFormatSchema,
  textFormatSchema,
  markdownFormatSchema,
  promptMessageSchema,
  promptV1Schema,
  predefinedSchemas,
  isPredefinedSchema,
  getPredefinedSchema,
  compressRequestSchema,
  decompressRequestSchema,
  searchRequestSchema,
} from './schemas.js';

export type {
  PredefinedSchemaName,
  JsonFormat,
  TextFormat,
  MarkdownFormat,
  PromptV1,
  PromptMessage,
  CompressRequest,
  DecompressRequest,
  SearchRequest,
} from './schemas.js';

// ── Progressive Disclosure ──────────────────────────────────────
export {
  getLineRange,
  searchContent,
  detectDocumentFormat,
  generateOverview,
  queryJsonPath,
  getSection,
} from './disclosure.js';

export type {
  Section,
  DocumentOverview,
  SearchResult,
  LineRangeResult,
} from './disclosure.js';

// ── Cache ───────────────────────────────────────────────────────
export { LRUCache } from './cache.js';

export type {
  CacheStats,
  LRUCacheOptions,
} from './cache.js';

// ── Signed URLs & Security ──────────────────────────────────────
export {
  computeSignature,
  computeSignatureWithLength,
  computeOrgSignature,
  computeOrgSignatureWithLength,
  generateSignedUrl,
  generateOrgSignedUrl,
  verifySignedUrl,
  verifyOrgSignedUrl,
  generateTimedUrl,
  deriveSigningKey,
  isExpired,
} from './signed-url.js';

export type {
  SignedUrlParams,
  OrgSignedUrlParams,
  SignedUrlConfig,
  VerifyResult,
} from './signed-url.js';

// ── Patching ───────────────────────────────────────────────────
export { createPatch, applyPatch, reconstructVersion, squashPatchesWasm } from './patch.js';

// ── Multi-way Diff, Cherry-Pick Merge, & 3-Way Merge ──────────
export { multiWayDiff, cherryPickMerge, threeWayMerge } from './patch.js';
export type {
  MultiDiffVariant,
  MultiDiffLine,
  MultiDiffStats,
  MultiDiffResult,
  CherryPickProvenance,
  CherryPickStats,
  CherryPickResult,
  Conflict,
  MergeStats,
  ThreeWayMergeResult,
} from './patch.js';

// ── RBAC ────────────────────────────────────────────────────────
export { roleHasPermission, rolePermissions } from './wasm.js';
export { ROLE_PERMISSIONS } from './types.js';
export type { DocumentRole, OrgRole, Permission } from './types.js';

// ── Audit Logging ───────────────────────────────────────────────
export { STATE_CHANGING_METHODS } from './types.js';
export type { AuditAction } from './types.js';

// ── Content Limits ──────────────────────────────────────────────
export { CONTENT_LIMITS, DEFAULT_MAX_DECOMPRESSED_BYTES } from './types.js';

// ── API Versioning ──────────────────────────────────────────────
export {
  API_VERSION_REGISTRY,
  CURRENT_API_VERSION,
  LATEST_API_VERSION,
} from './types.js';
export type { ApiVersionInfo } from './types.js';

// ── Cross-Document Links ────────────────────────────────────────
export { VALID_LINK_TYPES } from './types.js';
export type { LinkType } from './types.js';

// ── Collection Export ───────────────────────────────────────────
export { COLLECTION_EXPORT_SEPARATOR } from './types.js';

// ── API Key Format ──────────────────────────────────────────────
export {
  API_KEY_PREFIX,
  API_KEY_LENGTH,
  API_KEY_DISPLAY_LENGTH,
} from './types.js';

// ── Slug Generation ────────────────────────────────────────────
export { slugify } from './wasm.js';

// ── Vector Normalization ─────────────────────────────────────────
export { l2Normalize } from './wasm.js';

// ── Webhook Signing ─────────────────────────────────────────────
export { signWebhookPayload } from './wasm.js';

// ── Security Primitives (S-01, T-02, T108.7/T108.9) ────────────
// constantTimeEqHex: timing-safe comparison of hex digests (S-01)
// verifyContentHash: verify content integrity vs. server-provided hash (T-02)
export { constantTimeEqHex, verifyContentHash } from './wasm.js';

// ── Cosine Similarity ────────────────────────────────────────────
export { cosineSimilarity } from './wasm.js';

// ── Semantic Diff & Consensus ───────────────────────────────────
export { semanticDiff, semanticConsensus } from './wasm.js';
export type {
  SectionAlignment,
  SectionSimilarity,
  SemanticChange,
  SemanticDiffResult,
  ReviewCluster,
  SemanticConsensusResult,
} from './wasm.js';

// ── Snapshot Compression ───────────────────────────────────────
export {
  compressSnapshot,
  decompressSnapshot,
  compressSessionData,
  decompressSessionData,
  snapshotSummary,
} from './snapshot.js';

export type {
  SnapshotMeta,
  CompressedSnapshot,
  SnapshotOptions,
} from './snapshot.js';

// ── Client ─────────────────────────────────────────────────────
export { createClient } from './client.js';
export type {
  LlmtxtClientConfig,
  UploadResult,
  FetchResult,
  ReshareResult,
  ResignResult,
  AttachmentVersionResult,
} from './client.js';

// ── Similarity (portable, T121) ─────────────────────────────
export {
  contentSimilarity,
  extractNgrams,
  extractWordShingles,
  fingerprintSimilarity,
  jaccardSimilarity,
  minHashFingerprint,
  rankBySimilarity,
  textSimilarity,
} from './similarity.js';

export type { SimilarityRankResult } from './wasm.js';

// ── Knowledge Graph (WASM-backed, T122) ────────────────────────
export {
  buildGraph,
  extractDirectives,
  extractMentions,
  extractTags,
  topAgents,
  topTopics,
} from './graph.js';

export type {
  GraphEdge,
  GraphNode,
  GraphStats,
  KnowledgeGraph,
  MessageInput,
} from './graph.js';

// ── Format Detection & Content Checks (WASM-backed, T123) ──────
export {
  containsBinaryContent,
  detectFormat,
  findOverlongLine,
} from './wasm.js';

// ── Multi-modal Classifier (Wave-2, T827) ──────────────────────
export {
  classifyContent,
  detectFormatFromClassification,
} from './classify.js';
export type { ClassificationResult } from './classify.js';

// ── TF-IDF Embeddings (WASM-backed, T125) ──────────────────────
export { fnv1aHash, tfidfEmbed, tfidfEmbedBatch } from './wasm.js';

// ── Types ───────────────────────────────────────────────────────
export type {
  ContentFormat,
  DocumentEvent,
  DocumentEventType,
  DocumentMeta,
  VersionMeta,
  VersionSummary,
  VersionDiff,
  LlmtxtRef,
  AttachmentOptions,
  AttachmentAccessMode,
  AttachmentSharingMode,
  AttachmentReshareOptions,
  AttachmentVersionOptions,
} from './types.js';

// ── Document Event Stream (T231) ───────────────────────────────
export { watchDocument } from './watch.js';
export type { DocumentEventLogEntry, WatchDocumentOptions } from './watch.js';

// ── SDK Types (re-exported for convenience) ────────────────────
export type { StorageAdapter } from './sdk/storage-adapter.js';
export type { LlmtxtDocumentOptions, CreateVersionOptions } from './sdk/document.js';
export { LlmtxtDocument } from './sdk/document.js';

export type {
  DocumentState,
  StateTransition,
  TransitionResult,
} from './sdk/lifecycle.js';

export type {
  VersionEntry,
  ReconstructionResult,
  PatchValidationResult,
  VersionDiffSummary,
} from './sdk/versions.js';

export type {
  ApprovalStatus,
  Review,
  ApprovalPolicy,
  ApprovalResult,
} from './sdk/consensus.js';

export type {
  VersionAttribution,
  ContributorSummary,
} from './sdk/attribution.js';

export type {
  StorageType,
  CompressionMethod,
  ContentRef,
  StorageMetadata,
} from './sdk/storage.js';

export type {
  PlannedSection,
  RetrievalPlan,
  RetrievalOptions,
} from './sdk/retrieval.js';

// ── Agent Identity (T222) ───────────────────────────────────────
export { AgentIdentity, bodyHashHex, buildCanonicalPayload, randomNonceHex } from './identity.js';
export type { SignatureHeaders, CanonicalPayloadOptions } from './identity.js';

// ── CRDT Collaborative Editing (T211) ────────────────────────────────────────
import { collaboration } from './runtime.js';

// Keep the root compatibility exports without evaluating the CRDT entry point.
export const subscribeSection: typeof import('./crdt.js').subscribeSection =
  (slug, sectionId, callback, options = {}) => collaboration().subscribeSection(slug, sectionId, callback, options);
export const getSectionText: typeof import('./crdt.js').getSectionText =
  (slug, sectionId, options = {}) => collaboration().getSectionText(slug, sectionId, options);
export type { SectionDelta, Unsubscribe, SubscribeSectionOptions } from './crdt.js';

// ── Awareness (T257) ─────────────────────────────────────────────────────────
export { setLocalAwarenessState, onAwarenessChange, getAwarenessStates } from './awareness.js';
export type { AwarenessState, AwarenessEvent, AwarenessEventType } from './awareness.js';

// ── Leases (T285) ────────────────────────────────────────────────────────────
export { LeaseManager, LeaseConflictError } from './leases.js';
export type { Lease, LeaseOptions } from './leases.js';

// ── Subscriptions / Differential (T301) ──────────────────────────────────────
export { subscribe, fetchSectionDelta } from './subscriptions.js';
export type { SubscribeOptions, SubscriptionEvent, SectionDeltaResponse } from './subscriptions.js';

// ── Topology Config (T436 + T457) ─────────────────────────────────────────────
export {
  TopologyConfigError,
  validateTopologyConfig,
  standaloneConfigSchema,
  hubSpokeConfigSchema,
  meshConfigSchema,
  topologyConfigSchema,
} from './topology.js';
export type {
  TopologyMode,
  TopologyConfig,
  StandaloneConfig,
  HubSpokeConfig,
  MeshConfig,
} from './topology.js';

// ── Backend Factory + Topology Backends (T439 / T443 / T446 / T449 / T452) ────
export {
  createBackend,
  HubSpokeBackend,
  MeshBackend,
  MeshNotImplementedError,
  HubUnreachableError,
  HubWriteQueueFullError,
} from './backend/factory.js';

// ── Mesh Backend Stub (T449) ───────────────────────────────────────────────────
export { MeshBackend as MeshBackendStub } from './mesh/index.js';

// ── Document Export Formatters (T427 / T438, T440, T442, T444) ────────────────
export {
  formatMarkdown,
  formatJson,
  formatTxt,
  formatLlmtxt,
} from './export/index.js';
export type { DocumentExportState, ExportOpts } from './export/index.js';
