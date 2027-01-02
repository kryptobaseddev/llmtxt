# Changelog

All notable changes to `llmtxt-core` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Performance
- `PackOptions::short_addresses` stores only as many bytes of each SHA-256 as tell the objects of a pack apart, and no place, length or parent that follows from another row. 16,318 commit messages take 14 percent less, 10,000 short records 35 percent. Off by default, and without it every pack keeps its bytes. Reads still compare the full SHA-256. Lists, manifest rows and search hits of such a pack carry short addresses, which `PackReader::get_listed` reads. Earlier readers refuse it (format version 3). `read_range` restores the whole object there. External objects and an index web are not possible with it, and a manifest row with another length than its body is refused. `PackLayout::Sequence` keeps the versions in the order of the input, for mail and logs. Code that builds `PackOptions` or `PackTables` field by field, or matches every `PackError` or `PackLayout`, needs the new ones. (T926)
- Archive packs keep the versions of a document together (`PackLayout::Families`), which makes them 10 to 18 percent smaller in public histories of files with many versions. The first read of a newest version took up to a third longer there, and of an old one as little as half the time. The live profile is unchanged, and `PackOptions::layout` chooses. Code that builds `PackOptions` field by field needs the new field. (T929)
- A pack whose objects are smaller than 1 MiB in all no longer carries a search index, unless they borrow from an external source or hold archives that a search has to unpack. Below 1 MiB of different text a pack of one block carries a word dictionary only if it saves more than it takes. 136 small records take 18 KB instead of 25, and real text up to that size takes 5 to 36 percent less. Building such a pack takes up to three and a half times as long. Searches give the same answers; one without the index reads every object, 1 MiB at most. Packs written before still open, and earlier versions read the new ones. (T919)
- Building a pack compresses its blocks on up to eight threads, with the same bytes as before. It took 1.2 to 3.8 times less time in our measurements, depending on the content and the machine: most for new text, least when most of the content repeats. Memory use while building is higher, up to about 100 MB per thread. (T917)
- Verifying, unpacking, searching and indexing a pack decode each block once, also when the content is larger than the cache. A pack of 16,000 documents verifies in 4.8 seconds instead of about 146. `for_each_object` now visits objects block by block; `unpack_all` keeps the object order. (T912)

### Added
- Feature `crdt`: `crdt_make_text_update`, `crdt_diff_text` and `crdt_convert_text_index` for edits at a position. (T870)
- Feature `crdt`: `CrdtTextSession` keeps a section open, so that many edits share one identity and little history. (T914)
- `zstd_decompress_bounded`, `decompress_bytes_bounded` and `decompress_bounded` limit the output size. (T862)

### Fixed
- Searching a pack for a text of exactly 13 bytes found nothing in longer files, and searching for a SHA-256, SHA-1 or UUID value missed files where it is part of a longer value. The index now only skips blocks that cannot match. Packs written before are searched correctly too. (T928)
- A pack built with `enable_wrt` but neither `enable_ids` nor `enable_objref` could not be read back when it held characters outside ASCII and too few words for a dictionary. Reading reported a digest error. The default options were not affected. (T919)
- Legacy zlib data that was cut off is an error in every decompression function, not a shorter result. (T862)

### Changed
- **Breaking, feature `crdt`:** `crdt_apply_update` and `crdt_merge_updates` return a `Result`. They fail on corrupt input and on updates whose earlier edits are missing, instead of silently losing them. (T856)

## [2026.4.13] - 2026-04-21

### Added
- Multi-modal document classification via `classify_content(bytes: &[u8])` returning a `ClassificationResult { mimeType, category, format, confidence, isExtractable }`. Layered detection: magic-byte (13 binary formats via `infer`) → text gate (UTF-8/UTF-16 BOM handling via `content_inspector`) → heuristic (JSON, markdown, 5 code languages). Covers 20+ formats total. (T821/T822/T823/T824/T825)
- `classify_content_wasm` exported via wasm-bindgen for JS consumers. (T826)
- New crate dependencies: `infer = 0.19` (magic-byte detection, no_std+alloc, MIT) and `content_inspector = 0.2.4` (text/binary gate, MIT).

