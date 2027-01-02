# LTXP v2 Index Web SQL Schema & Agent Queries (T875 / T876)

Every index table below is **optional**, **rebuildable** from the pack (`IndexWeb::rebuild`), and **normalized through integer surrogate keys** (`packs`, `objects`, `mimes`, `ref_kinds`) so 32-byte `pack_digest` and 32-byte `sha256` digests are stored once instead of repeated across tens of thousands of rows and secondary indexes.

Column types use `TEXT`, `INTEGER`, `BIGINT`, and `BLOB` (replace `BLOB` with `BYTEA` in Postgres; `INTEGER` booleans `0`/`1` work identically in both SQLite and Postgres). Single-column `INTEGER PRIMARY KEY` columns serve as SQLite rowids without redundant composite-PK B-tree indexes, and the 7 secondary lookup indexes cover every Agent Map (`lookup`, `outline`, `read_address`, `links`, `backlinks`) and SQL Q1–Q5 point lookup (`objects`, `documents`, `versions`, `composition`, `refs` outgoing & incoming, and `ident_refs`) so no map lookup scans a full table.

Three index profiles are supported:
- **`IndexProfile::Minimal`**: omits `composition` and `version_changes` (rebuilt on demand from pack object recipes).
- **`IndexProfile::Default`** *(recommended)*: indexes HEAD (latest) versions in `composition` and `ident_refs` plus `version_changes` chunk deltas and the `search_index` of the blocks that hold HEAD versions (`lookup`, `entry`, `outline`, and `backlinks` unchanged; literal search over old versions decodes historical blocks on demand).
- **`IndexProfile::Full`**: materializes every historical version in `composition`, `ident_refs`, and `search_index`.

---

## 1. Portable DDL (SQLite & Postgres)

