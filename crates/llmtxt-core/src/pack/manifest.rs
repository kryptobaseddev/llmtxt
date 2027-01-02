//! Logical manifest, reference graph, and search-index row types for LTXP v2 (T868).
//!
//! All three tables are SQL-portable (SQLite / Postgres) and deterministically serialized
//! inside the flat-file `tables_blob`. Listing the manifest never decompresses any block.

use crate::pack::error::{
    AllocBudget, CursorReader, Limits, PackError, SharedStr, check_vec_bounds,
    checked_vec_capacity, encode_len_prefixed, encode_varint_u32, encode_varint_u64,
};
use std::collections::{BTreeMap, HashMap};

/// One logical document/version alias in the pack manifest (`manifest` SQL table).
///
/// Separate from payload deduplication: multiple aliases may reference the same `sha256`
/// body while storing the body once. Listing never decompresses a block.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManifestRow {
    /// Owning task or namespace identifier (e.g. `"T868"`), interned across rows.
    pub task: SharedStr,
    /// Logical document slug within `task`, interned across rows.
    pub slug: SharedStr,
    /// Unique version identifier for this save (e.g. `"v1"`, ULID, UUID).
    pub version_uid: String,
    /// Parent version identifier (`None` for the initial save of a document).
    pub parent_version_uid: Option<String>,
    /// MIME media type (e.g. `"text/markdown"`, `"application/json"`), interned across rows.
    pub mime: SharedStr,
    /// 32-byte SHA-256 of the body bytes referenced by this alias. Give the builder the full
    /// one. A pack with [short addresses](crate::pack::PackOptions::short_addresses) lists only
    /// its first bytes, then zeros.
    pub sha256: [u8; 32],
    /// Exact byte length of the referenced body. A pack with short addresses takes it from the
    /// body, so the builder refuses a row that says something else.
    pub byte_size: u64,
    /// Cold archive flag: excluded from default agent map & search unless explicitly requested.
    pub cold: bool,
}

impl ManifestRow {
    /// Return a copy of this manifest row with its `cold` flag set to `cold`.
    pub fn with_cold(mut self, cold: bool) -> Self {
        self.cold = cold;
        self
    }
}

/// Alias metadata supplied alongside body bytes when adding a version or loose object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestAlias {
    /// Owning task or namespace identifier.
    pub task: String,
    /// Logical document slug within `task`.
    pub slug: String,
    /// Unique version identifier for this save.
    pub version_uid: String,
    /// Optional parent version identifier.
    pub parent_version_uid: Option<String>,
    /// MIME media type.
    pub mime: String,
    /// Cold archive flag (excluded from default agent map & search unless requested).
    pub cold: bool,
}

/// One directed edge in the host-supplied reference graph (`ref_graph` SQL table).
///
/// Optional and rebuildable from the pack. Enables fast agent graph traversal in SQL.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefEdgeRow {
    /// Source document/object identifier (e.g. version_uid, slug, or hex SHA-256).
    pub from_id: String,
    /// Target document/object identifier.
    pub to_id: String,
    /// Edge relationship kind (e.g. `"pull-in"`, `"sha256"`, `"link"`, `"supersedes"`), interned.
    pub kind: SharedStr,
}

/// One group bit-plane row of the optional, rebuildable literal-search index (`search_index` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchIndexRow {
    /// Index scope: `"pack"` (packed blocks) or `"external"` (external source groups).
    pub scope: String,
    /// Group or block ordinal (`0..num_groups`).
    pub group_id: u32,
    /// Token bit-plane bucket count (power of 2, or 0 if disabled).
    pub tok_buckets: u32,
    /// Adjacent token bigram bit-plane bucket count (power of 2, or 0 if disabled).
    pub bg_buckets: u32,
    /// Winnowed q-gram bit-plane bucket count (power of 2, or 0 if disabled).
    pub q_buckets: u32,
    /// Shingle width `q`.
    pub q: u8,
    /// Winnowing window `win`.
    pub win: u8,
    /// Bit-plane bytes for interior tokens (`tok_buckets / 8` bytes).
    pub tok_plane: Vec<u8>,
    /// Bit-plane bytes for adjacent token bigrams (`bg_buckets / 8` bytes).
    pub bg_plane: Vec<u8>,
    /// Bit-plane bytes for winnowed q-grams (`q_buckets / 8` bytes).
    pub q_plane: Vec<u8>,
}

/// Write a number as its difference from the one in the row before.
fn encode_step(value: u32, prev: &mut i64, out: &mut Vec<u8>) {
    let step = i64::from(value) - *prev;
    *prev = i64::from(value);
    encode_varint_u64(((step << 1) ^ (step >> 63)) as u64, out);
}