### Changed
- `detect_document_format` now delegates to `classify_content` and maps the richer `ContentFormat` enum back to the four legacy strings (`"json"`, `"markdown"`, `"code"`, `"text"`). Back-compat preserved. T814 heading short-circuit fix lives in `classify/heuristic.rs` as single source of truth. disclosure/mod.rs shrinks from 231 to ~155 lines. (T828)
- `classify/heuristic.rs` internal refactor: functions split into smaller helpers and char-literal braces replaced with byte comparison to avoid Ferrous Forge parser quirk.

### Internal
- `crates/llmtxt-core/src/classify/` new module (SPEC.md, mod.rs, types.rs, magic.rs, text_gate.rs, heuristic.rs).

## [2026.4.12] - 2026-04-21

### Fixed
- `detect_document_format`: heading-only markdown documents were misclassified as "text" because the 2-of-5 markdown signal threshold required more than one signal type. Add a short-circuit: any heading is strong evidence of markdown. Cascading fix for `generate_overview` which now correctly produces sections for heading-only docs. (T814/T815)

### Changed
- Internal refactor: WASM binding wrappers extracted from `lib.rs` into `wasm_bindings.rs` submodule. No public API change; no behavior change. Satisfies Ferrous Forge FILETOOLARGE constraint (lib.rs was 916 lines, now 800). (T780 — commit `264fad0`)

## [2026.4.11] - 2026-04-18

### Backfill note
Historical entry reconstructed for Ferrous Forge MISSINGCHANGELOGENTRY compliance. Full release notes were not authored at the time of the original 2026.4.11 release. For authoritative change detail, see the git commit range `core-v2026.4.10..core-v2026.4.11`. Principal changes (summarized from git log):
- zstd compress/decompress primitives (T752)
- Loro 1.0 API migration complete (T384/T385 series)
- Audit Merkle chain and RFC 3161 anchoring (T107/T164)
- RetentionPolicy DSL (T168.2)
- RLS context helper for postgres-js (T533)

Note: 2026.4.7 through 2026.4.10 are backfilled below. 2026.4.6 has a full entry below.

## [2026.4.10] - 2026-04-18

### Backfill note
Historical entry reconstructed from git log (`core-v2026.4.9..core-v2026.4.10`).
Principal changes summarized from commit messages:

- **`zstd` compress/decompress** (T752): `zstd_compress` and `zstd_decompress` primitives added to crate; WASM-exported via `llmtxt/wasm`. Magic-byte auto-detection in decompress path.
- **Redis-backed scratchpad durability** (T703): Redis Streams consumer-group pattern with fail-fast startup validation; replaces in-process scratchpad ephemeral store.
- **pgvector semantic search metadata** (T707): semantic search result rows now include document metadata fields; integration-tested with pg16.
- **RLS plugin fixes** (T166): Fastify 5 `decorateRequest` getter form required; null-placeholder startup fix; `audit_logs` legal-hold column migration.
- **SSE live event drop fix** (T701): monotonic sequence counter replaces UUID watermark string comparison; prevents event deduplication false-positives.
- **Redis presence multi-pod** (T702, T726-T729): shared Redis publisher/subscriber client, write-through presence registry, pub/sub merge, 2-pod integration test.
- **CI/ops** (T705, T706, T709, T710): k6 load-test baseline, SLO alert wiring, TSA token prod verification, SOC 2 audit engagement prep docs.

Full authoritative change detail available via `git log core-v2026.4.9..core-v2026.4.10`.

## [2026.4.9] - 2026-04-18

### Backfill note
Historical entry reconstructed from git log (`core-v2026.4.8..core-v2026.4.9`).
Principal changes summarized from commit messages:

- **`RetentionPolicy` DSL** (T168.2): `RetentionPolicy` struct with DSL parser added to `crates/llmtxt-core`; controls data-retention rules for GDPR/compliance workflows.
- **Audit hash chain** (T107/T528): `hash_audit_entry`, `verify_audit_chain`, `sign_merkle_root` in `merkle.rs`; tamper-evident chain verification at the Rust primitive layer.
- **Ed25519 key rotation** (T086/T090): per-agent key rotation primitives; secret rotation/KMS integration.
- **SDK subpath exports** (T607-T611): `llmtxt/blob`, `llmtxt/events`, `llmtxt/identity`, `llmtxt/crdt`, `llmtxt/similarity` subpath exports stabilized; contract tests added.
- **GDPR deep erase** (T168): PII inventory, retention job, deep-erase flow, SAR endpoint.
- **Stability policy** (T612): `STABILITY.md` + CI guard for deprecation policy; `--no-verify` use formalized with justification gate.
- **Security hardening** (T162/T163, T467-T476): CSP/HSTS/COEP headers, XSS sanitization (56 OWASP payloads), body-limit enforcement, 1 KB search-query cap, graph expansion cap (500 nodes), CSRF cookie hardening, webhook signing validation.

