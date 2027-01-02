# LTXP v2 Binary & Table Format Specification (`crates/llmtxt-core/src/pack/`)

This document specifies the exact on-wire byte layout, portable SQL table layout, two-tier history layout, typed read outcomes, read-only `CLEODOC1` importer, and versioned stage/codec identifiers implemented by `llmtxt_core::pack` (T853 & T868).

**Core principles**:
- **Standalone by default**: Cleo Docs alone is the source of truth. Nothing depends on git, and there is no language model anywhere in the engine. The generic external [`Source`] hook is off by default and labelled experimental.
- **Small & WASM-safe**: `zstd/1` is the default codec on native and `wasm32-unknown-unknown`. `xz/1` (`pack-xz`), stock `zlib` (`pack-zlib`), and `preflate-rs` (`pack-preflate`) are optional Cargo features never compiled by default consumers.
- **Memory-safe & deterministic**: All multi-byte fixed integers are **little-endian**. Unsigned variable integers use **unsigned LEB128** (`varint`); signed deltas use **ZigZag encoding**. Readers enforce [`Limits`] (including `max_blocks_per_read`) before allocating and never execute `unsafe` code or panic on untrusted input.

---

## 1. Flat-File Binary Layout (`LTXPACK2` ... `LTXPEND2`)

```
+-------------------------------------------------------------------+
| Header (12 bytes)                                                 |
|   magic:   [u8; 8] = "LTXPACK2"                                   |
|   version: u32 LE  = 2, or 3 with short addresses (section 2.1)   |
+-------------------------------------------------------------------+
| Blocks Section (variable, starts at offset 12)                    |
|   block[0].data || block[1].data || ... || block[B-1].data        |
|   (in the order the writer chose, see section 3)                  |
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

---

## 2. Logical SQL Tables Layout (`PackTables` — SQLite & Postgres Portable)

The core crate exposes `PackTables` with zero database dependencies (`rusqlite` is never linked into `llmtxt-core`). Every index table (`identifiers`, `ref_graph`, `search_index`) is **optional** and **rebuildable** directly from `blocks`, `objects`, and `manifest`.

### Core Storage Tables

```sql
CREATE TABLE blocks (
    id      INTEGER PRIMARY KEY,
    method  TEXT    NOT NULL,        -- versioned codec id ("zstd/1", "raw/1", optional "xz/1")
    raw_len INTEGER NOT NULL,
    sha256  BLOB    NOT NULL,        -- 32-byte SHA-256 of uncompressed block bytes (BYTEA in Postgres)
    data    BLOB    NOT NULL         -- compressed block payload (BYTEA in Postgres)
);

CREATE TABLE objects (
    id      INTEGER PRIMARY KEY,
    sha256  BLOB    NOT NULL UNIQUE, -- 32-byte SHA-256 of original object bytes (deduplicated; short in 2.1)
    raw_len INTEGER NOT NULL,
    block   INTEGER NOT NULL,        -- primary block ordinal (0 for external objects)
    start   INTEGER NOT NULL,        -- start offset in block if contiguous single-chunk, else 0
    len     INTEGER NOT NULL,        -- byte length in block if contiguous single-chunk, else 0
    stages  TEXT    NOT NULL         -- ordered ASCII stage ids applied to this object
);

-- Logical manifest: separate from payload deduplication. Multiple aliases may share one sha256.
-- Listing and querying this table NEVER decompresses any block.
CREATE TABLE manifest (
    task               TEXT    NOT NULL,
    slug               TEXT    NOT NULL,
    version_uid        TEXT    NOT NULL,
    parent_version_uid TEXT,
    mime               TEXT    NOT NULL,
    sha256             BLOB    NOT NULL,
    byte_size          INTEGER NOT NULL,
    PRIMARY KEY (task, slug, version_uid)
);
CREATE INDEX idx_manifest_sha256 ON manifest (sha256);

