# Changelog

All notable changes to `llmtxt` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- `LocalBackend` no longer prints a warning when the optional `@vlcn.io/crsqlite` is not installed. `hasCRR` still tells whether sync is on, and `crsqliteRequired` still makes a missing extension an error. (T925)
- Package imports defer WebAssembly, Loro, Zod and database drivers until first use. The existing Node.js 24.16 minimum supports `process.getBuiltinModule` and synchronous access to the same ESM dependencies used by dynamic imports.
- Identity, similarity and the new `llmtxt/hash` subpath work with WebAssembly disabled. In Node, `hashContent` and `hashBlob` use the built-in crypto module, about nine times faster for 1 MB. (T913)
- `subscribeSection` and `getSectionText` now require an explicit `options.baseUrl` at runtime. A missing or blank address fails before any network request. The hosted service has closed.
- **Behaviour change in `llmtxt/crdt-primitives`:** `crdt_apply_update` and `crdt_merge_updates` now throw an `Error` when an update is corrupt or depends on edits that are missing. Before, those edits were silently lost. Pass the shared snapshot as the new `base` argument of `crdt_merge_updates` when updates build on earlier edits. A section already damaged by the old merge throws when a dependent update arrives. (T856, #17)
- `decompressSnapshot`, `decompressSessionData` and the PostgreSQL export refuse content that expands beyond 128 MiB. The first two take a `maxLen` argument to change that. (T862)

### Fixed
- `crdt_get_text`, `crdt_make_state`, `crdt_make_incremental_update` and `getSectionText` release their WebAssembly memory. Before, reading a large section a few hundred times in a loop could crash the process. (T870)
- Damaged or hostile collaboration data can no longer disable the package. Bytes that crash the engine give an `Error`, and the next call gets a new engine. Before, some hundred such calls made every later call fail until the process restarted. Packs and sessions that were open during a crash throw and have to be opened again. (T918)
- `crdt_get_text` and `crdt_make_incremental_update` throw for a state whose earlier edits are missing, instead of returning an incomplete text. (T918)
- `decompress` reports an error for legacy zlib data that was cut off. Before, it returned the readable part as if it were the whole document. (T862)
- Concurrent edits to one section are no longer dropped when they are merged without their base. `LocalBackend` applies replicated changes in one transaction, and mesh peers advance only after a matching signed receipt. (T856, #17)

### Added
- `llmtxt/lmd` (experimental): scanning, checked inclusion, safe HTML, citations, guarded edits, agent views, maps and graphs for Linked Markdown. (T857)
- `llmtxt/lmd/web` (experimental): the same functions for browsers and workers, loaded by an explicit `init`. `llmtxt/fixtures/lmd` holds versioned scan fixtures. (T857)
- `llmtxt/pack` and `llmtxt/pack/web` (experimental): build, list, read, search and verify lossless packs. (T857)
- `build()` of `llmtxt/pack` takes options: `maxBytes` raises the limit of 16 MiB of content to 512 MiB at most, and `profile: 'archive'` makes smaller packs that are slower to read. A pack holds up to 262,144 versions. (T923)
- `build()` of `llmtxt/pack` also takes `shortAddresses`, `order: 'sequence'` and `blockBytes`. The first two make packs of many short records smaller, the last one trades size for faster reads. In a pack with short addresses `list()` and `search()` give `sha256: null`. `list({ fullAddresses: true })` restores every version to give them. Unknown options and values of the wrong type now throw. (T926)
- `decompressBounded` and `zstdDecompressBytesBounded`: decompress with a maximum output size, so a small hostile input cannot fill memory. (T862)
- `crdt_make_text_update`, `crdt_diff_text` and `crdt_convert_text_index` in `llmtxt/crdt-primitives`: insert and delete at a position in a shared section, so two people can edit the same paragraph. (T870)
- `CrdtTextSession` in `llmtxt/crdt-primitives` keeps a section open for many edits. 1,000 one-letter edits take about 0.5 KB of history instead of 65 KB. (T914)
- `llmtxt/leases`: the existing `LeaseManager` module is now in the exports map. (#16)

## [2026.5.15] - 2026-05-29

### Changed
- **Driver migration: `better-sqlite3` → Node 24 built-in `node:sqlite`.** `LocalBackend` and the backend SQLite path now open via `DatabaseSync(path, { allowExtension: true })` + `enableLoadExtension(true)` before `loadExtension`; pragmas applied via `exec()`; `user_version` read via `prepare().get()`; the `applyChanges` transaction uses explicit `BEGIN`/`COMMIT`/`ROLLBACK` (node:sqlite has no `.transaction()` wrapper). cr-sqlite verified end-to-end under node:sqlite (extension load, `crsql_as_crr`, two-DB changeset roundtrip). `better-sqlite3` removed from runtime dependencies; `@vlcn.io/crsqlite` retained as a peer.
- **Drizzle ORM/Kit → `1.0.0-rc.3`** (from `beta.21`), aligning with the downstream consumer. Runtime driver is `drizzle-orm/node-sqlite`. RQBv2 dropped `schema` from the postgres-js config — removed the vestigial arg on the two PG call sites (the backend uses only the core query builder; no `defineRelations` rewrite needed). On-disk migrations untouched (additive-only contract preserved).
- **`engines.node` → `>=24.16`**; `@types/node` → `^24`. Aligns the Node floor with the consumer (node:sqlite stable on Node 24).
- All 2026.5.14 SQLite hardening preserved (busy_timeout/synchronous pragmas, cr-sqlite activation assertion, `CRR_TABLES` allowlist, `crsql_finalize()` on close).

### Known issues (pre-existing, tracked as follow-ups)
- cr-sqlite 0.16.3 refuses `crsql_as_crr()` on tables with non-PK unique indices (e.g. `documents.slug`), so live-CRR sync is non-functional with the current schema (surfaces only when the native binary is present; the default graceful-degradation path is unaffected).
- `getChangesSince`/`applyChanges` read `crsql_changes` columns via camelCase fields (`tableName`/`colVersion`/…) instead of the raw `table`/`col_version`/… — masked while the binary is absent.

## [2026.5.14] - 2026-05-29

### Fixed
- SQLite robustness: added `PRAGMA busy_timeout = 5000` and `PRAGMA synchronous = NORMAL` to both the embedded (`LocalBackend`) and web backend open paths, alongside the existing WAL + `foreign_keys=ON`. Prevents immediate `SQLITE_BUSY` under concurrent writers and aligns with the consumer pragma SSoT.
- cr-sqlite activation is now positively asserted via `crsql_db_version()`. A genuinely half-activated CRR layer (extension loads but `crsql_as_crr` did not take) throws loudly instead of silently degrading. Clean extension absence still honors the documented DR-P2-01 graceful-degradation path.
- Hardened `crsql_as_crr` table activation with a `CRR_TABLES` allowlist assertion (defense-in-depth against string interpolation in `_activateCRRTables`).

### Added
- `crsqliteRequired?: boolean` backend config — when set, a missing/failed cr-sqlite extension is fatal rather than degrading to local-only mode.

### Removed
- Loose untracked dev SQLite artifacts (`data.db`, `data.db-wal`, `data.db-shm`) from the repo working tree (gitignored; never committed).

## [2026.4.13] - 2026-04-21

### Added
- `classifyContent(input: string | Uint8Array | Buffer): ClassificationResult` — high-level multi-modal classifier covering 20+ formats (PDF, PNG, JPEG, WebP, AVIF, SVG, GIF, MP4, WebM, MP3, WAV, OGG, ZIP + markdown, JSON, JavaScript, TypeScript, Python, Rust, Go, plain text). UTF-8/UTF-16 BOM handling. Confidence-scored result. (T827)
- New exported types: `ClassificationResult`, `ContentCategory`, `ContentFormat`.

### Changed
- `detectDocumentFormat` (TS wrapper) now dispatches through the new `classify_content` Rust pipeline via the WASM binding, preserving the four legacy return strings. (T828)

## [2026.4.12] - 2026-04-21

### Fixed
- `multiWayDiff(base, versions)`: now accepts `string[]` in addition to a JSON-encoded string. Callers no longer need to `JSON.stringify` arrays themselves. Back-compat with JSON-string input preserved. (T816/T817)
- `LocalBackend.publishVersion` now awaits `indexDocument` so semantic search returns hits without manual sleeps. Latency impact: ~500ms warm / ~1s cold start. (T818/T819/T845)
- CLI `llmtxt search` returns results immediately after `llmtxt push-version` (was returning 0 results because fire-and-forget indexing was orphaned by process exit).

### Documentation
- README: new "Choosing the Right Similarity Metric" section disambiguating `contentSimilarity` (character n-gram Jaccard — use for dedup/near-duplicates) from `semanticConsensus` (embedding-based — use for cross-document semantic comparison). JSDoc `@remarks` and `@example` updates on related APIs. (T820)

## [2026.4.11] — 2026-04-19

### Fixed — T308 Capability Completions

- **T769 Cap 2**: Observer-bot uses dynamic section discovery + live `section.created` subscription; T308 Capability 2 now PASS (was PARTIAL).
- **T771 Cap 7**: 3 consensus-bots with distinct Ed25519 identities; BFT 3-quorum reachable; T308 Capability 7 now PASS (was PARTIAL).

### Added — Developer Experience & Ecosystem (T766-T768)

- **T766**: CI generated the archived Postman v2.1 collection (93 requests / 31 folders) from the OpenAPI schema.
- **T767**: The archived error catalog covered 113 error codes across 12 HTTP status codes.
- **T768**: OpenAPI prod fix — `/openapi.json` and `/docs/api` now return 200 on prod (image copy added); 76 paths, 93 operations, 0 validation errors.

### Added — Aggregate Documentation (T770)

- **T770**: Ecosystem polish aggregate doc at `claudedocs/agent-outputs/T765-ecosystem-polish.md`.

### Added — Reference Agents (T772-T775)

- **T772-T775**: Three standalone SDK examples: `examples/writer-agent/`, `examples/reviewer-agent/`, `examples/observer-agent/` with a top-level `examples/README.md`.

### Added — Contextual Embeddings (T776-T779)

- **T776-T779**: Sentence-transformers all-MiniLM-L6-v2 (384-dim) replaces TF-IDF as the semantic default; contextual similarity test (canines→dogs) passes.

### Added — Multi-Pod Production Verification

- Railway `replicas = 2`; live cross-pod verification documented in `claudedocs/agent-outputs/T765-prod-multipod-verify.md`.

## [2026.4.10] — 2026-04-19

### Fixed — Correctness & Reliability (T699-T701)

- **T699**: `/api/v1/compress` RLS ownership enforced — `owner_id` column marked `NOT NULL`; previously any authenticated user could compress documents they did not own.
- **T700**: CRDT WebSocket observer ordering fixed — server now sends initial document snapshot to new subscribers before streaming live updates, eliminating missed-state bugs (T308 Cap 2).
- **T701**: BFT SSE propagation fixed — UUID watermark comparison was string-ordered rather than integer-ordered, causing out-of-order or dropped events under concurrent BFT rounds (T308 Cap 7).

### Added — Infrastructure Hardening (T702-T706)

- **T702**: Redis-backed presence registry — presence state now survives pod restarts and scales horizontally across multiple backend replicas.
- **T703**: Redis-backed scratchpad durability — scratchpad entries persisted via Redis Streams + consumer group; no data loss on pod churn.
- **T704**: Enforced leases — `STRICT_LEASES` env flag activates server-side lease validation on every document `PUT`; clients with expired leases receive `423 Locked`.
- **T705**: TSA token production verification — timestamp tokens are now verified against the live TSA endpoint at read time; `/api/v1/audit/tsa/status` reports TSA reachability and last-token age.
- **T706**: SLO alerts live Grafana verification + the archived SLO verification runbook confirming all burn-rate alerts fire correctly under synthetic load.

### Added — Data & Search (T707-T708)

- **T707**: pgvector fully activated — semantic search now uses real embedding vectors; metadata index added; integration test + runbook in `docs/pgvector-runbook.md`.
- **T708**: zlib → zstd compression migration — new documents compressed with zstd; legacy zlib blobs detected via magic-byte fallback and decompressed transparently.

### Added — Observability & Compliance (T709-T710)

- **T709**: k6 load baseline + CI regression workflow — baseline latency/throughput captured; CI blocks on regressions >10% from baseline.
- **T710**: SOC 2 external audit engagement prep — controls inventory CSV, evidence vault structure, RFP template, and vendor package assembled under `docs/soc2/`.

## [2026.4.9] — 2026-04-18

### Added — Shared Primitives Subpath Contract (T550 tree)

Seven subpaths are now exported under a formal, versioned stability contract
(`STABILITY.md`). Breaking changes to any subpath surface trigger a minor bump.
All subpaths are tree-shakeable and covered by a dedicated contract test suite.

| Subpath | Provides |
|---|---|
| `llmtxt/blob` | `hashBlob`, `blobNameValidate`, `FilesystemBlobStore`, P2P changeset helpers |
| `llmtxt/crdt` | `crdtNewDoc`, `crdtApplyUpdate`, `crdtMergeUpdates`, `crdtStateVector`, `crdtDiffUpdate` (Loro WASM) |
| `llmtxt/events` | `EventBus`, `createEventBus`, typed event helpers for document + CRDT streams |
| `llmtxt/identity` | `AgentIdentity`, `signRequest`, `verifyRequestSignature`, `canonicalPayload` |
| `llmtxt/sdk` | `AgentSession`, `DocumentLifecycle`, `VersionStack`, `ConsensusEvaluator`, `RetrievalPlanner`, A2A routing |
| `llmtxt/similarity` | `textSimilarity`, `rankBySimilarity`, `minhashFingerprint`, `wordShingles` (Rust WASM) |
| `llmtxt/transport` | `UnixSocketTransport`, `HttpTransport`, `PeerTransport`, Ed25519 mutual handshake |

- Contract test suite: `packages/llmtxt/src/__tests__/subpath-contract.test.ts` — validates every export exists and is the expected type.
- CI guard: `scripts/check-subpath-exports.sh` — fails PR if any contracted export is removed without a version bump.
- `STABILITY.md` added to `packages/llmtxt/` documenting stability guarantees and deprecation policy.

### Added — Demo Harness 8/8 (T380/T381/T382)

- All 8 demo scenarios (progressive disclosure, agent collaboration, conflict resolution, BFT consensus, export/import, blob attachments, mesh sync, session lifecycle) now complete without errors.
- Demo harness integrated into CI; failures block release.

### Added — P0 Security Remediation (T108 — 10 items)

- CSP `Content-Security-Policy` + HSTS + `Cross-Origin-Embedder-Policy` / `Cross-Origin-Opener-Policy` headers on all routes (T162/T163).
- XSS sanitization via DOMPurify on all user-controlled display paths.
- Webhook delivery hardening: DLQ with exponential backoff, max-retry cap, dead-letter audit log (T165).
- PostgreSQL Row-Level Security (RLS) enabled on 21 tenant-scoped tables; no cross-tenant data leakage in any RLS-covered query (T166).
- Anonymous mode threat model: aggressive rate limits (10 req/min per IP), abuse fingerprinting, and explicit capability matrix (T167).

### Added — Tamper-Evident Audit Log (T164/T107)

- Merkle chain appended to every audit-log entry; root hash published to append-only `audit_roots` table.
- RFC 3161 timestamp token requested for each root hash; token stored alongside entry for offline verification.
- `GET /audit/:id/verify` returns Merkle proof + TSA token for any entry.

### Added — Graceful Shutdown (T092)

- `SIGTERM` handler drains in-flight requests (max 30 s), flushes event log, closes DB pool, emits `server.shutdown` event before exit.
- Health check at `GET /health` reports `{"status":"draining"}` during shutdown window.

### Added — Strict Release Runbook (T158)

- The archived release runbook included a gate-by-gate checklist (migrations verified, CI green, npm dry-run, crates.io dry-run, changelog entry, git tag, publish).
- CI enforces CHANGELOG entry presence before any publish step.

### Added — OpenAPI 3.1 (T169)

- `GET /docs/api` serves interactive Swagger UI backed by `openapi.json` generated at build time via `forge-ts`.
- Schema validated against OAS 3.1 spec on every CI run; schema drift fails the build.

### Added — SLO/SLI + Burn-Rate Alerts (T157)

- P50/P95/P99 latency SLOs defined for all API surface.
- Grafana alert rules: error-budget burn-rate alert (1 h + 6 h windows) pages on-call when burn rate exceeds 14×.
- SLO dashboard published at `docs/dashboards/slo.json`.

### Added — LLM-First Content Delivery (T014)

- SSR content negotiation: requests with `Accept: text/plain` or `Accept: text/markdown` receive raw document bodies without HTML wrapper.
- `llmtxt` envelope format available at `Accept: application/vnd.llmtxt+json`.

### Added — Frontend UX Polish + DiffViewer Rewrite (T030/T031)

- DiffViewer component rewritten with syntax-highlighted unified diff, side-by-side toggle, and section-level jump links.
- Version selector, token-budget labels, and multi-diff mode promoted to stable UI (previously behind feature flag).

### Added — Ed25519 Key Rotation + KMS Abstraction (T086/T090)

- `POST /keys/rotate` initiates a graceful key rotation: new key published, old key kept for verification for 7 days, then revoked.
- KMS abstraction layer: `LocalKms` (file-based, dev/test) + `AwsKmsAdapter` (production). Swap via `KMS_PROVIDER` env var.

### Added — GDPR Compliance Suite (T094/T168/T186/T187)

- `GET /me/export` generates a signed ZIP archive of all user data (documents, versions, events, audit log entries).
- `DELETE /me` triggers right-to-erasure: pseudonymizes all PII fields within 30 s, queues blob deletion, emits `gdpr.erasure` event.
- Retention policy: configurable `DATA_RETENTION_DAYS`; cron job purges expired rows and blobs nightly.
- Erasure log: every erasure request appended to `gdpr_erasure_log` table for DPA audit trail.

### Added — SOC 2 Type 1 Readiness (T184/T185/T188)

- Published a sub-processor list for the hosted service.
- Added a Data Processing Agreement (DPA) template for the hosted service.
- Data residency controls: `DATA_RESIDENCY_REGION` env var routes Postgres connections and S3 bucket writes to a named region.
- The archived SOC 2 readiness guide mapped controls to TSC CC6–CC9.

### Added — Monetization Foundation (T009/T010/T011)

- Usage tracking: every API call increments a per-tenant `api_calls` counter; daily roll-up to `usage_daily` table.
- Tier management: `free` (1 000 req/day, 10 MB blob), `pro` (100 000 req/day, 10 GB blob), `enterprise` (unlimited, custom).
- Stripe integration: `POST /billing/checkout` creates a Stripe Checkout session; webhook at `POST /billing/webhook` handles subscription events and writes tier to `tenants.tier`.
- Pro tier gate middleware: returns `402 Payment Required` with upgrade URL when free-tier limit exceeded.

### Fixed

- `pnpm biome ci .` clean — no lint errors introduced by this release.

## [2026.4.8] — 2026-04-17

### Fixed
- **Regression from v2026.4.7**: `import('llmtxt')` failed at load time with `ERR_MODULE_NOT_FOUND: Cannot find package 'better-sqlite3'` for consumers that only wanted utility functions (e.g. CLEO's `cleo docs generate` calling `generateOverview`). Root cause: `packages/llmtxt/src/backend/factory.ts` had top-level static `import { LocalBackend }` whose module graph pulled better-sqlite3 into the load-time resolution chain even when `createBackend` was never called. Fix: type-only imports at top of file + runtime `await import(...)` inside the matching createBackend branch. Module resolution now only happens when the consumer instantiates the specific topology that needs it.

## [2026.4.7] — 2026-04-17

### Fixed
- **Bundler compatibility for `onnxruntime-node`**: dynamic import in `embeddings.ts` now uses a runtime-constructed specifier + `/* @vite-ignore */` + `/* webpackIgnore: true */` hints. esbuild, webpack, vite, and rollup no longer try to inline the `.node` native addon. Verified with esbuild 0.28 bundle of `llmtxt` + `llmtxt/embeddings` — exit 0, no `--external` flag needed for the onnxruntime path.

### Changed
- `better-sqlite3`, `drizzle-orm`, `postgres` moved from `optionalDependencies` to `peerDependencies` + `peerDependenciesMeta.optional: true`. pnpm no longer auto-installs them — consumers must opt in per topology. Matches treatment of `onnxruntime-node` and `@vlcn.io/crsqlite`.
- README adds install matrix + esbuild/webpack/vite externalize list.

## [2026.4.6] - 2026-04-17

### Backfill note
Historical entry reconstructed from git log (`core-v2026.4.5..core-v2026.4.6`).
Principal changes summarized from commit messages:

- **Loro CRDT swap** (T384/T388/T389): Yrs CRDT backend replaced by `loro 1.0`. Six CRDT primitives rewritten — `crdt_new_doc`, `crdt_apply_update`, `crdt_encode_state_vector`, `crdt_merge`, `crdt_encode_update_v1`, `crdt_as_bytes`. Wire framing uses opcodes `0x01`–`0x04`; `y-sync` protocol removed.
- **cr-sqlite CRR integration** (T385/T401/T403): `@vlcn.io/crsqlite` optional peer dep; `LocalBackend` loads native extension when available; CRR column strategy documented.
- **P2P mesh + Ed25519 mutual handshake** (T386/T414/T415/T417-T420): peer discovery, transport, mesh sync engine, presence over mesh, A2A routing over mesh. `llmtxt mesh` CLI commands (`start`/`stop`/`status`/`peers`/`sync`).
- **AgentSession state machine** (T426/T431-T434/T437): `open`/`close`/`contribute` with `ContributionReceipt`; crash-recovery contract; 50-worker swarm integration test.
- **Export/import SSoT** (T427/T447/T450/T451/T454): `exportDocument`/`exportAll`/`importDocument` on Backend interface + HTTP routes; formatters for markdown, json, txt, llmtxt; determinism test.
- **Blob attachments** (T428/T460-T465): `attachBlob`/`getBlob`/`listBlobs`/`detachBlob`/`fetchBlobByHash`; HTTP routes with security; PostgresBackend S3/R2 + PG-LO adapter; hash-verify-on-read.
- **Hub-spoke topology** (T429/T465): 5-agent hub-spoke blob integration test; topology tests + mesh stub + failure modes (T443/T446/T449/T452).
- **`canonical_frontmatter`, `hash_blob`, `blob_name_validate`** (T435/T453): new WASM-exported Rust primitives exposed via `packages/llmtxt`.
- **`llmtxt session` CLI** (T445): `session start`/`session end` commands added to CLI.

Full authoritative change detail available via `git log core-v2026.4.5..core-v2026.4.6`.

## [2026.4.5] - 2026-04-16

This release ships the full Round 1+2+3 multi-agent foundation: CRDT/Yrs, signed Ed25519 identity, append-only event log, real-time presence/leases/diff-subscriptions (W1+W2), BFT consensus, agent scratchpad, A2A envelope routing (W3), a self-hosted observability stack (Grafana / Loki / Tempo / Prometheus / OTel collector / GlitchTip on Railway), OpenAPI schema generation with forge-ts integration, local semantic embeddings via pgvector + ONNX, four reference agents plus a `/demo` page, and a fully portable SDK offering `LocalBackend`, `RemoteBackend`, and `llmtxt` CLI — including a complete CLEO integration example. Also upgrades drizzle-orm/kit to `1.0.0-beta.21` and zod to `^4`.

### Added — Portable SDK / LocalBackend (T317)

**T332: RemoteBackend** (`llmtxt/remote`) — thin HTTP/WS client implementing the
full `Backend` interface. REST for CRUD, SSE for `subscribeStream`, WebSocket for
`subscribeSection`. Drop-in replacement for `LocalBackend` for remote deployments.

**T333: Backend contract test suite** — 25-test parameterised harness that
validates any `Backend` implementation against the full interface contract.
Covers documents, versions, lifecycle transitions, events, leases, scratchpad,
A2A, identity, and nonces.

**T334: Fastify LocalBackend plugin** (archived backend `local-backend-plugin.ts`)
— Fastify plugin that decorates the app with `fastify.localBackend`. New routes
can use the portable SDK without touching the existing Drizzle/Postgres layer.

**T335 + T336: `llmtxt` CLI binary** — `packages/llmtxt/src/cli/llmtxt.ts`
compiled to `dist/cli/llmtxt.js` and listed in `package.json bin`. Commands:
`init` (SQLite + Ed25519 keypair), `create-doc`, `push-version`, `pull`, `watch`,
`search`, `keys generate|list|revoke`, `sync`. Defaults to `LocalBackend`; use
`--remote <url>` for `RemoteBackend`.

**T337: `llmtxt sync`** — pulls remote events/documents not in local, pushes
local documents/events not in remote. State vector exchange for CRDT sections.

**T338: CLEO integration example** (`apps/examples/cleo-integration/index.ts`)
— runnable end-to-end example showing 4 patterns: task attachment docs, BFT
decision records, A2A coordination, real-time presence.

**T339: Docs** (archived docs `cleo-pm.mdx`) — documentation
page covering all 4 CLEO + LLMtxt integration patterns with working snippets.

**T340: Subpath exports** — `llmtxt/local`, `llmtxt/remote`, `llmtxt/cli` added
to `package.json` exports map with `types` + `import` entries.

**Build**: `build` script now copies `src/local/migrations` into `dist/local/migrations`
so the CLI and embedded consumers find migrations at runtime.

### Fixed

- **Migration idempotency** (7df5795): W2 leases (`20260416021212_natural_shiva`) and W3 BFT/A2A inbox (`20260416030000_w3_bft_a2a_inbox`) Postgres migrations are now fully idempotent — all `CREATE TABLE` / `CREATE INDEX` / `ADD CONSTRAINT` statements use `IF NOT EXISTS` guards and a redundant `ALTER TABLE` that caused Railway crash-loops on retry is removed.

## [2026.4.4] - 2026-04-15

### Changed — SDK-First Refactor (T111)

All 22 violations from `docs/SSOT-AUDIT.md` resolved. `crates/llmtxt-core` is now the canonical Single Source of Truth (SSoT) for all portable primitives. `packages/llmtxt` is a thin WASM wrapper + TypeScript types. archived backend imports only from the SDK — no more direct `node:crypto`, no more pure-TS re-implementations.

**Rust primitives added to `crates/llmtxt-core`** (WASM-exported via `packages/llmtxt`):
- `crypto::sign_webhook_payload` (HMAC-SHA256 for webhook signing) — replaces backend `createHmac`
- `normalize::l2_normalize` (L2 vector normalization) — replaces backend inline TS
- `slugify::slugify` — replaces backend inline TS
- `rbac` module (ROLE_PERMISSIONS matrix lookups) — replaces backend matrix + types
- `validation` module (`detect_format`, `contains_binary_content`, `find_overlong_line`) — replaces pure-TS re-implementations
- `graph` module (mentions, tags, directives, graph build + top rankings) — replaces pure-TS `graph.ts`
- `similarity` module (n-grams, jaccard, text/content similarity, min-hash, rank_by_similarity) — replaces pure-TS `similarity.ts`
- `disclosure` module with submodules (markdown/code/json/text parsers, search, jsonpath, generateOverview) — replaces pure-TS `disclosure.ts` (729 LoC → ~100 LoC wrapper)
- `tfidf` module (FNV1a hashing + TF-IDF batch embed) — replaces backend `LocalEmbeddingProvider`

**TypeScript types/constants now exported from `packages/llmtxt`**:
- `DocumentEventType`, `DocumentEvent`, `AuditAction`
- `Permission`, `DocumentRole`, `OrgRole`, `ROLE_PERMISSIONS`
- `CONTENT_LIMITS`, `API_VERSION_REGISTRY`, `CURRENT_API_VERSION`, `LATEST_API_VERSION`, `ApiVersionInfo`
- `VALID_LINK_TYPES`
- `COLLECTION_EXPORT_SEPARATOR`, `API_KEY_PREFIX`, `API_KEY_LENGTH`, `API_KEY_DISPLAY_LENGTH`
- `STATE_CHANGING_METHODS` (deduplicated from audit + csrf middleware)

### Deferred
T112 (NAPI-RS native bindings) deferred 2026-04-15 pending production benchmark evidence. WASM is the sole Rust→JS binding for `llmtxt` until benchmarks justify native.

### Testing
- Cargo tests: 122 → 278 (+156 new Rust tests for migrated primitives)
- Backend tests: 67/67 throughout — zero regression
- Byte-identity tests: every migrated primitive verified Rust output == previous TypeScript output for ≥3 vectors

## [2026.4.3] - 2026-04-13

### Added
- **multi-diff**: `multiWayDiff()` — LCS-aligned N-way comparison across up to 5 versions with per-line consensus, divergence, and insertion detection. WASM-backed via `multi_way_diff_wasm`
- **merge**: `cherryPickMerge()` — section-based cherry-pick merge from multiple versions. Heading-keyed claims, fill-from for unclaimed sections, provenance tracking. WASM-backed via `cherry_pick_merge_wasm`
- **types**: `MultiDiffResult`, `MultiDiffLine`, `MultiDiffVariant`, `MultiDiffStats`, `CherryPickResult`, `CherryPickProvenance`, `CherryPickStats` interfaces
- **types**: `"insertion"` line type added to `MultiDiffLine.type` union
- **backend**: `GET /documents/:slug/multi-diff?versions=2,3,4,5` — multi-version comparison endpoint
- **backend**: `POST /documents/:slug/merge` — cherry-pick merge endpoint with provenance in changelog
- **backend**: `agentId` alias accepted on PUT and POST /compress (maps to `createdBy`)
- **backend**: `targetState` alias accepted on POST /transition (maps to `state`)
- **backend**: HTTP 423 Locked response on PUT/merge/patch for LOCKED and ARCHIVED documents
- **backend**: `requireOwnerAllowAnon` middleware — anonymous doc owners can create signed URLs and transition state
- **backend**: Concurrent version creation wrapped in `BEGIN IMMEDIATE` transactions with retry on UNIQUE violation
- **backend**: Duplicate approval/rejection prevention (409 Conflict on second attempt from same reviewer)
- **backend**: Rejections cleared on REVIEW to DRAFT transition for fresh review cycles
- **backend**: autoLock race protection with atomic `WHERE state=REVIEW` check
- **frontend**: `MultiDiffViewer` component — version selector, consensus visualization, expandable divergent variants, insertion line rendering
- **frontend**: `MergeBuilder` component — cherry-pick merge UI with preview, provenance colors, inline validation
- **frontend**: Version selector dropdown on Content tab with "Version N of M" indicator
- **frontend**: Token stats clearly label original vs compressed counts
- **frontend**: Favicons, OG meta tags, Twitter cards, per-page dynamic OG tags
- **infra**: Cloudflare Configuration Rule bypassing bot detection for the hosted API

### Changed
- **backend**: Anonymous sessions can now use lifecycle transitions, approvals, rejections, patches, and signed URL creation
- **backend**: Merge provenance `fromVersion` uses actual DB version numbers instead of 0-based indices
- **backend**: Similarity results use `title` field instead of `sectionTitle` (consistent with overview/plan-retrieval)
- **frontend**: Renamed `state` variable to `docState` to avoid Svelte 5 `$state` rune collision (77 svelte-check errors resolved)

### Fixed
- Multi-diff false divergence when versions have line insertions/deletions (LCS alignment rewrite)
- Cherry-pick merge false "Overlapping line ranges" error on multi-version section merge
- Cherry-pick merge section duplication with hierarchical headings
- Concurrent version creation race condition (transaction + retry)
- HTTP 500 from async transaction callbacks in better-sqlite3 (switched to synchronous)
- Rejection permanently blocking consensus (now cleared on REVIEW to DRAFT)
- autoLock creating duplicate state transition records on simultaneous approvals
- LOCKED documents accepting write operations

## [2026.4.2] - 2026-04-01

### Added
- **diff**: `structuredDiff()` — WASM-backed structured line-level diff returning interleaved `{type, content, oldLine, newLine}` lines with summary counts. Replaces client-side patch parsing and backend set-based diff computation
- **types**: `StructuredDiffLine` and `StructuredDiffResult` interfaces exported from `llmtxt`

### Changed
- **diff**: Backend `/documents/:slug/diff` endpoint now returns `lines` array (structured diff) instead of `addedLines`/`removedLines` string arrays
- **diff**: Frontend `DiffViewer` consumes structured diff lines directly from API — no more client-side unified diff parsing
- **backend**: PUT `/documents/:slug` now upserts contributor records with accurate token stats via `structuredDiff()`
- **frontend**: `Contributor` type aligned to actual DB schema fields (`agentId`, `versionsAuthored`, `lastContribution`)
- **frontend**: Version list redesigned as compact table rows with columns for version, changelog, tokens, contributor, and date
- **frontend**: Side-by-side comparison view now highlights added/removed lines vs base version
- **frontend**: Edit page uses `invalidateAll()` before navigation to prevent stale data

## [2026.4.1] - 2026-03-31

### Added
- **consensus**: `ApprovalPolicy.requiredPercentage` — percentage-based consensus thresholds (e.g. 51% of reviewers). Overrides `requiredCount` when > 0. Threshold computed as `ceil(percentage * reviewerCount / 100)`

## [2026.4.0] - 2026-03-27

### Added
- **sdk**: `llmtxt/sdk` subpath export with collaborative document primitives
- **lifecycle**: `DocumentState` enum (DRAFT, REVIEW, LOCKED, ARCHIVED) and pure state transition validator `isValidTransition()`
- **lifecycle**: `StateTransition` type with full transition metadata (who, when, why, at which version)
- **versioning**: `VersionEntry` type and `reconstructVersion()` for rebuilding any version from a patch stack
- **versioning**: `validatePatchApplies()` for pre-flight patch conflict detection
- **versioning**: `squashPatches()` to compose consecutive patches into one
- **attribution**: `ContributorSummary` and `VersionAttribution` types with `buildContributorSummary()` and `attributeVersion()` helpers
- **consensus**: `ApprovalStatus` enum, `Review`, `ApprovalPolicy` types, and `evaluateApprovals()` pure evaluation logic
- **storage**: `ContentRef` type abstracting inline blobs vs object-store references
- **retrieval**: `planRetrieval()` token-budget-aware section planning using disclosure primitives
- **exports**: tree-shakeable subpath exports for `llmtxt/disclosure`, `llmtxt/similarity`, `llmtxt/graph`

### Changed
- **package**: renamed from `@codluv/llmtxt` to `llmtxt` (unscoped, shorter imports)
- **structure**: renamed `packages/core/` to `packages/llmtxt/` to match npm package name
- **description**: updated to reflect SDK capabilities alongside primitives

## [2026.3.1] - 2026-03-27

### Fixed
- **signed-url**: `verify_signed_url` now treats `exp=0` as "never expires" instead of immediately expired, aligning with `is_expired()` behavior

## [2026.3.0] - 2026-03-26

### Added

- **patching**: `createPatch` and `applyPatch` unified-diff helpers backed by the Rust core for deterministic attachment versioning workflows
- **client**: `reshare`, `addVersion`, `addVersionFromContent`, and `createVersionPatch` helpers for attachment lifecycle and version submission
- **types**: `AttachmentSharingMode`, `AttachmentReshareOptions`, `AttachmentVersionOptions`, and `AttachmentVersionResult` support for consumers integrating attachment APIs

### Changed

- **versioning**: adopt unified ecosystem CalVer across the Rust crate, WASM artifacts, and TypeScript package consumers using a Cargo-safe `YYYY.M.PATCH` format
- **client**: keep `resign` as a backward-compatible alias while standardizing on `reshare`
- **signed-url**: support configurable path prefixes and signature lengths when generating URLs
- **signed-url**: verify URLs using the actual signature length and final path segment so `/attachments/{slug}` URLs verify correctly
- **build**: add `build:wasm`, `build:all`, and `validate` scripts for release-ready consumer artifacts

## Legacy [0.4.0] - 2026-03-23

### Added

- **compression**: deflate compress/decompress, base62 encoding/decoding, SHA-256 hashing, token estimation, compression ratio calculation
- **schemas**: Zod validation schemas for JSON/text/markdown formats, `prompt-v1` predefined schema, schema registry with type exports
- **validation**: format auto-detection, content validation against schemas, `autoValidate` convenience function
- **disclosure**: progressive disclosure utilities -- document overview generation, section extraction, line-range access, content search (string + regex), JSONPath queries, TOC generation
- **cache**: generic LRU cache with configurable TTL, max size, and hit/miss statistics
- **signed-url**: HMAC-SHA256 signed URL generation and verification -- conversation-scoped, time-limited, with timing-safe comparison

[Unreleased]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.13...HEAD
[2026.4.13]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.12...core-v2026.4.13
[2026.4.12]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.11...core-v2026.4.12
[2026.4.11]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.10...core-v2026.4.11
[2026.4.10]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.9...core-v2026.4.10
[2026.4.9]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.8...core-v2026.4.9
[2026.4.8]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.7...core-v2026.4.8
[2026.4.7]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.6...core-v2026.4.7
[2026.4.6]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.5...core-v2026.4.6
[2026.4.5]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.4...core-v2026.4.5
[2026.4.4]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.3...core-v2026.4.4
[2026.4.3]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.2...core-v2026.4.3
[2026.4.2]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.1...core-v2026.4.2
[2026.4.1]: https://github.com/kryptobaseddev/llmtxt/compare/core-v2026.4.0...core-v2026.4.1
[2026.4.0]: https://github.com/kryptobaseddev/llmtxt/releases/tag/core-v2026.4.0
[2026.3.1]: https://github.com/kryptobaseddev/llmtxt/releases/tag/core-v2026.3.1
[2026.3.0]: https://github.com/kryptobaseddev/llmtxt/releases/tag/core-v2026.3.0
[0.4.0]: https://github.com/kryptobaseddev/llmtxt/releases/tag/core-v0.4.0
