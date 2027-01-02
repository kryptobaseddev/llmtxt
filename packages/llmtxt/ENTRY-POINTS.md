# Package entry points on Node

For portable code, import `llmtxt/identity`, `llmtxt/hash` or `llmtxt/similarity` directly. They work with WebAssembly disabled and build with Vite. In a browser, use `llmtxt/lmd/web` and `llmtxt/pack/web`. A bundler accepts `llmtxt/lmd` and `llmtxt/pack` without a warning, but they need Node when they run. No entry initializes WebAssembly, SQLite, Postgres or ONNX at import.

## Import measurements

Node 24.24.0, Linux x64, GitHub Actions [before](https://github.com/kryptobaseddev/llmtxt/actions/runs/52465272827/job/162303627673) (`ad5df00`, original package) and [after](https://github.com/kryptobaseddev/llmtxt/actions/runs/52468449968/job/162314059000) (`6bb68c9`). Each cell gives median import time in milliseconds over three fresh processes, then the count of distinct JS files including the entry point. Timing excludes process startup and tracing. Counts use a separate process with Node module hooks and exclude built-ins and binary files. Timings vary with the runner.

The graph columns list external packages, Node built-ins without their `node:` prefix and any core or CRDT entry. “None” means only package JS. Loro means `loro-crdt` with its own WASM. The core is the separate Rust WASM build. `ed25519` and `hashes` are from `@noble`. Neither run imported `yjs`, `postgres` or `onnxruntime-node`.

| Entry | Before ms / files | After ms / files | Before graph | After graph |
| --- | ---: | ---: | --- | --- |
| `llmtxt` | 84.26 / 124 | 25.52 / 48 | core WASM, CRDT API, ed25519, hashes, Loro, zod, crypto, fs, path, util | hashes, crypto, fs, path |
| `llmtxt/sdk` | 19.74 / 18 | 18.26 / 25 | core WASM, crypto, fs | hashes, crypto |
| `llmtxt/local` | 507.01 / 216 | 491.11 / 138 | core WASM, Drizzle, nanoid, zod, events, fs, path, crypto, sqlite | hashes, Drizzle, nanoid, events, fs, path, crypto |
| `llmtxt/remote` | 20.35 / 12 | 10.70 / 12 | core WASM, fs, path, crypto | fs, path, crypto |
| `llmtxt/cli` | 1.15 / 1 | 1.19 / 1 | none | none |
| `llmtxt/disclosure` | 12.14 / 3 | 1.88 / 3 | core WASM, fs | none |
| `llmtxt/similarity` | 12.13 / 3 | 2.32 / 2 | core WASM, fs | none |
| `llmtxt/hash` | new | 5.99 / 5 | — | hashes |
| `llmtxt/graph` | 11.81 / 3 | 1.84 / 3 | core WASM, fs | none |
| `llmtxt/crdt` | 22.37 / 3 | 1.60 / 2 | CRDT API, Loro, util, path, fs | CRDT API |
| `llmtxt/crdt-primitives` | 27.74 / 4 | 1.57 / 2 | core WASM, CRDT API, Loro, util, path, fs | CRDT API |
| `llmtxt/embeddings` | 5.94 / 1 | 6.43 / 1 | crypto, fs, path, os | crypto, fs, path, os |
| `llmtxt/pg` | 20.30 / 12 | 10.78 / 12 | core WASM, fs, path, crypto | fs, path, crypto |
| `llmtxt/export-backend` | 17.90 / 9 | 11.35 / 9 | core WASM, fs, path, crypto | fs, path, crypto |
| `llmtxt/identity` | 9.79 / 7 | 1.60 / 2 | ed25519, hashes | none |
| `llmtxt/transport` | 25.11 / 6 | 22.50 / 2 | ed25519, hashes, events, http, net | ed25519, events, http, net |
| `llmtxt/blob` | 503.13 / 200 | 12.44 / 13 | core WASM, Drizzle, nanoid, zod, crypto, fs, path | hashes, nanoid, crypto, fs, path |

### Entries added since then

Median of 15 fresh processes on one Mac (Apple silicon, Node 26.12.1), `main` at `6ec3f75` against this change. The table above comes from a Linux runner, so compare only within a table.

| Entry | Before ms | After ms | WASM at import before | after |
| --- | ---: | ---: | --- | --- |
| `llmtxt` (for scale) | 67.87 | 17.17 | yes | no |
| `llmtxt/lmd` | 8.66 | 1.96 | yes | no |
| `llmtxt/pack` | 9.27 | 1.82 | yes | no |
| `llmtxt/lmd/web` | 3.63 | 3.24 | no, `init()` loads it | no |
| `llmtxt/pack/web` | 3.11 | 3.05 | no, `init()` loads it | no |
| `llmtxt/leases` | 1.18 | 1.18 | no | no |

For a CLI with a module budget, prefer the narrow imports. The SDK loads seven more files than before, including the portable hash implementation. Local remains the slowest entry because it exposes the Drizzle schema.

## First use

- SHA-256 of strings and bytes uses the crypto module of Node when it exists, without importing it, and the existing Noble implementation elsewhere. Identity keeps Web Crypto for asynchronous body hashing and loads Ed25519 only for key operations. The Node root uses `timingSafeEqual` for digest comparison. FNV-1a, n-grams, shingles, MinHash, Jaccard and ranking run in TypeScript. CI compares the portable results with rebuilt Rust WASM.
- The old root consumed randomness and the identity and transport imports set Noble’s shared SHA-512 hook. Awareness now chooses an ID on demand and asynchronous signing requires no global setup. Zod creates its global registry on first schema access. Only `llmtxt/local` imports Drizzle table definitions. Its SQLite driver loads when opening the backend. Blob SQL loads on database access.
- Node resolves synchronous WASM bindings when a core operation runs. The existing core binary still contains Rust CRDT exports alongside other operations. Use `llmtxt/crdt` and `llmtxt/crdt-primitives` for collaboration. Even those defer the separate Loro runtime until use. The two root compatibility functions forward on demand. Loro remains required. No package code imports `yjs`, so it can move to optional peer status in a separate dependency change.

After building the package, run `node scripts/entry-points.mjs` from `packages/llmtxt` to repeat the measurements and import checks.
