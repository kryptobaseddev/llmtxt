# LTXP v2 Binary & Table Format Specification (Implemented in `crates/llmtxt-core/src/pack/`)

This document specifies the exact on-wire byte layout, SQL table layout, versioned stage and codec identifiers, safety invariants, and git reference encoding implemented by `llmtxt_core::pack` (task T853).

All multi-byte fixed integers are **little-endian**. Variable-length unsigned integers use **unsigned LEB128** (`varint`, max 5 bytes for `u32`, max 10 bytes for `u64`). Signed deltas use **ZigZag encoding** (`(n << 1) ^ (n >> 63)`). Every reader enforces [`Limits`] before allocating and never panics or executes `unsafe` code on untrusted input.

---

## 1. Flat-File Binary Layout (`LTXPACK2` ... `LTXPEND2`)

```
+-------------------------------------------------------------------+
| Header (12 bytes)                                                 |
|   magic:   [u8; 8] = "LTXPACK2"                                   |
|   version: u32 LE  = 2                                            |
+-------------------------------------------------------------------+
| Blocks Section (variable, starts at offset 12)                    |
|   block[0].data || block[1].data || ... || block[B-1].data        |
+-------------------------------------------------------------------+
| Tables Section (variable, at tables_off)                          |
|   compressed_tables_blob (coded with tables_codec_id)             |
+-------------------------------------------------------------------+
| Index Section (variable, at index_off, length index_len)          |
|   varint  block_count (B)                                         |
|   repeat B times:                                                 |
|     varint   id (must equal sequential index 0..B)                |
|     lstr     method (UTF-8 codec id, e.g. "zstd/1", "xz/1")       |
|     varint64 offset (byte offset in file >= 12)                   |
|     varint64 comp_len                                             |
|     varint   raw_len (uncompressed block length)                  |
|     [u8; 32] sha256 (SHA-256 of UNCOMPRESSED block bytes)         |
|   lstr     tables_codec_id                                        |
|   varint64 tables_off                                             |
|   varint64 tables_comp_len                                        |
|   varint64 tables_raw_len                                         |
|   [u8; 32] tables_raw_sha256 (SHA-256 of uncompressed tables)     |
+-------------------------------------------------------------------+
| Footer (EXACTLY 56 bytes, at file_len - 56 .. file_len)           |
|   index_off:    u64 LE                                            |
|   index_len:    u64 LE                                            |
|   index_sha256: [u8; 32] (SHA-256 of bytes[index_off..+index_len])|
|   magic:        [u8; 8] = "LTXPEND2"                              |
+-------------------------------------------------------------------+
```

**Verification order on open**:
1. Check `len >= 68`, header magic `LTXPACK2`, `version == 2`, and footer magic `LTXPEND2`.
2. Check `index_off >= 12`, `index_off + index_len == len - 56`, `index_len <= Limits::max_table_len`.
3. Verify `SHA-256(bytes[index_off..index_off + index_len]) == footer.index_sha256`.
4. Decode block directory and tables directory; validate every offset and length against `index_off` and `Limits`.
5. Decompress `tables_blob` through `CodecRegistry::get(tables_codec_id)` (unknown codec fails immediately) and verify `tables_raw_sha256`.
6. On block read, decompress via `CodecRegistry::get(block.method)` and verify `SHA-256(raw_block) == block.sha256`.
7. On object read, validate every declared stage id against `StageRegistry`, invert stages, and verify `SHA-256(restored) == object.sha256`.

---

## 2. Logical Tables Layout (`PackTables` / SQLite & Postgres)

The core crate exposes `PackTables` with zero database dependencies. Hosts persist these rows to SQLite or Postgres (e.g. `examples/ltxp.rs` uses `rusqlite` dev-dependency):

### SQL Schema (SQLite / Postgres portable)

```sql
CREATE TABLE blocks (
    id      INTEGER PRIMARY KEY,
    method  TEXT    NOT NULL,   -- versioned codec id ("zstd/1", "xz/1", "raw/1")
    raw_len INTEGER NOT NULL,
    sha256  BLOB    NOT NULL,   -- 32-byte SHA-256 of uncompressed block bytes (BYTEA in Postgres)
    data    BLOB    NOT NULL    -- compressed block payload (BYTEA in Postgres)
);

CREATE TABLE objects (
    id      INTEGER PRIMARY KEY,
    sha256  BLOB    NOT NULL UNIQUE, -- 32-byte SHA-256 of original object bytes
    raw_len INTEGER NOT NULL,
    block   INTEGER NOT NULL,        -- primary block ordinal (0 for external objects)
    start   INTEGER NOT NULL,        -- start offset in block if contiguous single-chunk, else 0
    len     INTEGER NOT NULL,        -- byte length in block if contiguous single-chunk, else 0
    stages  TEXT    NOT NULL         -- ordered ASCII stage ids applied to this object
);

CREATE TABLE identifiers (
    kind        TEXT    PRIMARY KEY, -- "sha256" | "sha1" | "uuid" | "objref_masks"
    width       INTEGER NOT NULL,    -- 32 | 20 | 16 | 0
    entries     BLOB    NOT NULL,    -- sorted concatenated fixed-width binary entries
    mask_width  INTEGER NOT NULL,    -- 0..=8 bytes per block bitmask
    block_masks BLOB    NOT NULL     -- optional per-entry block bitmask for exact ID search
);

CREATE TABLE ext_references (
    obj_id   INTEGER PRIMARY KEY,
    kind     TEXT    NOT NULL,       -- external source kind, e.g. "git"
    group_id INTEGER NOT NULL,       -- similarity-clustered external search group
    locator  BLOB    NOT NULL        -- opaque source locator bytes
);

CREATE TABLE meta (
    k TEXT PRIMARY KEY,
    v BLOB NOT NULL
);
```