```sql
CREATE TABLE packs (
    pack_id     INTEGER PRIMARY KEY,
    pack_digest BLOB    NOT NULL UNIQUE -- 32-byte pack digest (BYTEA in Postgres)
);

CREATE TABLE objects (
    obj_id  INTEGER PRIMARY KEY,
    pack_id INTEGER NOT NULL,
    sha256  BLOB    NOT NULL            -- 32-byte SHA-256 stored once per unique object
);
CREATE INDEX idx_objects_sha256 ON objects (pack_id, sha256);

CREATE TABLE mimes (
    mime_id INTEGER PRIMARY KEY,
    mime    TEXT    NOT NULL UNIQUE
);

CREATE TABLE ref_kinds (
    kind_id INTEGER PRIMARY KEY,
    kind    TEXT    NOT NULL UNIQUE
);

CREATE TABLE documents (
    doc_pk           INTEGER PRIMARY KEY,
    pack_id          INTEGER NOT NULL,
    doc_id           TEXT    NOT NULL,  -- "<task>/<slug>" (or 64-hex SHA-256 if unmanifested)
    task_len         INTEGER NOT NULL,  -- byte length of task prefix (0 if unmanifested)
    kind_id          INTEGER NOT NULL,  -- FK to mimes(mime_id)
    mime_id          INTEGER NOT NULL,  -- FK to mimes(mime_id)
    head_version_uid TEXT    NOT NULL,
    head_obj_id      INTEGER NOT NULL,  -- FK to objects(obj_id)
    head_size        BIGINT  NOT NULL,
    version_count    INTEGER NOT NULL,
    cold             INTEGER NOT NULL DEFAULT 0, -- 0 = active, 1 = cold archive
    links_in         INTEGER NOT NULL DEFAULT 0,
    links_out        INTEGER NOT NULL DEFAULT 0,
    updated_rank     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_documents_doc_id ON documents (pack_id, doc_id);

CREATE TABLE versions (
    ver_pk        INTEGER PRIMARY KEY,
    pack_id       INTEGER NOT NULL,
    doc_pk        INTEGER NOT NULL,     -- FK to documents(doc_pk)
    version_uid   TEXT    NOT NULL,
    parent_ver_pk INTEGER,              -- nullable FK to versions(ver_pk)
    obj_id        INTEGER NOT NULL,     -- FK to objects(obj_id)
    byte_size     BIGINT  NOT NULL,
    superseded    INTEGER NOT NULL DEFAULT 0, -- 1 when superseded by a child version
    cold          INTEGER NOT NULL DEFAULT 0,
    mime_id       INTEGER NOT NULL,     -- FK to mimes(mime_id)
    seq_rank      INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_versions_doc_ver ON versions (doc_pk, version_uid);

CREATE TABLE composition (
    comp_pk          INTEGER PRIMARY KEY,
    obj_id           INTEGER NOT NULL,  -- FK to objects(obj_id); pack_id implied via objects
    chunk_seq        INTEGER NOT NULL,
    chunk_id         INTEGER NOT NULL,
    block_id         INTEGER NOT NULL,
    byte_offset      INTEGER NOT NULL,
    byte_len         INTEGER NOT NULL,
    chunk_sha_prefix BLOB    NOT NULL   -- 4-byte SHA-256 prefix of uncompressed chunk
);
CREATE INDEX idx_composition_obj ON composition (obj_id, chunk_seq);

CREATE TABLE version_changes (
    ver_pk            INTEGER PRIMARY KEY, -- 1:1 FK to versions(ver_pk)
    pack_id           INTEGER NOT NULL,
    added_chunk_ids   BLOB    NOT NULL,    -- sorted delta-varint u32 chunk_ids added since parent
    removed_chunk_ids BLOB    NOT NULL     -- sorted delta-varint u32 chunk_ids removed since parent
);

CREATE TABLE blocks (
    block_pk    INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    block_id    INTEGER NOT NULL,
    method      TEXT    NOT NULL,          -- "zstd/1", "raw/1", optional "xz/1"
    raw_len     INTEGER NOT NULL,
    comp_len    INTEGER NOT NULL,
    sha256      BLOB    NOT NULL,          -- 32-byte SHA-256 of uncompressed block
    chunk_count INTEGER NOT NULL
);

CREATE TABLE refs (
    ref_pk      INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    from_doc_pk INTEGER,                   -- FK to documents(doc_pk) when endpoint is a document
    to_doc_pk   INTEGER,                   -- FK to documents(doc_pk) when endpoint is a document
    from_ext    TEXT,                      -- non-NULL only if from_id is external to documents
    to_ext      TEXT,                      -- non-NULL only if to_id is external to documents
    kind_id     INTEGER NOT NULL           -- FK to ref_kinds(kind_id)
);
CREATE INDEX idx_refs_from ON refs (pack_id, from_doc_pk, kind_id);
CREATE INDEX idx_refs_backlinks ON refs (pack_id, to_doc_pk, kind_id);

CREATE TABLE identifiers (
    ident_pk    INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    kind        TEXT    NOT NULL,          -- "sha256" | "sha1" | "uuid" | "objref_masks"
    width       INTEGER NOT NULL,          -- 32 | 20 | 16 | 0
    entries     BLOB    NOT NULL,          -- sorted concatenated fixed-width binary values
    mask_width  INTEGER NOT NULL,
    block_masks BLOB    NOT NULL
);

CREATE TABLE ident_refs (
    ir_pk     INTEGER PRIMARY KEY,
    pack_id   INTEGER NOT NULL,
    kind_id   INTEGER NOT NULL,            -- FK to ref_kinds(kind_id) ("sha256"|"sha1"|"uuid")
    value_hex TEXT    NOT NULL,            -- lowercase canonical identifier text
    obj_id    INTEGER NOT NULL,            -- FK to objects(obj_id)
    ver_pk    INTEGER NOT NULL             -- FK to versions(ver_pk)
);
CREATE INDEX idx_ident_refs_lookup ON ident_refs (pack_id, kind_id, value_hex);

CREATE TABLE search_index (
    si_pk       INTEGER PRIMARY KEY,
    pack_id     INTEGER NOT NULL,
    scope       TEXT    NOT NULL,          -- "pack" | "external"
    group_id    INTEGER NOT NULL,
    tok_buckets INTEGER NOT NULL,
    bg_buckets  INTEGER NOT NULL,
    q_buckets   INTEGER NOT NULL,
    q           INTEGER NOT NULL,
    win         INTEGER NOT NULL,
    tok_plane   BLOB    NOT NULL,
    bg_plane    BLOB    NOT NULL,
    q_plane     BLOB    NOT NULL
);
```

---

## 2. Example SQL Queries (SQLite & Postgres Compatible)

Q1 and Q2 use `CROSS JOIN` to keep SQLite from visiting `refs` before the requested document on a freshly loaded pack. The `WHERE` clause binds both the pack and the document key for the reference lookup.

### 1. What links here? (Backlinks)
```sql
SELECT COALESCE(d_from.doc_id, r.from_ext) AS from_id,
       rk.kind,
       d_from.head_version_uid,
       d_from.cold
FROM packs p
JOIN documents d_to ON d_to.pack_id = p.pack_id
CROSS JOIN refs r
JOIN ref_kinds rk ON rk.kind_id = r.kind_id
LEFT JOIN documents d_from ON d_from.doc_pk = r.from_doc_pk
WHERE p.pack_digest = :pack_digest
  AND d_to.doc_id = :target_doc_id
  AND r.pack_id = d_to.pack_id AND r.to_doc_pk = d_to.doc_pk
ORDER BY rk.kind, from_id;
```

