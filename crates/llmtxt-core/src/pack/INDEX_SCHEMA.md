# LTXP v2 Index Web SQL Schema & Agent Queries (T875 / T876)

Every index table below is **optional**, **rebuildable** from the pack (`IndexWeb::rebuild`), and **stamped with `pack_digest`** (`BLOB` in SQLite / `BYTEA` in Postgres) so any host can detect staleness and rebuild cleanly.

Column types use `TEXT`, `INTEGER`, `BIGINT`, and `BLOB` (replace `BLOB` with `BYTEA` in Postgres; `INTEGER` booleans `0`/`1` work identically in both SQLite and Postgres).

Three index profiles are supported:
- **`IndexProfile::Minimal`**: omits `composition` and `version_changes` (rebuilt on demand from pack object recipes).
- **`IndexProfile::Default`** *(recommended)*: indexes HEAD (latest) versions in `composition` and `ident_refs` plus compact `version_changes` chunk deltas and Tier-0 `search_index` (keeps compact index web `< 15%` of pack size; `lookup`, `entry`, `outline`, and `backlinks` unchanged; literal search over old versions decodes historical blocks on demand).
- **`IndexProfile::Full`**: materializes every historical version in `composition`, `ident_refs`, and `search_index`.

---

## 1. Portable DDL (SQLite & Postgres)

```sql
CREATE TABLE documents (
    pack_digest      BLOB    NOT NULL, -- 32-byte pack digest (BYTEA in Postgres)
    doc_id           TEXT    NOT NULL, -- "<task>/<slug>"
    task             TEXT    NOT NULL,
    slug             TEXT    NOT NULL,
    kind             TEXT    NOT NULL,
    mime             TEXT    NOT NULL,
    head_version_uid TEXT    NOT NULL,
    head_sha256      BLOB    NOT NULL, -- 32-byte SHA-256 of head body
    head_size        BIGINT  NOT NULL,
    version_count    INTEGER NOT NULL,
    cold             INTEGER NOT NULL DEFAULT 0, -- 0 = active, 1 = cold archive
    links_in         INTEGER NOT NULL DEFAULT 0,
    links_out        INTEGER NOT NULL DEFAULT 0,
    updated_rank     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (pack_digest, doc_id)
);
CREATE INDEX idx_documents_kind ON documents (pack_digest, cold, kind);

CREATE TABLE versions (
    pack_digest        BLOB    NOT NULL,
    doc_id             TEXT    NOT NULL,
    version_uid        TEXT    NOT NULL,
    parent_version_uid TEXT,
    sha256             BLOB    NOT NULL,
    byte_size          BIGINT  NOT NULL,
    superseded         INTEGER NOT NULL DEFAULT 0, -- 1 when superseded by a child version
    cold               INTEGER NOT NULL DEFAULT 0,
    mime               TEXT    NOT NULL,
    seq_rank           INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (pack_digest, doc_id, version_uid)
);
CREATE INDEX idx_versions_sha256 ON versions (pack_digest, sha256);

CREATE TABLE composition (
    pack_digest      BLOB    NOT NULL,
    object_sha256    BLOB    NOT NULL,
    chunk_seq        INTEGER NOT NULL,
    chunk_id         INTEGER NOT NULL,
    block_id         INTEGER NOT NULL,
    byte_offset      INTEGER NOT NULL,
    byte_len         INTEGER NOT NULL,
    chunk_sha_prefix BLOB    NOT NULL, -- 4-byte SHA-256 prefix of uncompressed chunk
    PRIMARY KEY (pack_digest, object_sha256, chunk_seq)
);
CREATE INDEX idx_composition_chunk ON composition (pack_digest, chunk_id);
CREATE INDEX idx_composition_block ON composition (pack_digest, block_id);

CREATE TABLE version_changes (
    pack_digest        BLOB NOT NULL,
    doc_id             TEXT NOT NULL,
    version_uid        TEXT NOT NULL,
    parent_version_uid TEXT,
    added_chunk_ids    BLOB NOT NULL, -- sorted delta-varint u32 chunk_ids added since parent
    removed_chunk_ids  BLOB NOT NULL, -- sorted delta-varint u32 chunk_ids removed since parent
    PRIMARY KEY (pack_digest, doc_id, version_uid)
);

CREATE TABLE blocks (
    pack_digest BLOB    NOT NULL,
    block_id    INTEGER NOT NULL,
    method      TEXT    NOT NULL,      -- "zstd/1", "raw/1", optional "xz/1"
    raw_len     INTEGER NOT NULL,
    comp_len    INTEGER NOT NULL,
    sha256      BLOB    NOT NULL,      -- 32-byte SHA-256 of uncompressed block
    chunk_count INTEGER NOT NULL,
    PRIMARY KEY (pack_digest, block_id)
);
CREATE INDEX idx_blocks_sha256 ON blocks (pack_digest, sha256);

CREATE TABLE refs (
    pack_digest BLOB NOT NULL,
    from_id     TEXT NOT NULL,
    to_id       TEXT NOT NULL,
    kind        TEXT NOT NULL,         -- host-supplied edge kind ("pull-in", "link", "depends", ...)
    PRIMARY KEY (pack_digest, from_id, to_id, kind)
);
CREATE INDEX idx_refs_backlinks ON refs (pack_digest, to_id, kind);

CREATE TABLE identifiers (
    pack_digest BLOB    NOT NULL,
    kind        TEXT    NOT NULL,      -- "sha256" | "sha1" | "uuid" | "objref_masks"
    width       INTEGER NOT NULL,      -- 32 | 20 | 16 | 0
    entries     BLOB    NOT NULL,      -- sorted concatenated fixed-width binary values
    mask_width  INTEGER NOT NULL,
    block_masks BLOB    NOT NULL,
    PRIMARY KEY (pack_digest, kind)
);

CREATE TABLE ident_refs (
    pack_digest   BLOB NOT NULL,
    kind          TEXT NOT NULL,       -- "sha256" | "sha1" | "uuid"
    value_hex     TEXT NOT NULL,       -- lowercase canonical identifier text
    object_sha256 BLOB NOT NULL,
    doc_id        TEXT NOT NULL,
    version_uid   TEXT NOT NULL,
    PRIMARY KEY (pack_digest, kind, value_hex, object_sha256, doc_id, version_uid)
);
CREATE INDEX idx_ident_refs_value ON ident_refs (pack_digest, kind, value_hex);

CREATE TABLE search_index (
    pack_digest BLOB    NOT NULL,
    scope       TEXT    NOT NULL,      -- "pack" | "external"
    group_id    INTEGER NOT NULL,
    tok_buckets INTEGER NOT NULL,
    bg_buckets  INTEGER NOT NULL,
    q_buckets   INTEGER NOT NULL,
    q           INTEGER NOT NULL,
    win         INTEGER NOT NULL,
    tok_plane   BLOB    NOT NULL,
    bg_plane    BLOB    NOT NULL,
    q_plane     BLOB    NOT NULL,
    PRIMARY KEY (pack_digest, scope, group_id)
);
```