/// Reverse of [`encode_step`]. The caller checks the number against its table.
fn read_step(
    r: &mut CursorReader<'_>,
    prev: &mut i64,
    what: &'static str,
) -> Result<usize, PackError> {
    let coded = r.read_varint_u64()?;
    let step = (coded >> 1) as i64 ^ -((coded & 1) as i64);
    *prev = prev
        .checked_add(step)
        .ok_or(PackError::OutOfRangeOrdinal(what))?;
    usize::try_from(*prev).map_err(|_| PackError::OutOfRangeOrdinal(what))
}

/// Encode `manifest` rows compactly using string dictionaries + `obj_id` lookup (no duplicate SHAs).
///
/// With `lean` (format version 3) a row leaves out what follows from others: the length of a
/// body that is in the pack, and a parent that is the version in the row before. Document and
/// object are differences from the row before, because rows and objects are mostly in one order.
pub(crate) fn encode_manifest_section(
    manifest: &[ManifestRow],
    sha_to_obj_id: &HashMap<[u8; 32], u32>,
    lean: bool,
    out: &mut Vec<u8>,
) {
    let mut tasks: BTreeMap<&str, u32> = BTreeMap::new();
    let mut slugs: BTreeMap<&str, u32> = BTreeMap::new();
    let mut mimes: BTreeMap<&str, u32> = BTreeMap::new();
    for m in manifest {
        tasks.entry(m.task.as_str()).or_insert(0);
        slugs.entry(m.slug.as_str()).or_insert(0);
        mimes.entry(m.mime.as_str()).or_insert(0);
    }
    let write_dict = |dict: &mut BTreeMap<&str, u32>, out: &mut Vec<u8>| {
        encode_varint_u32(dict.len() as u32, out);
        for (idx, (s, slot)) in dict.iter_mut().enumerate() {
            *slot = idx as u32;
            encode_len_prefixed(s.as_bytes(), out);
        }
    };
    write_dict(&mut tasks, out);
    write_dict(&mut slugs, out);
    write_dict(&mut mimes, out);

    encode_varint_u32(manifest.len() as u32, out);
    let (mut prev_slug, mut prev_oid) = (0, 0);
    let mut prev_uid: Option<&str> = None;
    for m in manifest {
        encode_varint_u32(tasks[m.task.as_str()], out);
        let slug = slugs[m.slug.as_str()];
        if lean {
            encode_step(slug, &mut prev_slug, out);
        } else {
            encode_varint_u32(slug, out);
        }
        encode_len_prefixed(m.version_uid.as_bytes(), out);
        let before = prev_uid.replace(&m.version_uid);
        match &m.parent_version_uid {
            Some(p) if lean && before == Some(p.as_str()) => out.push(2),
            Some(p) => {
                out.push(1);
                encode_len_prefixed(p.as_bytes(), out);
            }
            None => out.push(0),
        }
        encode_varint_u32(mimes[m.mime.as_str()], out);
        let oid = sha_to_obj_id.get(&m.sha256);
        if let Some(&oid) = oid {
            out.push(1);
            if lean {
                encode_step(oid, &mut prev_oid, out);
            } else {
                encode_varint_u32(oid, out);
            }
        } else {
            out.push(0);
            out.extend_from_slice(&m.sha256);
        }
        if !lean || oid.is_none() {
            encode_varint_u64(m.byte_size, out);
        }
        out.push(u8::from(m.cold));
    }
}