### 2. What does this depend on? (Outgoing links)
```sql
SELECT COALESCE(d_to.doc_id, r.to_ext) AS to_id,
       rk.kind,
       d_to.head_version_uid,
       d_to.head_size
FROM packs p
JOIN documents d_from ON d_from.pack_id = p.pack_id
CROSS JOIN refs r
JOIN ref_kinds rk ON rk.kind_id = r.kind_id
LEFT JOIN documents d_to ON d_to.doc_pk = r.to_doc_pk
WHERE p.pack_digest = :pack_digest
  AND d_from.doc_id = :source_doc_id
  AND r.pack_id = d_from.pack_id AND r.from_doc_pk = d_from.doc_pk
ORDER BY rk.kind, to_id;
```

### 3. Where is this identifier mentioned?
```sql
SELECT d.doc_id, v.version_uid, v.superseded, v.cold, o.sha256 AS object_sha256
FROM ident_refs ir
JOIN packs p ON p.pack_id = ir.pack_id
JOIN ref_kinds ik ON ik.kind_id = ir.kind_id
JOIN versions v ON v.ver_pk = ir.ver_pk
JOIN documents d ON d.doc_pk = v.doc_pk
JOIN objects o ON o.obj_id = ir.obj_id
WHERE p.pack_digest = :pack_digest
  AND ik.kind = :ident_kind        -- 'sha256', 'sha1', or 'uuid'
  AND ir.value_hex = :ident_hex
  AND v.cold = 0
ORDER BY v.superseded ASC, d.doc_id, v.version_uid;
```

### 4. Which blocks (or chunks) are identical?
```sql
-- Identical solid blocks by uncompressed SHA-256:
SELECT b.sha256, COUNT(*) AS copies, MIN(b.block_id) AS first_block_id
FROM blocks b
JOIN packs p ON p.pack_id = b.pack_id
WHERE p.pack_digest = :pack_digest
GROUP BY b.sha256
HAVING COUNT(*) > 1
ORDER BY b.sha256;

-- Identical chunks shared across multiple objects/versions:
SELECT c.chunk_id, c.chunk_sha_prefix, c.byte_len, COUNT(DISTINCT c.obj_id) AS shared_objects
FROM composition c
JOIN objects o ON o.obj_id = c.obj_id
JOIN packs p ON p.pack_id = o.pack_id
WHERE p.pack_digest = :pack_digest
GROUP BY c.chunk_id, c.chunk_sha_prefix, c.byte_len
HAVING COUNT(DISTINCT c.obj_id) > 1
ORDER BY shared_objects DESC, c.chunk_id ASC;
```

### 5. What changed between two versions?
```sql
-- Chunks present in version B that were NOT in version A (added/modified blocks):
SELECT c_new.chunk_seq, c_new.byte_offset, c_new.byte_len, c_new.chunk_sha_prefix
FROM versions v_new
JOIN documents d ON d.doc_pk = v_new.doc_pk
JOIN packs p ON p.pack_id = d.pack_id
JOIN composition c_new ON c_new.obj_id = v_new.obj_id
WHERE p.pack_digest = :pack_digest
  AND d.doc_id = :doc_id
  AND v_new.version_uid = :new_version_uid
  AND c_new.chunk_id NOT IN (
      SELECT c_old.chunk_id
      FROM versions v_old
      JOIN composition c_old ON c_old.obj_id = v_old.obj_id
      WHERE v_old.doc_pk = d.doc_pk
        AND v_old.version_uid = :old_version_uid
  )
ORDER BY c_new.chunk_seq;
```

## 3. Agent map fragment precedence

A valid structural address always wins over a matching heading title. To read the heading, use `#h-<slug>`. For example, if the second section is titled `s1`, `#s1` still reads the first section and `#h-s1` reads the one titled `s1`.

| Structural address | What it reads | Address for the literal heading |
| --- | --- | --- |
| `#c0` | First chunk | `#h-c0` |
| `#s1` | First section starting with `## ` | `#h-s1` |
| `#b0` | First top-level block | `#h-b0` |
| `#s0` | Text before the first `## ` | `#h-s0` |

Chunk and block numbers start at zero. Section numbers start at one, and `#s0` is the text before the first `## `, if there is any. `#h-<slug>` finds a heading of any level. If a document has no such section or block, `#s<n>` and `#b<n>` fall back to a heading with that slug. `#c<n>` never does: every `c` followed by digits is a chunk address. Duplicate section slugs take suffixes in source order, starting with `~2` (for example, `#h-s1~2`).