---

## 2. Example SQL Queries (SQLite & Postgres Compatible)

### 1. What links here? (Backlinks)
```sql
SELECT r.from_id, r.kind, d.head_version_uid, d.cold
FROM refs r
LEFT JOIN documents d
  ON d.pack_digest = r.pack_digest AND d.doc_id = r.from_id
WHERE r.pack_digest = :pack_digest
  AND r.to_id = :target_doc_id
ORDER BY r.kind, r.from_id;
```

### 2. What does this depend on? (Outgoing links)
```sql
SELECT r.to_id, r.kind, d.head_version_uid, d.head_size
FROM refs r
LEFT JOIN documents d
  ON d.pack_digest = r.pack_digest AND d.doc_id = r.to_id
WHERE r.pack_digest = :pack_digest
  AND r.from_id = :source_doc_id
ORDER BY r.kind, r.to_id;
```

### 3. Where is this identifier mentioned?
```sql
SELECT ir.doc_id, ir.version_uid, v.superseded, v.cold, ir.object_sha256
FROM ident_refs ir
JOIN versions v
  ON v.pack_digest = ir.pack_digest
 AND v.doc_id = ir.doc_id
 AND v.version_uid = ir.version_uid
WHERE ir.pack_digest = :pack_digest
  AND ir.kind = :ident_kind        -- 'sha256', 'sha1', or 'uuid'
  AND ir.value_hex = :ident_hex
  AND v.cold = 0
ORDER BY v.superseded ASC, ir.doc_id, ir.version_uid;
```

### 4. Which blocks (or chunks) are identical?
```sql
-- Identical solid blocks by uncompressed SHA-256:
SELECT sha256, COUNT(*) AS copies, MIN(block_id) AS first_block_id
FROM blocks
WHERE pack_digest = :pack_digest
GROUP BY sha256
HAVING COUNT(*) > 1;

-- Identical chunks shared across multiple objects/versions:
SELECT chunk_id, chunk_sha_prefix, byte_len, COUNT(DISTINCT object_sha256) AS shared_objects
FROM composition
WHERE pack_digest = :pack_digest
GROUP BY chunk_id, chunk_sha_prefix, byte_len
HAVING COUNT(DISTINCT object_sha256) > 1
ORDER BY shared_objects DESC;
```

### 5. What changed between two versions?
```sql
-- Chunks present in version B that were NOT in version A (added/modified blocks):
SELECT c_new.chunk_seq, c_new.byte_offset, c_new.byte_len, c_new.chunk_sha_prefix
FROM versions v_new
JOIN composition c_new
  ON c_new.pack_digest = v_new.pack_digest
 AND c_new.object_sha256 = v_new.sha256
WHERE v_new.pack_digest = :pack_digest
  AND v_new.doc_id = :doc_id
  AND v_new.version_uid = :new_version_uid
  AND c_new.chunk_id NOT IN (
      SELECT c_old.chunk_id
      FROM versions v_old
      JOIN composition c_old
        ON c_old.pack_digest = v_old.pack_digest
       AND c_old.object_sha256 = v_old.sha256
      WHERE v_old.pack_digest = :pack_digest
        AND v_old.doc_id = :doc_id
        AND v_old.version_uid = :old_version_uid
  )
ORDER BY c_new.chunk_seq;
```