> **Compact SQLite serialization note** (`examples/ltxp.rs`): Persisting `objects`, `chunks`, `identifiers`, and `ext_references` as one compressed `tables_blob` inside `meta` alongside the normalized `blocks` table cuts SQLite B-tree page overhead to ~16–28 KB while staying 100% isomorphic to `PackTables`.

### `tables_blob` Binary Encoding (Columnar, Deterministic)

1. **Chunks**: `varint(C)`, monotonic `varint(delta_block_id)` x `C`, `varint(chunk_len)` x `C` (offsets reconstructed per block).
2. **Stage dictionary**: `varint(S)`, sorted `lstr(stage_id)` x `S`.
3. **Objects** (sorted deterministically: packed objects by SHA-256 ASC, then external objects by SHA-256 ASC):
   - `varint(N)`, `[u8; 32]` `sha256` x `N`, `varint(raw_len)` x `N`, `varint(block)` x `N`, `varint(start)` x `N`, `varint(len)` x `N`.
   - Per-object stages: `varint(k)`, `varint(stage_dict_idx)` x `k`.
   - Per-object slice chunk recipes: `varint(num_slices)`, then per slice `varint(num_refs)` tagged varints:
     - Low bit `0`: local chunk, `(zigzag(delta_cid) << 1)`.
     - Low bit `1`: borrowed external chunk, `(ext_obj_idx << 1) | 1`, `varint(offset)`, `varint(len)`.
   - Sparse unwrap trees: `varint(U)`, then `varint(obj_id)` + recursive `StoredUnwrapTree`.
4. **Identifiers**: `varint(I)`, then `(lstr(kind), u8(width), lbytes(entries), u8(mask_width), lbytes(block_masks))` x `I`.
5. **External references**: kind dictionary (`varint(K)`, sorted `lstr(kind)`), then `varint(R)`, columnar `varint(obj_id)`, `varint(kind_idx)`, `varint(group_id)`, `lbytes(locator)`.
6. **Meta**: `varint(M)`, sorted by key `(lstr(k), lbytes(v))` x `M`.

---

## 3. Versioned Stage Identifiers

Stages execute in pack order; every stage is accepted for an object **only if running its inverse at pack time reproduces the exact input bytes**. Any reader encountering an unregistered stage id fails the affected object with `PackError::UnknownStage` and never guesses.

| Stage ID | Role | Representation & Inverse |
|---|---|---|
| `b64/1` | Canonical Base64 unwrap | Excavates canonical standard Base64 spans (`encode(decode(s)) == s`) wrapping ZIP archives. Inverse re-encodes with standard Base64. |
| `zip/1` | ZIP container peel | Parses ZIP Central Directory & Local File Headers; excises reproducible DEFLATE streams while preserving exact headers, gaps, and Central Directory in `zip_skeleton`. Supports nesting up to depth 4 (`Limits::max_unwrap_depth`). |
| `deflate/1` | Exact DEFLATE re-synthesis | Per-member recipe tag: `0x01 <u8 level>` = stock zlib raw DEFLATE (`wbits=-15, memLevel=8`, feature `pack-zlib`); `0x02 <lbytes corrections>` = pure-Rust `preflate-rs` correction stream (feature `pack-preflate`, platform-independent for any DEFLATE encoder). Unmatched streams stay pass-through in `zip_skeleton`. |
| `chunk/1` | Structural chunking & borrowing | Splits Markdown on headings/paragraphs/lines and JSON on depth-1/2 commas (exact byte slices), deduplicates locally via BLAKE2b-128 + byte equality, orders relatives adjacent via SimHash-TSP, and borrows exact slices (`>= 32` B structural, `>= 64` B line) from external `Source` objects at 0 byte cost. |
| `objref/1` | Cross-object SHA-256 ref | Replaces 64-hex lowercase SHA-256 tokens matching any object in `objects` with `0xFA <varint obj_id>`. Inverse formats lowercase hex of `objects[obj_id].sha256`. |
| `ids/1` | Typed binary identifier dict | Replaces remaining 64-hex SHA-256 (`0xFB <varint>`), 40-hex SHA-1 (`0xFC <varint>`), and 36-char lowercase UUID (`0xFD <varint>`) with sorted fixed-width binary entries in `identifiers`. Escapes literal bytes `>= 0x80` as `0xFF <byte>`. Optional per-entry block bitmasks answer exact identifier queries with zero text index. |
| `wrt/1` | High-bit Word Replacement | Corpus-adapted dictionary stored front-coded in `meta["wrt_dict"]`. Maps top 80 words to 1 byte (`0x80..=0xCF`) and up to 10,668 words to 2 bytes (`0xD0..=0xF9`, `0x01..=0xFE`), passing `0xFA..=0xFF` untouched. |
| `derive/1` | External `Source` reference | Marks objects stored out-of-band in a declared external `Source` (`ext_references`). Reader fetches via `Source::fetch`/`fetch_batch` and always verifies SHA-256. |