/// Shared manifest decoder/validator: when `VALIDATE_ONLY == true`, runs the exact same
/// bounds checks and `AllocBudget` charges as the reader without allocating row collections.
pub(crate) fn decode_manifest_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    n_objs: usize,
    object_shas: Option<&[[u8; 32]]>,
    lean: bool,
    lens: &[u32],
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<ManifestRow>, PackError> {
    let read_dict = |r: &mut CursorReader<'_>,
                     budget: &mut AllocBudget,
                     label: &'static str|
     -> Result<(Vec<SharedStr>, usize), PackError> {
        let n = r.read_varint_u32()? as usize;
        let mut dict = if VALIDATE_ONLY {
            check_vec_bounds(n, limits.max_objects, r.remaining(), 1, label)?;
            Vec::new()
        } else {
            checked_vec_capacity(n, limits.max_objects, r.remaining(), 1, label)?
        };
        for _ in 0..n {
            if let Some(s) =
                r.read_len_prefixed_shared_str_charged::<VALIDATE_ONLY>(1024, label, budget)?
            {
                dict.push(s);
            }
        }
        Ok((dict, n))
    };
    let (tasks, n_tasks) = read_dict(r, budget, "manifest tasks")?;
    let (slugs, n_slugs) = read_dict(r, budget, "manifest slugs")?;
    let (mimes, n_mimes) = read_dict(r, budget, "manifest mimes")?;

    let n = r.read_varint_u32()? as usize;
    let max_aliases = limits.max_objects.saturating_mul(4);
    budget.charge_vec::<ManifestRow>(n, "manifest rows")?;
    let mut rows = if VALIDATE_ONLY {
        check_vec_bounds(n, max_aliases, r.remaining(), 6, "manifest rows")?;
        Vec::new()
    } else {
        checked_vec_capacity(n, max_aliases, r.remaining(), 6, "manifest rows")?
    };
    let (mut prev_slug, mut prev_oid) = (0, 0);
    let mut prev_uid: Option<&str> = None;
    for _ in 0..n {
        let ti = r.read_varint_u32()? as usize;
        let si = if lean {
            read_step(r, &mut prev_slug, "manifest slug index")?
        } else {
            r.read_varint_u32()? as usize
        };
        if ti >= n_tasks {
            return Err(PackError::OutOfRangeOrdinal("manifest task index"));
        }
        if si >= n_slugs {
            return Err(PackError::OutOfRangeOrdinal("manifest slug index"));
        }
        let version_uid_s = r.read_len_prefixed_str_slice(512, "manifest version_uid")?;
        budget.charge(version_uid_s.len(), "manifest version_uid")?;
        let before = prev_uid.replace(version_uid_s);
        let has_parent = r.read_u8()?;
        let parent_s = match has_parent {
            0 => None,
            1 => {
                let p = r.read_len_prefixed_str_slice(512, "manifest parent_version_uid")?;
                budget.charge(p.len(), "manifest parent_version_uid")?;
                Some(p)
            }
            2 if lean && before.is_some() => {
                budget.charge(before.map_or(0, str::len), "manifest parent_version_uid")?;
                before
            }
            _ => {
                return Err(PackError::CorruptData(
                    "invalid manifest parent flag".into(),
                ));
            }
        };
        let mi = r.read_varint_u32()? as usize;
        if mi >= n_mimes {
            return Err(PackError::OutOfRangeOrdinal("manifest mime index"));
        }
        let sha_mode = r.read_u8()?;
        let mut byte_size = None;
        let sha256 = match sha_mode {
            1 => {
                let oid = if lean {
                    read_step(r, &mut prev_oid, "manifest obj_id")?
                } else {
                    r.read_varint_u32()? as usize
                };
                if oid >= n_objs {
                    return Err(PackError::OutOfRangeOrdinal("manifest obj_id"));
                }
                if lean {
                    byte_size = Some(lens.get(oid).map_or(0, |&len| u64::from(len)));
                }
                if VALIDATE_ONLY {
                    [0u8; 32]
                } else {
                    object_shas.expect("object_shas present when !VALIDATE_ONLY")[oid]
                }
            }
            0 => r.read_array::<32>()?,
            _ => {
                return Err(PackError::CorruptData(
                    "invalid manifest sha encoding".into(),
                ));
            }
        };
        let byte_size = match byte_size {
            Some(len) => len,
            None => r.read_varint_u64()?,
        };
        let cold_flag = r.read_u8()?;
        let cold = match cold_flag {
            0 => false,
            1 => true,
            _ => return Err(PackError::CorruptData("invalid manifest cold flag".into())),
        };
        if !VALIDATE_ONLY {
            rows.push(ManifestRow {
                task: tasks[ti].clone(),
                slug: slugs[si].clone(),
                version_uid: version_uid_s.to_string(),
                parent_version_uid: parent_s.map(str::to_string),
                mime: mimes[mi].clone(),
                sha256,
                byte_size,
                cold,
            });
        }
    }
    Ok(rows)
}

/// Encode `ref_graph` rows deterministically.
pub(crate) fn encode_ref_graph_section(edges: &[RefEdgeRow], out: &mut Vec<u8>) {
    let mut kinds: BTreeMap<&str, u32> = BTreeMap::new();
    for e in edges {
        kinds.entry(e.kind.as_str()).or_insert(0);
    }
    encode_varint_u32(kinds.len() as u32, out);
    for (idx, (k, slot)) in kinds.iter_mut().enumerate() {
        *slot = idx as u32;
        encode_len_prefixed(k.as_bytes(), out);
    }
    encode_varint_u32(edges.len() as u32, out);
    for e in edges {
        encode_len_prefixed(e.from_id.as_bytes(), out);
        encode_len_prefixed(e.to_id.as_bytes(), out);
        encode_varint_u32(kinds[e.kind.as_str()], out);
    }
}