CREATE TABLE meta (
    k TEXT PRIMARY KEY,
    v BLOB NOT NULL
);
```

### Optional, Rebuildable Index Tables (Agent-Traversable in SQL)

```sql
-- 1. Typed binary identifier dictionary (rebuildable via PackReader::rebuild_identifier_index)
CREATE TABLE identifiers (
    kind        TEXT    PRIMARY KEY, -- "sha256" | "sha1" | "uuid" | "objref_masks"
    width       INTEGER NOT NULL,    -- 32 | 20 | 16 | 0
    entries     BLOB    NOT NULL,    -- sorted concatenated fixed-width binary entries
    mask_width  INTEGER NOT NULL,    -- 0..=8 bytes per block bitmask
    block_masks BLOB    NOT NULL     -- optional per-entry block bitmask for exact ID search
);

-- 2. Host-supplied reference graph (rebuildable via PackReader::rebuild_ref_graph / rebuild_sha256_ref_graph)
CREATE TABLE ref_graph (
    from_id TEXT NOT NULL,
    to_id   TEXT NOT NULL,
    kind    TEXT NOT NULL,           -- e.g. "pull-in", "sha256", "link", "supersedes"
    PRIMARY KEY (from_id, to_id, kind)
);
CREATE INDEX idx_ref_graph_to ON ref_graph (to_id, kind);

-- 3. Literal-search index bit-planes (rebuildable via PackReader::rebuild_search_index)
--    Our writer leaves it out when all objects together are smaller than 1 MiB and none
--    borrows from an external source.
CREATE TABLE search_index (
    scope       TEXT    NOT NULL,    -- "pack" | "external"
    group_id    INTEGER NOT NULL,    -- block or external-group ordinal
    tok_buckets INTEGER NOT NULL,    -- power of 2, or 0 if disabled
    bg_buckets  INTEGER NOT NULL,
    q_buckets   INTEGER NOT NULL,
    q           INTEGER NOT NULL,
    win         INTEGER NOT NULL,
    tok_plane   BLOB    NOT NULL,    -- tok_buckets / 8 bytes
    bg_plane    BLOB    NOT NULL,    -- bg_buckets / 8 bytes
    q_plane     BLOB    NOT NULL,    -- q_buckets / 8 bytes
    PRIMARY KEY (scope, group_id)
);