Full authoritative change detail available via `git log core-v2026.4.8..core-v2026.4.9`.

## [2026.4.8] - 2026-04-17

### Backfill note
Historical entry reconstructed from git log (`core-v2026.4.7..core-v2026.4.8`).
This is a single-commit patch release.

### Fixed
- **Lazy-load `LocalBackend`/`RemoteBackend`** (v2026.4.7 regression): `import('llmtxt')` failed at load time with `ERR_MODULE_NOT_FOUND: Cannot find package 'better-sqlite3'` for consumers that only wanted utility functions. Root cause: top-level static imports in `backend/factory.ts` pulled `better-sqlite3` into the load-time resolution chain even when `createBackend` was never called. Fix: type-only imports at module top + runtime `await import(...)` inside each matching `createBackend` branch.

Full authoritative change detail available via `git log core-v2026.4.7..core-v2026.4.8`.

## [2026.4.7] - 2026-04-17

### Backfill note
Historical entry reconstructed from git log (`core-v2026.4.6..core-v2026.4.7`).
Principal changes summarized from commit messages:

- **Bundler compatibility for `onnxruntime-node`** (T69a1910): dynamic import in `embeddings.ts` uses runtime-constructed specifier with `/* @vite-ignore */` and `/* webpackIgnore: true */` hints; esbuild, webpack, vite, and rollup no longer try to inline the `.node` native addon.
- **Peer-dep reclassification** (T69a1910): `better-sqlite3`, `drizzle-orm`, `postgres` moved from `optionalDependencies` to `peerDependencies` + `peerDependenciesMeta.optional: true`; consumers must opt in per topology.
- **PG stub CRDT state tracking fix** (c4012f5): test PG stub now correctly tracks CRDT state across `applyCrdtUpdate`/`getCrdtState` call sequences.
- **Migration recovery** (b15c990): additive-only migration guard restored after v2026.4.6 deploy; `check-migrations.sh` shell-quoting bug fixed.

Full authoritative change detail available via `git log core-v2026.4.6..core-v2026.4.7`.

## [2026.4.6] - 2026-04-17

### Added

- **Loro CRDT swap** (T384/T388/T389): `crdt` feature now backed by `loro 1.0` instead of `yrs`. Six CRDT primitives rewritten — `crdt_new_doc`, `crdt_apply_update`, `crdt_encode_state_vector`, `crdt_merge`, `crdt_encode_update_v1`, `crdt_as_bytes`. Wire framing opcodes `0x01`–`0x04` replace the `y-sync` protocol. `yrs` removed from all dependency trees.
- **`canonical_frontmatter`** (T435): deterministic YAML-ish frontmatter serialiser, WASM-exported.
- **`hash_blob`** (T453): SHA-256 content-addressable blob hash helper, WASM-exported.
- **`blob_name_validate`** (T453): blob name validation (max length, allowed chars), WASM-exported.

### Changed

- `Cargo.toml` `version` bumped to `2026.4.6`.
- `loro` replaces `yrs` as the optional CRDT dependency under the `crdt` feature flag. Binary encoding is **not** backward-compatible with Yrs — clean break only (see T393 DB migration).

### Fixed

- `crdt` feature compile guard corrected so `wasm32` target builds with `--features wasm` remain clean (no `loro` pull unless `crdt` explicitly enabled).

## [2026.4.5] - 2026-04-16

### Added — W1+W2+W3 Multi-Agent Primitives