---

## 4. Versioned Block Codec Identifiers

| Codec ID | Availability | Notes |
|---|---|---|
| `zstd/1` | Always (`pack` feature, including `wasm32-unknown-unknown`) | Default for `PackOptions::live()`. |
| `raw/1` | Always (`pack` feature) | Uncompressed pass-through (exact length checked). |
| `xz/1` | Optional (`pack-xz` feature, native) | LZMA2/xz (`level 0..=9`, optional extreme mode). Default for `PackOptions::archive()` when enabled. |

---

## 5. Git Reference Encoding (`kind = "git"`) & Unreachable Commit Behavior

For project-conditional packs backed by a read-only git repository (`examples/ltxp.rs`):

- `meta["git_base_commit"]` stores the **immutable 20-byte SHA-1 commit OID** resolved from `origin/main` at pack time (never a floating branch name).
- Each `ext_references` row with `kind = "git"` carries a tagged `locator`:
  - `0x01 <varint tree_idx>` (**2–3 bytes**): blob exists in the sorted, deduplicated blob OID list produced by `git ls-tree -r <base_commit>`. Saves 18 bytes per `origin/main` blob (2,478 blobs on `corpus-v1`).
  - `0x00 <[u8; 20] blob_oid>` (**21 bytes**): historical git blob not present in `<base_commit>` (fetched directly via `git cat-file --batch`).
- **When the pinned commit is not reachable** (e.g. shallow clone, force-pushed/GCed commit, or wrong repository):
  - `git ls-tree -r <base_commit>` fails cleanly on the first tree-indexed lookup, returning `SourceError::Unreachable` -> `PackError::ExternalSourceError(SourceError::Unreachable(_))`.
  - Objects encoded with `0x00 <oid>` remain readable as long as their blob OIDs exist in the object database; packed objects that do not borrow chunks from unreachable external objects remain readable with `source: None`.
  - Even if a malicious or corrupted repo returns different bytes for a valid OID, `PackReader` always checks `SHA-256(fetched) == object.sha256` and rejects mismatches with `PackError::ExternalDigestMismatch`.

---

## 6. Improvements Over Draft 2 of `ltxp-lmd-engine-spec`

1. **Pluggable `wrt/1` stage**: Draft 2 §3.2 did not include a word-replacement transform. Adding `wrt/1` as an explicit, self-verifying high-bit stage (`0x80..=0xF9`, non-overlapping with `0xFA..=0xFF`) cuts compressed text by 7.7%–10.6% on top of `zstd/1` and `xz/1`, accelerates packing by ~35%, and doubles effective block window coverage.
2. **Dual `deflate/1` recipes (`0x01` stock zlib + `0x02` `preflate-rs`)**: Combines 2-byte recipes for stock zlib streams with pure-Rust platform-independent `preflate-rs` reconstruction for arbitrary DEFLATE encoders (zlib-ng, miniz, Go, zopfli).
3. **Vocab-free Hybrid Bit-Plane Search Index (`pack_search_index` / `ext_search_index`)**: Stored in `meta` with a 4-byte uncompressed length prefix so any pluggable `meta_codec` decodes it safely; covers both packed blocks and external `Source` objects in ~82 KB with guaranteed zero false negatives, alongside `ids/1` zero-vocab block masks.
4. **Pinned immutable `git_base_commit` + sorted `ls-tree` index locators**: Reduces `origin/main` git references from 21 bytes to 2–3 bytes without depending on a mutable branch ref.
5. **Batched `Source::fetch_batch`**: Extends `Source::fetch` with a default-implemented batch method so git hosts stream hundreds or thousands of blobs in one `git cat-file --batch` pipe (~250 MB/s).