-- Experimental external-source references (empty by default; opt-in only)
CREATE TABLE ext_references (
    obj_id   INTEGER PRIMARY KEY,
    kind     TEXT    NOT NULL,
    group_id INTEGER NOT NULL,
    locator  BLOB    NOT NULL
);
```

### `tables_blob` Binary Encoding (Columnar, Deterministic)

1. **Chunks**: `varint(C)`, monotonic `varint(delta_block_id)` x `C`, `varint(encoded_len)` x `C`, `varint(decoded_len)` x `C` (offsets reconstructed per block; `decoded_len` enables O(range) `read_range` without decoding untouched blocks).
2. **Stage dictionary**: `varint(S)`, sorted `lstr(stage_id)` x `S`.
3. **Objects** (ordered deterministically: unmanifested objects first, then manifest document families contiguous newest-to-oldest along parent chains, then external objects):
   - `varint(N)`, `[u8; 32]` `sha256` x `N`, `varint(raw_len)` x `N`, `varint(block)` x `N`, `varint(start)` x `N`, `varint(len)` x `N`.
   - Per-object stages (`varint(k)`, `varint(stage_dict_idx)` x `k`), slice chunk recipes, and sparse unwrap trees.
   - **Chunk recipes**: for each object `varint(slices)`, and for each slice `varint(chunks)` and then the chunks. A chunk is `varint(tag)`. Low bit `0`: `tag >> 1` is the zigzag difference from the last chunk id of the same slice, from 0 for the first. Low bit `1`: a borrowed external part, `tag >> 1` is its external object, and `varint(offset)`, `varint(len)` follow.
   - **Unwrap trees**: `varint(trees)`, then `varint(obj_id)` and the tree (section 6.2) for each.
4. **Identifiers**: `varint(I)`, `(lstr(kind), u8(width), lbytes(entries), u8(mask_width), lbytes(block_masks))` x `I`.
5. **External references**: kind dictionary + columnar `(obj_id, kind_idx, group_id, locator)`.
6. **Meta**: `varint(M)`, sorted `(lstr(k), lbytes(v))` x `M`. A host can add its own entries. The engine writes `format` (`ltxp/2`, or `ltxp/3` with short addresses; information only), `meta_codec` (a block codec id), `chunk_encoding` (two bytes, section 6.1) and, with `wrt/1`, `wrt_dict`.
7. **Manifest**: dictionaries for `task`, `slug`, `mime`; then `varint(A)` rows of `(task_idx, slug_idx, lstr(version_uid), opt_lstr(parent_version_uid), mime_idx, sha_ref, varint64(byte_size), u8(cold))` where `sha_ref` is `0x01 <varint obj_id>` when the body is in `objects` (avoiding duplicate 32-byte SHAs on wire) or `0x00 <[u8; 32]>`. `opt_lstr` is `0x00` for none, or `0x01` and the `lstr`. `cold` is `1` for an archived version.
8. **Reference graph**: kind dictionary + `varint(E)` rows of `(lstr(from_id), lstr(to_id), varint(kind_idx))`.
9. **Search index**: `varint(G)` rows of `(lstr(scope), varint(group_id), varint(tok_buckets), varint(bg_buckets), varint(q_buckets), u8(q), u8(win), lbytes(tok_plane), lbytes(bg_plane), lbytes(q_plane))`.

### 2.1 Format version 3: short addresses

`PackOptions::short_addresses` writes version 3. Without it every pack is version 2, as above. A reader that knows only version 2 refuses version 3 with `UnsupportedVersion`. Blocks, index and footer are the same. The tables blob differs:

1. It starts with `FF FF FF FF 0F` and one byte `n`, the address length, 4 to 31. In version 2 these bytes would announce 4,294,967,295 chunks, so a version 2 decoder refuses the blob also without the file header. Header and blob have to agree. Then the chunks and the stage dictionary follow as in version 2.
2. **Objects**: `varint(N)`, the first `n` bytes of each SHA-256 x `N`, all different. Then the different stage lists once, `varint(L)`, `(varint(k), varint(stage_dict_idx) x k)` x `L`, and `varint(list)` x `N`. There are no columns for `raw_len`, `block`, `start` and `len`.
3. **Chunk recipes**: `0` is an object of one chunk, the one after the last chunk of the object before (the first object: chunk 0). An object without chunks does not count. Anything else is the number of slices and one, then the slices as in version 2.
4. **Unwrap trees**: `varint(raw_len)` stands between the object number and the tree.
5. **Manifest rows**: fields and their order are those of version 2, with these differences. `slug_idx` and `obj_id` are zigzag differences (`varint64`) from the last row that has one, from 0 for the first. The byte before the parent is `0` for none, `1` before a string, and `2` if the parent is the `version_uid` of the row before. A row whose body is in the pack has no `byte_size`. A row whose body is not in the pack keeps its full SHA-256 and its `byte_size`.
6. Everything else is as in version 2. `ext_references` is empty, and a chunk holds no `objref/1`.

A reader fills in what is missing: `block` is the block of the first chunk, or 0. `start` and `len` are those of the chunk for an object of exactly one chunk that is not unwrapped, else 0. `raw_len` is the sum of `decoded_len`, unless it is stored with an unwrap tree, and the `byte_size` of a manifest row is the `raw_len` of its object. A read compares `raw_len` with the restored bytes, so a pack that lies about a length lists it, but gives an error for the body. The builder refuses a row whose `byte_size` is not the length of its body, also when it repacks an older pack with such a row.

The builder takes the smallest `n` from 4 on for which all objects of the pack differ. Rows, lists and search hits then carry the short address with zeros behind it (`PackTables::address_len` tells `n`, and a host that stores the rows itself has to keep it). A read takes the full SHA-256, looks up its first `n` bytes, restores the object and compares the full SHA-256. If that differs, the object asked for is not in the pack. `PackReader::get_listed` takes a listed address and gives the full one with the bytes. A scan compares the `n` stored bytes of each object. Every block and the tables still have their own full SHA-256, so damage is found as in version 2.

---

## 3. History Layout & Pure `repack`

The order of the objects is free: a reader needs no knowledge of it. Our writer has three orders. `HeadsFirst` (live profile) is described in 1 and 2. `Families` (archive profile) has no head tier: standalone objects come first, then all versions of each document, document by document in the order of their names. Versions go from newest to oldest along their parents; without parents they go by ascending version id. It is smaller for documents with many versions, and reading the newest version costs as much as reading any other. When texts that are alike have unrelated names, for example when every text is its own document named by a hash, it can be up to 9 percent larger than `HeadsFirst`. `Sequence` takes the versions as the host added their rows, whatever their document, after the standalone objects. It is meant for many short records that follow each other, and repacking keeps the order.

When documents are added with `(task, slug, version_uid, parent_version_uid)`:
1. **Tier 0 — Head Blocks (`0..H`)**: All chunks referenced by any current HEAD version (a version with no child in its `(task, slug)` family) or standalone unmanifested object are interned and packed first, ending on a clean block boundary. Reading a current version therefore decodes `O(ceil(doc_size / block_target_bytes))` blocks — strictly bounded and independent of history length (1 block for a 100 KB document after 1, 100, or 1,000 saves).
2. **Tier 1 — Family History Blocks (`H..B`)**: Superseded historical chunks are grouped strictly by `(task, slug)` family in newest-to-oldest parent-chain order. Unchanged chunks reuse Tier 0 chunk IDs at zero byte cost, while consecutive small edits sit back-to-back inside the same family block so zstd compresses each additional save to new bytes + a small constant.
3. **Pure `repack` (`repack` / `repack_flat`)**: Consolidation is a pure function `(PackTables, &[LooseObject], PackOptions, CodecRegistry, Option<&dyn Source>) -> Result<(PackTables, PackStats), PackError>` that produces a freshly consolidated pack with all deduplicated bodies, manifest aliases, reference edges, and host metadata preserved.

---

## 4. Typed Read Results (`ReadOutcome`) & Byte-Range Reads (`read_range`)

`PackReader::read` and `PackReader::read_range` enforce caller-supplied hard [`Limits`] (`max_object_len`, `max_block_raw_len`, `max_blocks_per_read`, `max_unwrap_depth`, `max_unwrap_expanded`) and never conflate failure modes:
- `ReadOutcome::Found(Vec<u8>)`: verified bytes restored.
- `ReadOutcome::Absent`: requested object digest is not present in the pack.
- `ReadOutcome::Corrupt(String)`: failed SHA-256 verification, framing/length mismatch, or limit violation.
- `ReadOutcome::Incomplete(String)`: unknown stage id, unknown codec id, or truncated input.
- `ReadOutcome::ExternalNeeded { kind, reason }`: object (or borrowed chunk) requires an external `Source` that was not provided or could not supply the blob.

`read_range(sha256, start, len, source, limits)` skips non-overlapping chunks via `ChunkLoc.decoded_len` without decompressing untouched blocks, verifying the SHA-256 of every touched block. In a pack with short addresses it restores the whole object, because only that confirms the address.

---

## 5. Read-Only Cleo Task Pack Importer (`CLEODOC1`)

`parse_cleodoc1` / `import_cleodoc1_to_tables` / `import_cleodoc1_to_flat` import legacy Cleo task packs (**strictly read-only**; `llmtxt-core` never writes `CLEODOC1`):
- `0..skippable_off`: independent standard Zstandard frames, one per distinct body.
- `skippable_off..len`: Zstandard skippable frame:
  `u32le 0x184D2A50 || u32le(Z.len() + 44) || Z || u32le(Z.len()) || SHA-256(Z) || "CLEODOC1"`
  where `Z` is zstd-compressed UTF-8 JSON `{task, entries:[{slug, version, mime, sha256, size, offset, length, filter}]}`.
- Unknown `CLEODOC*` versions fail with `PackError::UnsupportedVersion`; unknown filters fail with `PackError::UnknownStage`; bad `SHA-256(Z)` fails with `PackError::FooterDigestMismatch`; frame offsets overlapping the directory or mismatched body SHA-256/size are rejected.

---

## 6. Versioned Stage & Block Codec Identifiers

Stages execute in pack order and are accepted for an object only when pack-time inverse verification reproduces exact input bytes. Unknown stage or codec ids fail cleanly (`ReadOutcome::Incomplete`) and never guess.

- **Stages**: `b64/1`, `zip/1`, `deflate/1` (`0x01` optional `pack-zlib`, `0x02` optional `pack-preflate`), `chunk/1`, `objref/1`, `ids/1`, `wrt/1`, `derive/1` (generic external `Source`, off by default).
- **Block codecs**: `zstd/1` (default, always available including `wasm32-unknown-unknown`), `raw/1` (always available), `xz/1` (optional native `pack-xz` feature).

### 6.1 How a chunk is stored

The stored bytes of a chunk lie in its block, one chunk after the other in the order of the chunk ids. An object without an unwrap tree is its chunks, each decoded, joined. The two bytes of `chunk_encoding` say what was done to **every** chunk of the pack: the first is not 0 if identifiers were replaced (`ids/1`, `objref/1`), the second is not 0 if words were (`wrt/1`). If the entry is missing, the first counts as set when the identifier section has rows, the second when `wrt_dict` exists. With both 0 a chunk is stored as it is. The stage list of an object is information and does not change how its chunks are decoded.

With either set, a reader goes through the stored bytes from the start:

| Byte | Followed by | Stands for |
|---|---|---|
| `00..7F` | | itself |
| `80..CF` | | word `b - 0x80` of the first word list |
| `D0..F9` | one byte `c`, `01..FE` | word `(b - 0xD0) * 254 + c - 1` of the second word list |
| `FA` | `varint` | 64 hex digits: the SHA-256 of the object with this id (`objref/1`) |
| `FB` | `varint` | 64 hex digits: entry of the identifiers of kind `sha256` |
| `FC` | `varint` | 40 hex digits: entry of kind `sha1` |
| `FD` | `varint` | entry of kind `uuid`, as 8-4-4-4-12 hex digits with hyphens |
| `FE` | | not used by the writer |
| `FF` | one byte | that byte. The writer puts it before every byte from `80` on |

Hex digits are lowercase. Entries count from 0 in their row. Words hold only `A-Z a-z 0-9 _ -`, so a word never needs another step. A number, code or byte that is missing or out of range is damage. The result has `decoded_len` bytes.

`wrt_dict` is `varint(n1)`, at most 80, `varint(n2)`, at most 10,668, then the `n1` words of the first list and the `n2` words of the second. A word is `u8(shared)`, `u8(rest)` and `rest` bytes: it starts with the first `shared` bytes of the word before it in the same list. `shared` is 0 for the first word of each list. Nothing follows.

### 6.2 Unwrap trees

An object with an unwrap tree (`b64/1`, `zip/1`, `deflate/1`) has several slices. Each slice is its chunks, decoded and joined. A tree is:

- `varint(skeleton_slice)`, `varint(nodes)`, and for each node `varint(parent_offset)`, `u8(is_base64)`, `varint(zip_skeleton_slice)`, `varint(members)`.
- For each member, right after its node: `varint(skeleton_offset)`, `varint(comp_len)`, `varint(child)`, and `01` with `u8(level)` (stock zlib, raw DEFLATE, window 15, memory level 8) or `02` with `lbytes(corrections)` of `preflate-rs`.
- After all nodes `varint(children)` and the children, each a tree of this form.

To restore a tree, take the skeleton slice. At the `parent_offset` of each node insert its ZIP file, as Base64 with padding if `is_base64` is not 0. The ZIP file is the ZIP skeleton slice with a DEFLATE stream inserted at the `skeleton_offset` of each member: the restored child with that number, compressed again by the recipe to exactly `comp_len` bytes. Offsets count in the skeleton without the insertions and do not go down.

---

## 7. Safety Limits & Generic External Source Note

`Limits` bounds concurrent reader working memory and per-operation allocations against untrusted inputs — **never** capping total archive byte size or rejecting archives with more than 65,536 objects:
- Flat-file block regions MUST lie strictly within `header_len..tables_off` and MUST be pairwise disjoint; `PackReader::from_flat*` streams block payloads on demand via [`PackByteSource`] without copying all blocks into RAM at open.
- Object table rows, stage lists, slice recipes, and unwrap trees are validated in a streaming pass at open and paged on demand (`<= 256` objects per page), cached under `Limits::max_cache_bytes`.
- Dictionary-coded strings (`ManifestRow::{task, slug, mime}`, `ObjectRow::stages`, `BlockRow::method`, `RefEdgeRow::kind`, `ReferenceRow::kind`) are interned as `SharedStr` (`Arc<str>`) and every open/decode allocation is charged to one cumulative `Limits::max_total_alloc` working-memory budget.
- Per-object slice counts are capped by `Limits::max_slices_per_object` (default 4,096), and total reconstructed slice bytes for one object are capped by `Limits::max_object_len`.
- Every unwrap skeleton, ZIP skeleton, member stream, and base64 output byte is charged against `Limits::max_unwrap_expanded`.
- Optional `xz/1` decoders enforce `Limits::max_xz_decoder_mem`.
- `Limits::max_decode_bytes` caps the decoded bytes of one operation, shared across every object in a batch, search, index rebuild or verification. It is unlimited by default, so any pack the builder writes can also be verified and unpacked. Set it when reading untrusted packs. The WASM binding sets 1 GiB. A full scan (`verify`, `unpack_all`, a broad search or an index rebuild) visits objects block by block and keeps small chunks that several blocks share, so it normally decodes each block once. Verifying spends about twice the content size, a broad search up to three times. The reader charges the raw length before each block decompression, even for a repeated block, the length of each decoded chunk it returns, including cache hits, and each object page it decodes. Each new operation starts with a fresh budget.
- `PackReader` enforces `Limits::max_blocks_per_read` per object on `get`, `get_many`, `unpack_all`, `for_each_object`, `read`, and `read_range`, and strictly bounds its combined block/chunk/object-page caches by `Limits::max_cache_bytes`.
- `repack_flat` streams existing objects through the paged `PackReader`, so any pack accepted by `PackBuilder` under `Limits` can be opened, read, and repacked under the same limits without eagerly materializing all `ObjectRow`s at once.
- Eager materialization (`PackTables::from_flat_bytes` and `PackTables::decode_tables_blob`) charges both open-time tables and every materialized `ObjectRow` page (including stages, slice recipes, and unwrap trees) cumulatively against one single `Limits::max_total_alloc` budget. If a valid pack passes open validation but is too large to materialize all object rows in RAM at once, the eager decoder fails cleanly with `PackError::TooLargeForEagerDecode` and directs callers to use the paged `PackReader` (`PackReader::from_flat_source` or `PackReader::from_flat_owned`).
- `PackBuilder` enforces reader limits at write time (against both `options.limits` and `Limits::default()`), refusing with a typed `PackError::AllocationLimitExceeded` rather than emitting an unreadable archive.

The generic `Source` trait (`derive/1`) is off by default and experimental; nothing in the core crate or `examples/ltxp.rs` depends on git. When an external `Source` is opted into by a host and is absent, returns not-found/unreachable, or returns wrong bytes, affected external or borrowing objects fail per-object while every self-contained object in the same pack continues to restore bit-for-bit.