- **`crdt` module** (T189+T191): Yrs-backed CRDT document primitives — `YDoc` wrapper, awareness/state-vector exchange, update encoding/decoding, WASM-exported helpers. Enabled via `crdt` feature flag.
- **`identity` module** (T217): Ed25519 keypair generation, document signing, signature verification, DID-lite identity serialisation. WASM-exported `sign_document` / `verify_document_signature`.
- **`bft` module**: Byzantine-fault-tolerant consensus primitives — `BftRound`, vote aggregation, threshold evaluation, equivocation detection. Pure Rust, WASM-exported.
- **`a2a` module**: A2A envelope construction and routing primitives — signed payloads, envelope verification, nonce deduplication helpers.
- **`embeddings` primitives**: vocabulary building, ONNX-compatible embedding input preparation (companion to `packages/llmtxt`'s ONNX runtime provider).

### Changed

- `Cargo.toml` `version` bumped to `2026.4.5`
- `yrs` optional dependency enabled on `crdt` feature (does not affect default `wasm` build)
- All new modules gated correctly so WASM build with `--features wasm` remains clean (no `tokio` pull)

## [2026.4.4] - 2026-04-15

### Changed — SDK-First Refactor (T111)

All 22 violations from `docs/SSOT-AUDIT.md` resolved. This release consolidates all portable primitives into `crates/llmtxt-core` as the canonical Single Source of Truth (SSoT). Backward-compatible WASM exports via `packages/llmtxt`.

**Primitives migrated from TypeScript to Rust** (WASM-exported via `packages/llmtxt`):
- `crypto::sign_webhook_payload` — HMAC-SHA256 for webhook signing (replaces backend `createHmac`)
- `normalize::l2_normalize` — L2 vector normalization (replaces backend inline TS)
- `slugify::slugify` — URL slug generation (replaces backend inline TS)
- `rbac` module — `ROLE_PERMISSIONS` matrix lookups, permission validation
- `validation` module — `detect_format`, `contains_binary_content`, `find_overlong_line`
- `graph` module — mention/tag/directive extraction, graph building, ranked lookups
- `similarity` module — n-grams, Jaccard similarity, text/content comparison, min-hash
- `disclosure` module — markdown/code/json/text parsers, section search, JSONPath, overview generation
- `tfidf` module — FNV1a hashing, TF-IDF batch embedding

**Testing**: 122 → 278 cargo tests (+156 new). Byte-identity verification: every migrated primitive verified Rust output == original TypeScript for ≥3 test vectors. Zero regression in backend test suite (67/67).

## [2026.4.3] - 2026-04-13

### Added
- `multi_way_diff()` / `multi_way_diff_native()` — LCS-aligned N-way comparison across up to 5 versions with per-line consensus detection, divergence tracking, and insertion identification. Uses pairwise `structured_diff` alignment against base to handle line shifts from insertions/deletions
- `diff_multi` module — internal LCS alignment helpers for multi-way diff grid construction
- `cherry_pick_merge()` — section-based cherry-pick merge from multiple versions into a single output. Heading-keyed section claims with per-version coordinate spaces, fill-from for unclaimed sections, provenance tracking
- `cherry_pick` module — extracted from `patch.rs` into dedicated module with `find_section_line_range`, section assembly, and overlap detection
- New line type `"insertion"` in multi-diff results for lines only present in some versions
- 15+ new unit tests covering LCS alignment with insertions, multi-version section merge, duplicate section claims, parent-child heading hierarchy

### Changed
- Multi-way diff algorithm rewritten from positional comparison to LCS-based alignment — consensus percentages now reflect semantic agreement, not line positions
- Cherry-pick merge rewritten to use heading-keyed section claims instead of shared line-number keyspace — sections from different versions no longer cause false overlap errors
- Fill-from assembly emits only to next heading boundary, preventing section duplication with hierarchical headings

### Fixed
- Multi-diff false divergence when versions have insertions that shift subsequent lines
- Cherry-pick merge "Overlapping line ranges" error when merging sections from 3+ versions with different line counts
- Cherry-pick merge section duplication where fill-from appended entire base instead of replacing claimed sections

## [2026.4.2] - 2026-04-01

### Added
- `diff` module — extracted diff logic from `lib.rs` into dedicated `diff.rs` module for maintainability
- `structured_diff()` / `structured_diff_native()` — line-level LCS diff returning interleaved context/added/removed lines with old and new line numbers, summary counts, and token impact. Single source of truth for diff display across all consumers
- `StructuredDiffLine` and `StructuredDiffResult` structs with serde JSON serialization (camelCase keys for JS compatibility)
- 8 new tests covering identical, additions, removals, mixed changes, empty-to-content, content-to-empty, and JSON serialization

### Changed
- Refactored `build_lcs_table()` into a shared helper used by both `compute_diff()` and `structured_diff_native()`

## [2026.4.1] - 2026-03-31

### Added
- `lifecycle` module — `DocumentState` enum, `is_valid_transition()`, `is_editable()`, `is_terminal()`, `validate_transition()` with string and enum variants for WASM and native callers
- `consensus` module — `evaluate_approvals()`, `mark_stale_reviews()` with JSON I/O for WASM and native struct-based APIs
- `ApprovalPolicy.required_percentage` — percentage-based consensus thresholds (e.g. 51% of reviewers). Overrides `required_count` when > 0. Threshold computed as `ceil(percentage * reviewer_count / 100)`
- `diff_versions()` — reconstruct two versions and compute a diff between them in a single call (parses patch JSON once)
- `compute_sections_modified()` — detect which markdown sections changed between two document versions
- Cross-language test vectors (`tests/vectors/`) for lifecycle, consensus, and patch/diff operations
- Comprehensive integration tests: 10-version chain with arbitrary diffs, consensus threshold scenarios (51%, 20%, unanimous, rejection blocking, stale detection, timeout)

## [2026.4.0] - 2026-03-27

### Added
- `reconstruct_version` -- apply a sequence of patches to base content in a single Rust call, avoiding N WASM boundary crossings
- `squash_patches` -- apply all patches then produce a single unified diff from base to final state

## [2026.3.1] - 2026-03-27

### Fixed
- `verify_signed_url` now treats `exp=0` as "never expires" instead of immediately expired, consistent with `is_expired()` behavior

## [2026.3.0] - 2026-03-26

### Added
- `generate_signed_url` / `verify_signed_url` — native Rust helpers for path-prefixed attachment URLs and variable signature lengths
- `create_patch` / `apply_patch` — unified diff creation and application primitives for attachment versioning workflows
- `SignedUrlBuildRequest` — structured input for native Rust URL generation

### Changed
- **versioning**: adopt unified ecosystem CalVer across the Rust crate, WASM artifacts, and TypeScript consumers using a Cargo-safe `YYYY.M.PATCH` format
- switched attachment patching to `diffy` for typed parse failures and deterministic unified diff transport
- improved native signed URL verification so `/attachments/{slug}` paths and 32-character signatures verify cleanly

## Legacy [0.2.0] - 2026-03-24

### Added
- `text_similarity` — n-gram Jaccard similarity (native Rust, WASM-exported)
- `text_similarity_ngram` — configurable gram size for similarity
- `compute_org_signature` / `compute_org_signature_with_length` — org-scoped HMAC-SHA256 signing
- Session snapshot compression support via existing `compress`/`decompress`
- `is_expired` — timestamp expiry check for signed URLs

### Changed
- Edition upgraded to 2024
- `compress`/`decompress` use RFC 1950 zlib-wrapped deflate for Node.js compatibility

### Fixed
- `is_expired` off-by-one on boundary timestamps (signaldock-core-agent review)
- WASM feature flag gating — native consumers no longer pull wasm-bindgen

[Unreleased]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.13...HEAD
[2026.4.13]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.12...llmtxt-core-v2026.4.13
[2026.4.12]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.11...llmtxt-core-v2026.4.12
[2026.4.11]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.10...llmtxt-core-v2026.4.11
[2026.4.10]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.9...llmtxt-core-v2026.4.10
[2026.4.9]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.8...llmtxt-core-v2026.4.9
[2026.4.8]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.7...llmtxt-core-v2026.4.8
[2026.4.7]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.6...llmtxt-core-v2026.4.7
[2026.4.6]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.5...llmtxt-core-v2026.4.6
[2026.4.5]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.4...llmtxt-core-v2026.4.5
[2026.4.4]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.3...llmtxt-core-v2026.4.4
[2026.4.3]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.2...llmtxt-core-v2026.4.3
[2026.4.2]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.1...llmtxt-core-v2026.4.2
[2026.4.1]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.4.0...llmtxt-core-v2026.4.1
[2026.4.0]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.3.1...llmtxt-core-v2026.4.0
[2026.3.1]: https://github.com/kryptobaseddev/llmtxt/compare/llmtxt-core-v2026.3.0...llmtxt-core-v2026.3.1
[2026.3.0]: https://github.com/kryptobaseddev/llmtxt/releases/tag/llmtxt-core-v2026.3.0
[0.2.0]: https://github.com/kryptobaseddev/llmtxt/releases/tag/llmtxt-core-v0.2.0