/// Shared `ref_graph` decoder/validator with identical bounds and `AllocBudget` charges.
pub(crate) fn decode_ref_graph_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<RefEdgeRow>, PackError> {
    let nk = r.read_varint_u32()? as usize;
    let mut kinds = if VALIDATE_ONLY {
        check_vec_bounds(nk, 4096, r.remaining(), 1, "ref_graph kinds")?;
        Vec::new()
    } else {
        checked_vec_capacity(nk, 4096, r.remaining(), 1, "ref_graph kinds")?
    };
    for _ in 0..nk {
        if let Some(k) =
            r.read_len_prefixed_shared_str_charged::<VALIDATE_ONLY>(256, "ref_graph kind", budget)?
        {
            kinds.push(k);
        }
    }
    let ne = r.read_varint_u32()? as usize;
    let max_edges = limits.max_chunks;
    budget.charge_vec::<RefEdgeRow>(ne, "ref_graph edges")?;
    let mut edges = if VALIDATE_ONLY {
        check_vec_bounds(ne, max_edges, r.remaining(), 3, "ref_graph edges")?;
        Vec::new()
    } else {
        checked_vec_capacity(ne, max_edges, r.remaining(), 3, "ref_graph edges")?
    };
    for _ in 0..ne {
        let from_s = r.read_len_prefixed_str_slice(512, "ref_graph from_id")?;
        budget.charge(from_s.len(), "ref_graph from_id")?;
        let to_s = r.read_len_prefixed_str_slice(512, "ref_graph to_id")?;
        budget.charge(to_s.len(), "ref_graph to_id")?;
        let ki = r.read_varint_u32()? as usize;
        if ki >= nk {
            return Err(PackError::OutOfRangeOrdinal("ref_graph kind index"));
        }
        if !VALIDATE_ONLY {
            edges.push(RefEdgeRow {
                from_id: from_s.to_string(),
                to_id: to_s.to_string(),
                kind: kinds[ki].clone(),
            });
        }
    }
    Ok(edges)
}

/// Encode `search_index` rows deterministically.
pub(crate) fn encode_search_index_section(rows: &[SearchIndexRow], out: &mut Vec<u8>) {
    encode_varint_u32(rows.len() as u32, out);
    for row in rows {
        encode_len_prefixed(row.scope.as_bytes(), out);
        encode_varint_u32(row.group_id, out);
        encode_varint_u32(row.tok_buckets, out);
        encode_varint_u32(row.bg_buckets, out);
        encode_varint_u32(row.q_buckets, out);
        out.push(row.q);
        out.push(row.win);
        encode_len_prefixed(&row.tok_plane, out);
        encode_len_prefixed(&row.bg_plane, out);
        encode_len_prefixed(&row.q_plane, out);
    }
}

/// Shared `search_index` decoder/validator with identical bounds and `AllocBudget` charges.
pub(crate) fn decode_search_index_section_inner<const VALIDATE_ONLY: bool>(
    r: &mut CursorReader<'_>,
    limits: &Limits,
    budget: &mut AllocBudget,
) -> Result<Vec<SearchIndexRow>, PackError> {
    let n = r.read_varint_u32()? as usize;
    let max_rows = limits.max_blocks.saturating_mul(2);
    budget.charge_vec::<SearchIndexRow>(n, "search_index rows")?;
    let mut rows = if VALIDATE_ONLY {
        check_vec_bounds(n, max_rows, r.remaining(), 8, "search_index rows")?;
        Vec::new()
    } else {
        checked_vec_capacity(n, max_rows, r.remaining(), 8, "search_index rows")?
    };
    for _ in 0..n {
        let scope_s = r.read_len_prefixed_str_slice(64, "search_index scope")?;
        budget.charge(scope_s.len(), "search_index scope")?;
        let group_id = r.read_varint_u32()?;
        let tok_buckets = r.read_varint_u32()?;
        let bg_buckets = r.read_varint_u32()?;
        let q_buckets = r.read_varint_u32()?;
        let q = r.read_u8()?;
        let win = r.read_u8()?;
        let tok_slice =
            r.read_len_prefixed_bytes(limits.max_table_len, "search_index tok_plane")?;
        budget.charge(tok_slice.len(), "search_index tok_plane")?;
        let bg_slice = r.read_len_prefixed_bytes(limits.max_table_len, "search_index bg_plane")?;
        budget.charge(bg_slice.len(), "search_index bg_plane")?;
        let q_slice = r.read_len_prefixed_bytes(limits.max_table_len, "search_index q_plane")?;
        budget.charge(q_slice.len(), "search_index q_plane")?;
        if !VALIDATE_ONLY {
            rows.push(SearchIndexRow {
                scope: scope_s.to_string(),
                group_id,
                tok_buckets,
                bg_buckets,
                q_buckets,
                q,
                win,
                tok_plane: tok_slice.to_vec(),
                bg_plane: bg_slice.to_vec(),
                q_plane: q_slice.to_vec(),
            });
        }
    }
    Ok(rows)
}
