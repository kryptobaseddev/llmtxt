//! Rebuildable, pack-digest-stamped SQL-row Index Web (`T875` / `T876`).
//!
//! Pure functions over [`PackTables`] and host-supplied [`RefEdgeRow`]s with zero I/O and
//! zero Markdown parsing. Every index table carries the deterministic `pack_digest` it covers
//! and can be dropped and rebuilt identically from the pack.
//!
//! Supports three index profiles:
//! - [`IndexProfile::Minimal`]: omits `composition` (rebuilt on demand from pack object recipes).
//! - [`IndexProfile::Default`]: indexes HEAD (latest) versions in `composition` and `ident_refs`,
//!   plus a `version_changes` delta table for version-to-version chunk diffs while preserving
//!   lookup, entry, outline, and backlinks.
//! - [`IndexProfile::Full`]: indexes every historical version in `composition` and `ident_refs`.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{
    AllocBudget, CursorReader, Limits, PackError, checked_vec_capacity, encode_len_prefixed,
    encode_varint_u32, encode_varint_u64, sha256_bytes,
};
use crate::pack::ids::IdentifierRow;
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::{Source, StageRegistry};
use crate::pack::tables::{ObjectRow, PackTables};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};

/// Pack metadata key storing a real, lossless, full-column encoded [`IndexWeb`].
pub const INDEX_WEB_META_KEY: &str = "index_web/1";
const COMPACT_INDEX_MAGIC: &[u8; 8] = b"LTXIDX1\0";

/// Compute the canonical 32-byte digest of a [`PackTables`] snapshot over everything the
/// [`IndexWeb`] indexes.
///
/// Covers every block's `(id, method, raw_len, sha256)` plus the deterministic `tables_blob`
/// excluding the optional self-embedded `meta["index_web/1"]` entry, so embedding an index
/// inside a pack preserves the exact digest it is bound to while any change to blocks, chunks,
/// objects, manifest, refs, identifiers, search index, or host metadata invalidates the binding.
pub fn pack_digest(tables: &PackTables) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"LTXP2-DIGEST");
    h.update((tables.blocks.len() as u64).to_le_bytes());
    for b in &tables.blocks {
        h.update(b.id.to_le_bytes());
        h.update((b.method.len() as u32).to_le_bytes());
        h.update(b.method.as_bytes());
        h.update(b.raw_len.to_le_bytes());
        h.update(b.sha256);
    }
    let blob = tables.encode_indexed_tables_blob();
    h.update((blob.len() as u64).to_le_bytes());
    h.update(&blob);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Compute the exact same canonical 32-byte pack digest directly from flat-pack parsed slices
/// (blocks metadata + `tables_raw` prefix/suffix around Section 6 `meta`), excluding
/// `meta["index_web/1"]` without eagerly materializing all `ObjectRow`s.
pub(crate) fn compute_pack_digest_from_parts<'a, I>(
    blocks: I,
    n_blocks: usize,
    tables_prefix: &[u8],
    meta: &[(String, Vec<u8>)],
    tables_suffix: &[u8],
) -> [u8; 32]
where
    I: IntoIterator<Item = (u32, &'a str, u32, &'a [u8; 32])>,
{
    let mut h = Sha256::new();
    h.update(b"LTXP2-DIGEST");
    h.update((n_blocks as u64).to_le_bytes());
    for (id, method, raw_len, sha256) in blocks {
        h.update(id.to_le_bytes());
        h.update((method.len() as u32).to_le_bytes());
        h.update(method.as_bytes());
        h.update(raw_len.to_le_bytes());
        h.update(sha256);
    }
    let mut meta_filtered: Vec<&(String, Vec<u8>)> = meta
        .iter()
        .filter(|(k, _)| k.as_str() != INDEX_WEB_META_KEY)
        .collect();
    meta_filtered.sort_by(|a, b| a.0.cmp(&b.0));
    let mut meta_buf = Vec::new();
    encode_varint_u32(meta_filtered.len() as u32, &mut meta_buf);
    for (k, v) in meta_filtered {
        encode_len_prefixed(k.as_bytes(), &mut meta_buf);
        encode_len_prefixed(v, &mut meta_buf);
    }
    let total_blob_len = (tables_prefix.len() + meta_buf.len() + tables_suffix.len()) as u64;
    h.update(total_blob_len.to_le_bytes());
    h.update(tables_prefix);
    h.update(&meta_buf);
    h.update(tables_suffix);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Indexing profile trading index size against pre-materialized historical detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexProfile {
    /// Omit `composition` completely (rebuildable on demand from pack object recipes).
    Minimal,
    /// Index latest (HEAD) versions in `composition` and `ident_refs` plus `version_changes`
    /// chunk deltas.
    #[default]
    Default,
    /// Index every historical version in `composition` and `ident_refs`.
    Full,
}

/// Build options for [`IndexWeb::rebuild_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexBuildOptions {
    pub profile: IndexProfile,
    /// When `true`, any unreadable object (e.g. missing external Source or over limits) returns
    /// `Err(...)` instead of recording it in `skipped` and setting `complete = false`.
    pub strict: bool,
}

impl Default for IndexBuildOptions {
    fn default() -> Self {
        Self {
            profile: IndexProfile::Default,
            strict: false,
        }
    }
}

/// Explicit record of an object that could not be scanned during [`IndexWeb`] rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedObject {
    pub object_sha256: [u8; 32],
    pub reason: String,
}

/// One logical document summary row (`documents` SQL table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentIndexRow {
    pub pack_digest: [u8; 32],
    /// Canonical document address (`"<task>/<slug>"`, or hex SHA-256 for unmanifested objects).
    pub doc_id: String,
    pub task: String,
    pub slug: String,
    /// Kind/area derived from task/MIME (e.g. `"text/markdown"`, `"application/json"`).
    pub kind: String,
    pub mime: String,
    pub head_version_uid: String,
    pub head_sha256: [u8; 32],
    pub head_size: u64,
    pub version_count: u32,
    pub cold: bool,
    pub links_in: u32,
    pub links_out: u32,
    /// Deterministic recency rank (higher = newer in parent chain / version order).
    pub updated_rank: u32,
}

/// One document version row (`versions` SQL table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionIndexRow {
    pub pack_digest: [u8; 32],
    pub doc_id: String,
    pub version_uid: String,
    pub parent_version_uid: Option<String>,
    pub sha256: [u8; 32],
    pub byte_size: u64,
    /// True iff another version in the same document family supersedes this version.
    pub superseded: bool,
    pub cold: bool,
    pub mime: String,
    /// Position along the family history chain (`0` = root, higher = newer).
    pub seq_rank: u32,
}

/// One object-to-chunk composition row (`composition` SQL table; `byte_offset` avoids SQL reserved word `offset`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionRow {
    pub pack_digest: [u8; 32],
    pub object_sha256: [u8; 32],
    pub chunk_seq: u32,
    pub chunk_id: u32,
    pub block_id: u32,
    /// Byte offset of this chunk within the reconstructed object (`byte_offset` in SQL).
    pub byte_offset: u32,
    /// Uncompressed byte length of this chunk.
    pub byte_len: u32,
    /// First 4 bytes (8 lowercase hex chars) of the chunk's uncompressed SHA-256.
    pub chunk_sha_prefix: [u8; 4],
}

/// Compact version-to-version chunk delta row (`version_changes` SQL table).
///
/// Stores only chunk IDs added relative to `parent_version_uid`, letting `outline(doc, since_version)`
/// identify changed chunks across history without materializing full historical `composition` rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionChangeRow {
    pub pack_digest: [u8; 32],
    pub doc_id: String,
    pub version_uid: String,
    pub parent_version_uid: Option<String>,
    /// Sorted unique chunk IDs present in this version that were absent in `parent_version_uid`.
    pub added_chunk_ids: Vec<u32>,
    /// Sorted unique chunk IDs present in `parent_version_uid` that were absent in this version.
    pub removed_chunk_ids: Vec<u32>,
}

/// One solid block summary row (`blocks` index table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockIndexRow {
    pub pack_digest: [u8; 32],
    pub block_id: u32,
    pub method: String,
    pub raw_len: u32,
    pub comp_len: u32,
    pub sha256: [u8; 32],
    pub chunk_count: u32,
}

/// One pack-digest-stamped reference graph edge (`refs` SQL table; backlinks indexed by `to_id`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StampedRefRow {
    pub pack_digest: [u8; 32],
    pub from_id: String,
    pub to_id: String,
    pub kind: String,
}

/// One identifier occurrence row (`ident_refs` SQL table).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IdentOccurrenceRow {
    pub pack_digest: [u8; 32],
    /// `"sha256"`, `"sha1"`, or `"uuid"`.
    pub kind: String,
    /// Canonical lowercase identifier string.
    pub value_hex: String,
    pub object_sha256: [u8; 32],
    pub doc_id: String,
    pub version_uid: String,
}

/// Byte-size breakdown of every table in an [`IndexWeb`] (logical row payload bytes or compact packed bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexTableSizes {
    pub documents_bytes: usize,
    pub versions_bytes: usize,
    pub composition_bytes: usize,
    pub version_changes_bytes: usize,
    pub blocks_bytes: usize,
    pub refs_bytes: usize,
    pub identifiers_bytes: usize,
    pub ident_refs_bytes: usize,
    pub search_index_bytes: usize,
    pub total_bytes: usize,
}

/// Complete SQL-portable, pack-digest-stamped Index Web rebuildable from [`PackTables`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexWeb {
    pub pack_digest: [u8; 32],
    pub profile: IndexProfile,
    /// True iff every object in the pack was read and indexed without skipping any object.
    pub complete: bool,
    /// Explicit list of objects skipped during rebuild (empty when `complete == true`).
    pub skipped: Vec<SkippedObject>,
    pub documents: Vec<DocumentIndexRow>,
    pub versions: Vec<VersionIndexRow>,
    pub composition: Vec<CompositionRow>,
    pub version_changes: Vec<VersionChangeRow>,
    pub blocks: Vec<BlockIndexRow>,
    pub refs: Vec<StampedRefRow>,
    pub identifiers: Vec<IdentifierRow>,
    pub ident_refs: Vec<IdentOccurrenceRow>,
    pub search_index: Vec<SearchIndexRow>,
}

impl IndexWeb {
    pub(super) fn pack_mismatch(&self, reader: &PackReader) -> Option<String> {
        let digest = reader.pack_digest();
        (self.pack_digest != digest).then(|| {
            format!(
                "index pack_digest mismatch: index={} pack={}",
                hex::encode(self.pack_digest),
                hex::encode(digest)
            )
        })
    }

    /// Rebuild an [`IndexWeb`] using the default compact profile (`IndexProfile::Default`).
    ///
    /// If any object cannot be read (e.g. missing external source or over limits), it is recorded
    /// in `self.skipped` and `self.complete` is set to `false` (never silently omitted).
    pub fn rebuild(
        tables: &PackTables,
        host_refs: &[RefEdgeRow],
        source: Option<&dyn Source>,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        Self::rebuild_with_options(
            tables,
            host_refs,
            source,
            limits,
            IndexBuildOptions::default(),
        )
    }

    /// Rebuild an [`IndexWeb`] strictly, failing immediately if any object cannot be read.
    pub fn rebuild_strict(
        tables: &PackTables,
        host_refs: &[RefEdgeRow],
        source: Option<&dyn Source>,
        limits: &Limits,
        profile: IndexProfile,
    ) -> Result<Self, PackError> {
        Self::rebuild_with_options(
            tables,
            host_refs,
            source,
            limits,
            IndexBuildOptions {
                profile,
                strict: true,
            },
        )
    }

    /// Rebuild an [`IndexWeb`] from `tables` and optional `host_refs` with explicit [`IndexBuildOptions`].
    pub fn rebuild_with_options(
        tables: &PackTables,
        host_refs: &[RefEdgeRow],
        source: Option<&dyn Source>,
        limits: &Limits,
        options: IndexBuildOptions,
    ) -> Result<Self, PackError> {
        // Its rows name objects by their full address.
        if tables.short_len().is_some() {
            return Err(PackError::Unsupported("an index web with short addresses"));
        }
        let digest = pack_digest(tables);

        // Merge pack-embedded ref_graph + host-supplied refs deterministically
        let mut refs: Vec<StampedRefRow> =
            Vec::with_capacity(tables.ref_graph.len() + host_refs.len());
        for e in tables.ref_graph.iter().chain(host_refs.iter()) {
            refs.push(StampedRefRow {
                pack_digest: digest,
                from_id: e.from_id.clone(),
                to_id: e.to_id.clone(),
                kind: e.kind.as_str().to_string(),
            });
        }
        refs.sort();
        refs.dedup();

        let mut in_counts: HashMap<&str, u32> = HashMap::new();
        let mut out_counts: HashMap<&str, u32> = HashMap::new();
        for r in &refs {
            *out_counts.entry(r.from_id.as_str()).or_insert(0) += 1;
            *in_counts.entry(r.to_id.as_str()).or_insert(0) += 1;
        }

        // Build `documents` and `versions` from manifest (synthesizing a deterministic doc/v1 row
        // for unmanifested standalone objects so every object in the pack is addressable).
        let mut families: BTreeMap<(String, String), Vec<&ManifestRow>> = BTreeMap::new();
        let mut manifested_shas: HashSet<[u8; 32]> = HashSet::new();
        for m in &tables.manifest {
            manifested_shas.insert(m.sha256);
            families
                .entry((m.task.as_str().to_string(), m.slug.as_str().to_string()))
                .or_default()
                .push(m);
        }

        let mut documents: Vec<DocumentIndexRow> = Vec::new();
        let mut versions: Vec<VersionIndexRow> = Vec::new();
        let mut sha_to_doc_ver: HashMap<[u8; 32], (String, String)> = HashMap::new();
        let mut head_shas: HashSet<[u8; 32]> = HashSet::new();

        for ((task, slug), rows) in &families {
            let doc_id = format!("{task}/{slug}");
            let mut parents_cited: HashSet<&str> = HashSet::with_capacity(rows.len());
            let mut by_ver: HashMap<&str, &ManifestRow> = HashMap::with_capacity(rows.len());
            for &r in rows {
                by_ver.insert(r.version_uid.as_str(), r);
                if let Some(ref p) = r.parent_version_uid {
                    parents_cited.insert(p.as_str());
                }
            }

            let mut depth_map: HashMap<&str, u32> = HashMap::with_capacity(rows.len());
            for &r in rows {
                let mut d = 0u32;
                let mut cur = r.parent_version_uid.as_deref();
                let mut guard = 0usize;
                while let Some(p) = cur {
                    if guard >= rows.len() {
                        break;
                    }
                    guard += 1;
                    d += 1;
                    cur = by_ver
                        .get(p)
                        .and_then(|pr| pr.parent_version_uid.as_deref());
                }
                depth_map.insert(r.version_uid.as_str(), d);
            }

            let mut sorted_rows = rows.clone();
            sorted_rows.sort_by(|a, b| {
                let da = depth_map.get(a.version_uid.as_str()).copied().unwrap_or(0);
                let db = depth_map.get(b.version_uid.as_str()).copied().unwrap_or(0);
                da.cmp(&db)
                    .then_with(|| a.version_uid.cmp(&b.version_uid))
                    .then_with(|| a.sha256.cmp(&b.sha256))
            });

            for &r in &sorted_rows {
                let superseded = parents_cited.contains(r.version_uid.as_str());
                let seq_rank = depth_map.get(r.version_uid.as_str()).copied().unwrap_or(0);
                versions.push(VersionIndexRow {
                    pack_digest: digest,
                    doc_id: doc_id.clone(),
                    version_uid: r.version_uid.clone(),
                    parent_version_uid: r.parent_version_uid.clone(),
                    sha256: r.sha256,
                    byte_size: r.byte_size,
                    superseded,
                    cold: r.cold,
                    mime: r.mime.as_str().to_string(),
                    seq_rank,
                });
                sha_to_doc_ver
                    .entry(r.sha256)
                    .or_insert_with(|| (doc_id.clone(), r.version_uid.clone()));
            }

            let head = sorted_rows
                .iter()
                .copied()
                .filter(|r| !parents_cited.contains(r.version_uid.as_str()))
                .max_by(|a, b| {
                    let da = depth_map.get(a.version_uid.as_str()).copied().unwrap_or(0);
                    let db = depth_map.get(b.version_uid.as_str()).copied().unwrap_or(0);
                    da.cmp(&db).then_with(|| a.version_uid.cmp(&b.version_uid))
                })
                .unwrap_or(*sorted_rows.last().unwrap());

            head_shas.insert(head.sha256);
            let head_rank = depth_map
                .get(head.version_uid.as_str())
                .copied()
                .unwrap_or(0);
            documents.push(DocumentIndexRow {
                pack_digest: digest,
                doc_id: doc_id.clone(),
                task: task.clone(),
                slug: slug.clone(),
                kind: head.mime.as_str().to_string(),
                mime: head.mime.as_str().to_string(),
                head_version_uid: head.version_uid.clone(),
                head_sha256: head.sha256,
                head_size: head.byte_size,
                version_count: sorted_rows.len() as u32,
                cold: head.cold,
                links_in: in_counts.get(doc_id.as_str()).copied().unwrap_or(0),
                links_out: out_counts.get(doc_id.as_str()).copied().unwrap_or(0),
                updated_rank: head_rank,
            });
        }

        // Unmanifested standalone objects
        for obj in &tables.objects {
            if manifested_shas.contains(&obj.sha256) {
                continue;
            }
            let hex_sha = hex::encode(obj.sha256);
            head_shas.insert(obj.sha256);
            versions.push(VersionIndexRow {
                pack_digest: digest,
                doc_id: hex_sha.clone(),
                version_uid: "v1".to_string(),
                parent_version_uid: None,
                sha256: obj.sha256,
                byte_size: u64::from(obj.raw_len),
                superseded: false,
                cold: false,
                mime: "application/octet-stream".to_string(),
                seq_rank: 0,
            });
            documents.push(DocumentIndexRow {
                pack_digest: digest,
                doc_id: hex_sha.clone(),
                task: "unassigned".to_string(),
                slug: hex_sha.clone(),
                kind: "application/octet-stream".to_string(),
                mime: "application/octet-stream".to_string(),
                head_version_uid: "v1".to_string(),
                head_sha256: obj.sha256,
                head_size: u64::from(obj.raw_len),
                version_count: 1,
                cold: false,
                links_in: in_counts.get(hex_sha.as_str()).copied().unwrap_or(0),
                links_out: out_counts.get(hex_sha.as_str()).copied().unwrap_or(0),
                updated_rank: 0,
            });
            sha_to_doc_ver.insert(obj.sha256, (hex_sha, "v1".to_string()));
        }

        // Build `blocks` index rows
        let mut chunks_per_block = vec![0u32; tables.blocks.len()];
        for c in &tables.chunks {
            if let Some(slot) = chunks_per_block.get_mut(c.block_id as usize) {
                *slot += 1;
            }
        }
        let blocks: Vec<BlockIndexRow> = tables
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| BlockIndexRow {
                pack_digest: digest,
                block_id: b.id,
                method: b.method.as_str().to_string(),
                raw_len: b.raw_len,
                comp_len: b.data.len() as u32,
                sha256: b.sha256,
                chunk_count: chunks_per_block[i],
            })
            .collect();

        // Build `composition`, `version_changes`, and `ident_refs`
        let mut reader = PackReader::from_tables_with(
            tables.clone(),
            CodecRegistry::default(),
            StageRegistry::default(),
            *limits,
        )?;
        let mut chunk_sha4: HashMap<u32, [u8; 4]> = HashMap::new();
        let mut composition: Vec<CompositionRow> = Vec::new();
        let mut ident_refs: Vec<IdentOccurrenceRow> = Vec::new();
        let mut skipped: Vec<SkippedObject> = Vec::new();

        // Map object sha256 -> local chunk_id set for fast compact version_changes calculation
        let mut obj_chunk_sets: HashMap<[u8; 32], HashSet<u32>> =
            HashMap::with_capacity(tables.objects.len());
        for obj in &tables.objects {
            if let Some(slice) = obj.slice_chunks.first() {
                let mut set = HashSet::with_capacity(slice.len());
                for cr in slice {
                    if let ChunkRef::Local(cid) = *cr {
                        set.insert(cid);
                    }
                }
                obj_chunk_sets.insert(obj.sha256, set);
            }
        }

        // Build compact version-to-version chunk change deltas (used by Default profile for O(delta) outline diffs)
        let mut version_changes: Vec<VersionChangeRow> = Vec::new();
        if options.profile != IndexProfile::Minimal {
            let ver_sha_by_key: HashMap<(&str, &str), [u8; 32]> = versions
                .iter()
                .map(|v| ((v.doc_id.as_str(), v.version_uid.as_str()), v.sha256))
                .collect();
            for v in &versions {
                let Some(ref puid) = v.parent_version_uid else {
                    continue;
                };
                let Some(&parent_sha) = ver_sha_by_key.get(&(v.doc_id.as_str(), puid.as_str()))
                else {
                    continue;
                };
                let cur_set = obj_chunk_sets.get(&v.sha256);
                let par_set = obj_chunk_sets.get(&parent_sha);
                let (Some(cs), Some(ps)) = (cur_set, par_set) else {
                    continue;
                };
                let mut added: Vec<u32> = cs.difference(ps).copied().collect();
                let mut removed: Vec<u32> = ps.difference(cs).copied().collect();
                added.sort_unstable();
                removed.sort_unstable();
                version_changes.push(VersionChangeRow {
                    pack_digest: digest,
                    doc_id: v.doc_id.clone(),
                    version_uid: v.version_uid.clone(),
                    parent_version_uid: Some(puid.clone()),
                    added_chunk_ids: added,
                    removed_chunk_ids: removed,
                });
            }
        }

        let mut budget = AllocBudget::new(limits.max_decode_bytes);
        let wanted =
            |sha256: &[u8; 32]| options.profile == IndexProfile::Full || head_shas.contains(sha256);
        let keep = |_: &PackReader, row: &ObjectRow| wanted(&row.sha256);
        // Blocks decide the reading order. The rows go back in object order below.
        reader.scan_objects(limits, &mut budget, keep, |reader, _, obj, budget| {
            let is_head = head_shas.contains(&obj.sha256);
            let include_comp_for_obj = match options.profile {
                IndexProfile::Minimal => false,
                IndexProfile::Default => is_head,
                IndexProfile::Full => true,
            };
            if include_comp_for_obj && let Some(slice) = obj.slice_chunks.first() {
                let mut obj_off = 0u32;
                for (seq, cr) in slice.iter().enumerate() {
                    if let ChunkRef::Local(cid) = *cr {
                        let loc = tables
                            .chunks
                            .get(cid as usize)
                            .ok_or(PackError::OutOfRangeOrdinal("composition chunk_id"))?;
                        let prefix = if let Some(&p) = chunk_sha4.get(&cid) {
                            p
                        } else {
                            let dec = reader.get_decoded_chunk_bounded(cid, limits, budget)?;
                            let full = sha256_bytes(&dec);
                            let p = [full[0], full[1], full[2], full[3]];
                            chunk_sha4.insert(cid, p);
                            p
                        };
                        let blen = if loc.decoded_len > 0 {
                            loc.decoded_len
                        } else {
                            loc.len
                        };
                        composition.push(CompositionRow {
                            pack_digest: digest,
                            object_sha256: obj.sha256,
                            chunk_seq: seq as u32,
                            chunk_id: cid,
                            block_id: loc.block_id,
                            byte_offset: obj_off,
                            byte_len: blen,
                            chunk_sha_prefix: prefix,
                        });
                        obj_off = obj_off.saturating_add(blen);
                    }
                }
            }

            // Scan object bytes for typed identifiers (HEAD-only in Default/Minimal; all in Full)
            let scan_idents_for_obj = match options.profile {
                IndexProfile::Minimal | IndexProfile::Default => is_head,
                IndexProfile::Full => true,
            };
            if scan_idents_for_obj {
                match reader.reconstruct_row_bounded(&obj, source, limits, budget) {
                    Ok(bytes) => {
                        let (doc_id, version_uid) = sha_to_doc_ver
                            .get(&obj.sha256)
                            .cloned()
                            .unwrap_or_else(|| (hex::encode(obj.sha256), "v1".to_string()));
                        scan_ident_occurrences(
                            digest,
                            obj.sha256,
                            &doc_id,
                            &version_uid,
                            &bytes,
                            &mut ident_refs,
                        );
                    }
                    Err(err) => {
                        if options.strict {
                            return Err(err);
                        }
                        skipped.push(SkippedObject {
                            object_sha256: obj.sha256,
                            reason: err.to_string(),
                        });
                    }
                }
            }
            Ok(())
        })?;
        let ordinal: HashMap<[u8; 32], usize> = tables
            .objects
            .iter()
            .enumerate()
            .map(|(oi, obj)| (obj.sha256, oi))
            .collect();
        composition.sort_by_key(|row| ordinal[&row.object_sha256]);
        skipped.sort_by_key(|row| ordinal[&row.object_sha256]);
        ident_refs.sort();
        ident_refs.dedup();

        // Filter search_index in Default/Minimal to HEAD blocks only (Tier 0) when possible
        let search_index = match options.profile {
            IndexProfile::Full => tables.search_index.clone(),
            IndexProfile::Default | IndexProfile::Minimal => {
                let head_blocks: HashSet<u32> = tables
                    .objects
                    .iter()
                    .filter(|o| head_shas.contains(&o.sha256))
                    .map(|o| o.block)
                    .collect();
                tables
                    .search_index
                    .iter()
                    .filter(|r| r.scope != "pack" || head_blocks.contains(&r.group_id))
                    .cloned()
                    .collect()
            }
        };

        let complete = skipped.is_empty();

        Ok(Self {
            pack_digest: digest,
            profile: options.profile,
            complete,
            skipped,
            documents,
            versions,
            composition,
            version_changes,
            blocks,
            refs,
            identifiers: tables.identifiers.clone(),
            ident_refs,
            search_index,
        })
    }

    /// Logical uncompressed row payload byte sizes per table (for baseline comparison).
    pub fn table_byte_sizes(&self) -> IndexTableSizes {
        let documents_bytes: usize = self
            .documents
            .iter()
            .map(|d| {
                32 + d.doc_id.len()
                    + d.task.len()
                    + d.slug.len()
                    + d.kind.len()
                    + d.mime.len()
                    + d.head_version_uid.len()
                    + 32
                    + 8
                    + 4
                    + 1
                    + 4
                    + 4
                    + 4
            })
            .sum();
        let versions_bytes: usize = self
            .versions
            .iter()
            .map(|v| {
                32 + v.doc_id.len()
                    + v.version_uid.len()
                    + v.parent_version_uid.as_ref().map_or(0, String::len)
                    + 32
                    + 8
                    + 1
                    + 1
                    + v.mime.len()
                    + 4
            })
            .sum();
        let composition_bytes = self.composition.len() * (32 + 32 + 4 + 4 + 4 + 4 + 4 + 4);
        let version_changes_bytes: usize = self
            .version_changes
            .iter()
            .map(|vc| {
                32 + vc.doc_id.len()
                    + vc.version_uid.len()
                    + vc.parent_version_uid.as_ref().map_or(0, String::len)
                    + (vc.added_chunk_ids.len() + vc.removed_chunk_ids.len()) * 4
            })
            .sum();
        let blocks_bytes: usize = self
            .blocks
            .iter()
            .map(|b| 32 + 4 + b.method.len() + 4 + 4 + 32 + 4)
            .sum();
        let refs_bytes: usize = self
            .refs
            .iter()
            .map(|r| 32 + r.from_id.len() + r.to_id.len() + r.kind.len())
            .sum();
        let identifiers_bytes: usize = self
            .identifiers
            .iter()
            .map(|r| r.kind.len() + 2 + r.entries.len() + r.block_masks.len())
            .sum();
        let ident_refs_bytes: usize = self
            .ident_refs
            .iter()
            .map(|r| {
                32 + r.kind.len() + r.value_hex.len() + 32 + r.doc_id.len() + r.version_uid.len()
            })
            .sum();
        let search_index_bytes: usize = self
            .search_index
            .iter()
            .map(|s| s.scope.len() + 18 + s.tok_plane.len() + s.bg_plane.len() + s.q_plane.len())
            .sum();
        let total_bytes = documents_bytes
            + versions_bytes
            + composition_bytes
            + version_changes_bytes
            + blocks_bytes
            + refs_bytes
            + identifiers_bytes
            + ident_refs_bytes
            + search_index_bytes;
        IndexTableSizes {
            documents_bytes,
            versions_bytes,
            composition_bytes,
            version_changes_bytes,
            blocks_bytes,
            refs_bytes,
            identifiers_bytes,
            ident_refs_bytes,
            search_index_bytes,
            total_bytes,
        }
    }

    /// Encode the complete [`IndexWeb`] (every column of all 9 tables, plus `pack_digest`,
    /// `profile`, `complete`, and `skipped`) into a real, self-verifying, zstd-compressed binary
    /// blob suitable for embedding in `PackTables.meta` under [`INDEX_WEB_META_KEY`] or storing
    /// alongside a pack.
    ///
    /// When `pack_object_shas` is supplied (in-pack mode), SHA-256 digests already present in the
    /// pack object table are stored by integer ordinal; otherwise all unique SHA-256 digests are
    /// stored once in a local table. Nothing is dropped: [`Self::decode_compact`] reproduces an
    /// equal [`IndexWeb`] bit-for-bit.
    pub fn encode_compact(
        &self,
        pack_object_shas: Option<&[[u8; 32]]>,
    ) -> Result<Vec<u8>, PackError> {
        let base_shas: &[[u8; 32]] = pack_object_shas.unwrap_or(&[]);
        let mut sha_to_idx: HashMap<[u8; 32], u32> = HashMap::with_capacity(base_shas.len() + 64);
        for (i, &sha) in base_shas.iter().enumerate() {
            sha_to_idx.entry(sha).or_insert(i as u32);
        }
        let mut extra_shas: Vec<[u8; 32]> = Vec::new();
        let mut intern_sha = |sha: [u8; 32]| -> u32 {
            if let Some(&idx) = sha_to_idx.get(&sha) {
                idx
            } else {
                let idx = (base_shas.len() + extra_shas.len()) as u32;
                extra_shas.push(sha);
                sha_to_idx.insert(sha, idx);
                idx
            }
        };

        let mut str_set: BTreeMap<&str, u32> = BTreeMap::new();
        for d in &self.documents {
            str_set.entry(d.task.as_str()).or_insert(0);
            str_set.entry(d.kind.as_str()).or_insert(0);
            str_set.entry(d.mime.as_str()).or_insert(0);
        }
        for v in &self.versions {
            str_set.entry(v.mime.as_str()).or_insert(0);
        }
        for b in &self.blocks {
            str_set.entry(b.method.as_str()).or_insert(0);
        }
        for r in &self.refs {
            str_set.entry(r.kind.as_str()).or_insert(0);
        }
        for ir in &self.ident_refs {
            str_set.entry(ir.kind.as_str()).or_insert(0);
        }
        let mut str_list: Vec<&str> = Vec::with_capacity(str_set.len());
        for (i, (s, slot)) in str_set.iter_mut().enumerate() {
            *slot = i as u32;
            str_list.push(s);
        }

        let mut doc_to_idx: HashMap<&str, u32> = HashMap::with_capacity(self.documents.len() + 32);
        for (i, d) in self.documents.iter().enumerate() {
            doc_to_idx.insert(d.doc_id.as_str(), i as u32);
        }
        let base_doc_len = self.documents.len();
        let mut extra_docs: Vec<&str> = Vec::new();
        fn intern_doc<'a>(
            doc_to_idx: &mut HashMap<&'a str, u32>,
            extra_docs: &mut Vec<&'a str>,
            base_doc_len: usize,
            id: &'a str,
        ) -> u32 {
            if let Some(&idx) = doc_to_idx.get(id) {
                idx
            } else {
                let idx = (base_doc_len + extra_docs.len()) as u32;
                extra_docs.push(id);
                doc_to_idx.insert(id, idx);
                idx
            }
        }

        // Pre-intern all SHAs and doc_ids so dictionary sections precede table payloads!
        let doc_head_sha_idxs: Vec<u32> = self
            .documents
            .iter()
            .map(|d| intern_sha(d.head_sha256))
            .collect();
        let ver_doc_idxs: Vec<u32> = self
            .versions
            .iter()
            .map(|v| intern_doc(&mut doc_to_idx, &mut extra_docs, base_doc_len, &v.doc_id))
            .collect();
        let ver_sha_idxs: Vec<u32> = self.versions.iter().map(|v| intern_sha(v.sha256)).collect();
        let comp_sha_idxs: Vec<u32> = self
            .composition
            .iter()
            .map(|c| intern_sha(c.object_sha256))
            .collect();
        let vc_doc_idxs: Vec<u32> = self
            .version_changes
            .iter()
            .map(|vc| intern_doc(&mut doc_to_idx, &mut extra_docs, base_doc_len, &vc.doc_id))
            .collect();
        let blk_sha_idxs: Vec<u32> = self.blocks.iter().map(|b| intern_sha(b.sha256)).collect();
        let ref_from_idxs: Vec<u32> = self
            .refs
            .iter()
            .map(|r| intern_doc(&mut doc_to_idx, &mut extra_docs, base_doc_len, &r.from_id))
            .collect();
        let ref_to_idxs: Vec<u32> = self
            .refs
            .iter()
            .map(|r| intern_doc(&mut doc_to_idx, &mut extra_docs, base_doc_len, &r.to_id))
            .collect();
        let ir_sha_idxs: Vec<u32> = self
            .ident_refs
            .iter()
            .map(|ir| intern_sha(ir.object_sha256))
            .collect();
        let ir_doc_idxs: Vec<u32> = self
            .ident_refs
            .iter()
            .map(|ir| intern_doc(&mut doc_to_idx, &mut extra_docs, base_doc_len, &ir.doc_id))
            .collect();

        let mut payload = Vec::with_capacity(4096);

        // 0. Skipped objects
        encode_varint_u32(self.skipped.len() as u32, &mut payload);
        for sk in &self.skipped {
            payload.extend_from_slice(&sk.object_sha256);
            encode_len_prefixed(sk.reason.as_bytes(), &mut payload);
        }

        // 1. Extra SHA-256 dictionary + string dictionary
        encode_varint_u32(extra_shas.len() as u32, &mut payload);
        for sha in &extra_shas {
            payload.extend_from_slice(sha);
        }
        encode_varint_u32(str_list.len() as u32, &mut payload);
        for s in &str_list {
            encode_len_prefixed(s.as_bytes(), &mut payload);
        }

        // 2. Documents (all 13 per-row fields; slug elided only when doc_id == "{task}/{slug}")
        encode_varint_u32(self.documents.len() as u32, &mut payload);
        for (i, d) in self.documents.iter().enumerate() {
            encode_len_prefixed(d.doc_id.as_bytes(), &mut payload);
            encode_varint_u32(str_set[d.task.as_str()], &mut payload);
            let is_canonical = d.doc_id.len() == d.task.len() + 1 + d.slug.len()
                && d.doc_id.starts_with(d.task.as_str())
                && d.doc_id.as_bytes().get(d.task.len()) == Some(&b'/')
                && d.doc_id.ends_with(d.slug.as_str());
            if is_canonical {
                payload.push(0);
            } else {
                payload.push(1);
                encode_len_prefixed(d.slug.as_bytes(), &mut payload);
            }
            encode_varint_u32(str_set[d.kind.as_str()], &mut payload);
            encode_varint_u32(str_set[d.mime.as_str()], &mut payload);
            encode_len_prefixed(d.head_version_uid.as_bytes(), &mut payload);
            encode_varint_u32(doc_head_sha_idxs[i], &mut payload);
            encode_varint_u64(d.head_size, &mut payload);
            encode_varint_u32(d.version_count, &mut payload);
            payload.push(u8::from(d.cold));
            encode_varint_u32(d.links_in, &mut payload);
            encode_varint_u32(d.links_out, &mut payload);
            encode_varint_u32(d.updated_rank, &mut payload);
        }

        // Extra doc_ids referenced by refs/versions/ident_refs not present in `documents`
        encode_varint_u32(extra_docs.len() as u32, &mut payload);
        for s in &extra_docs {
            encode_len_prefixed(s.as_bytes(), &mut payload);
        }

        // 3. Versions (all 9 per-row fields)
        encode_varint_u32(self.versions.len() as u32, &mut payload);
        let mut prev_vdoc = 0u32;
        for (i, v) in self.versions.iter().enumerate() {
            let didx = ver_doc_idxs[i];
            let d = (didx as i64) - (prev_vdoc as i64);
            let zz = ((d << 1) ^ (d >> 63)) as u32;
            encode_varint_u32(zz, &mut payload);
            prev_vdoc = didx;
            encode_len_prefixed(v.version_uid.as_bytes(), &mut payload);
            match &v.parent_version_uid {
                Some(p) => {
                    payload.push(1);
                    encode_len_prefixed(p.as_bytes(), &mut payload);
                }
                None => payload.push(0),
            }
            encode_varint_u32(ver_sha_idxs[i], &mut payload);
            encode_varint_u64(v.byte_size, &mut payload);
            payload.push((u8::from(v.superseded) << 1) | u8::from(v.cold));
            encode_varint_u32(str_set[v.mime.as_str()], &mut payload);
            encode_varint_u32(v.seq_rank, &mut payload);
        }

        // 4. Composition (all 7 per-row fields)
        encode_varint_u32(self.composition.len() as u32, &mut payload);
        let mut prev_oidx = 0i64;
        let mut prev_cid = 0i64;
        let mut expected_seq = 0u32;
        let mut expected_off = 0u32;
        for (i, c) in self.composition.iter().enumerate() {
            let oidx = comp_sha_idxs[i] as i64;
            let od = oidx - prev_oidx;
            if od != 0 || i == 0 {
                expected_seq = 0;
                expected_off = 0;
            }
            encode_varint_u32(((od << 1) ^ (od >> 63)) as u32, &mut payload);
            prev_oidx = oidx;

            let sd = (c.chunk_seq as i64) - (expected_seq as i64);
            encode_varint_u32(((sd << 1) ^ (sd >> 63)) as u32, &mut payload);
            expected_seq = c.chunk_seq.saturating_add(1);

            let cd = (c.chunk_id as i64) - prev_cid;
            encode_varint_u32(((cd << 1) ^ (cd >> 63)) as u32, &mut payload);
            prev_cid = c.chunk_id as i64;

            encode_varint_u32(c.block_id, &mut payload);

            let ofd = (c.byte_offset as i64) - (expected_off as i64);
            encode_varint_u32(((ofd << 1) ^ (ofd >> 63)) as u32, &mut payload);
            encode_varint_u32(c.byte_len, &mut payload);
            expected_off = c.byte_offset.saturating_add(c.byte_len);

            payload.extend_from_slice(&c.chunk_sha_prefix);
        }

        // 5. Version changes (all 5 per-row fields)
        encode_varint_u32(self.version_changes.len() as u32, &mut payload);
        for (i, vc) in self.version_changes.iter().enumerate() {
            encode_varint_u32(vc_doc_idxs[i], &mut payload);
            encode_len_prefixed(vc.version_uid.as_bytes(), &mut payload);
            match &vc.parent_version_uid {
                Some(p) => {
                    payload.push(1);
                    encode_len_prefixed(p.as_bytes(), &mut payload);
                }
                None => payload.push(0),
            }
            encode_varint_u32(vc.added_chunk_ids.len() as u32, &mut payload);
            let mut prev = 0u32;
            for &cid in &vc.added_chunk_ids {
                encode_varint_u32(cid.saturating_sub(prev), &mut payload);
                prev = cid;
            }
            encode_varint_u32(vc.removed_chunk_ids.len() as u32, &mut payload);
            prev = 0;
            for &cid in &vc.removed_chunk_ids {
                encode_varint_u32(cid.saturating_sub(prev), &mut payload);
                prev = cid;
            }
        }

        // 6. Blocks (all 6 per-row fields)
        encode_varint_u32(self.blocks.len() as u32, &mut payload);
        for (i, b) in self.blocks.iter().enumerate() {
            encode_varint_u32(b.block_id, &mut payload);
            encode_varint_u32(str_set[b.method.as_str()], &mut payload);
            encode_varint_u32(b.raw_len, &mut payload);
            encode_varint_u32(b.comp_len, &mut payload);
            encode_varint_u32(blk_sha_idxs[i], &mut payload);
            encode_varint_u32(b.chunk_count, &mut payload);
        }

        // 7. Refs (all 3 per-row fields)
        encode_varint_u32(self.refs.len() as u32, &mut payload);
        let mut prev_from = 0i64;
        for (i, r) in self.refs.iter().enumerate() {
            let fi = ref_from_idxs[i] as i64;
            let fd = fi - prev_from;
            encode_varint_u32(((fd << 1) ^ (fd >> 63)) as u32, &mut payload);
            prev_from = fi;
            encode_varint_u32(ref_to_idxs[i], &mut payload);
            encode_varint_u32(str_set[r.kind.as_str()], &mut payload);
        }

        // 8. Identifiers (all 5 fields)
        encode_varint_u32(self.identifiers.len() as u32, &mut payload);
        for idr in &self.identifiers {
            encode_len_prefixed(idr.kind.as_bytes(), &mut payload);
            payload.push(idr.width);
            encode_len_prefixed(&idr.entries, &mut payload);
            payload.push(idr.mask_width);
            encode_len_prefixed(&idr.block_masks, &mut payload);
        }

        // 9. Ident refs (all 5 per-row fields)
        encode_varint_u32(self.ident_refs.len() as u32, &mut payload);
        for (i, ir) in self.ident_refs.iter().enumerate() {
            encode_varint_u32(str_set[ir.kind.as_str()], &mut payload);
            encode_len_prefixed(ir.value_hex.as_bytes(), &mut payload);
            encode_varint_u32(ir_sha_idxs[i], &mut payload);
            encode_varint_u32(ir_doc_idxs[i], &mut payload);
            encode_len_prefixed(ir.version_uid.as_bytes(), &mut payload);
        }

        // 10. Search index (all 10 fields)
        encode_varint_u32(self.search_index.len() as u32, &mut payload);
        for s in &self.search_index {
            encode_len_prefixed(s.scope.as_bytes(), &mut payload);
            encode_varint_u32(s.group_id, &mut payload);
            encode_varint_u32(s.tok_buckets, &mut payload);
            encode_varint_u32(s.bg_buckets, &mut payload);
            encode_varint_u32(s.q_buckets, &mut payload);
            payload.push(s.q);
            payload.push(s.win);
            encode_len_prefixed(&s.tok_plane, &mut payload);
            encode_len_prefixed(&s.bg_plane, &mut payload);
            encode_len_prefixed(&s.q_plane, &mut payload);
        }

        let compressed = zstd::encode_all(Cursor::new(&payload), 19)
            .map_err(|e| PackError::CodecFailed(format!("index_web zstd encode: {e}")))?;

        let mut out = Vec::with_capacity(46 + compressed.len());
        out.extend_from_slice(COMPACT_INDEX_MAGIC);
        out.extend_from_slice(&self.pack_digest);
        out.push(match self.profile {
            IndexProfile::Minimal => 0,
            IndexProfile::Default => 1,
            IndexProfile::Full => 2,
        });
        let flags = u8::from(self.complete) | (u8::from(pack_object_shas.is_some()) << 1);
        out.push(flags);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
        Ok(out)
    }

    /// Decode a compact [`IndexWeb`] blob written by [`Self::encode_compact`], verifying that its
    /// stamped `pack_digest` matches `expected_pack_digest` before decompressing or trusting any
    /// row, and enforcing `limits`.
    ///
    /// Pass the same `pack_object_shas` slice used during encoding (e.g. `Some(&reader.list_objects())`
    /// for an in-pack index, or `None` for a standalone index).
    pub fn decode_compact(
        data: &[u8],
        expected_pack_digest: &[u8; 32],
        pack_object_shas: Option<&[[u8; 32]]>,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        if data.len() < 46 {
            return Err(PackError::Truncated);
        }
        if &data[0..8] != COMPACT_INDEX_MAGIC {
            return Err(PackError::BadMagic);
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&data[8..40]);
        if digest != *expected_pack_digest {
            return Err(PackError::IndexDigestMismatch {
                expected: *expected_pack_digest,
                actual: digest,
            });
        }
        let profile = match data[40] {
            0 => IndexProfile::Minimal,
            1 => IndexProfile::Default,
            2 => IndexProfile::Full,
            other => {
                return Err(PackError::CorruptData(format!(
                    "invalid compact index profile tag {other}"
                )));
            }
        };
        let flags = data[41];
        if (flags & !0x03) != 0 {
            return Err(PackError::CorruptData(format!(
                "invalid compact index flags {flags}"
            )));
        }
        let complete = (flags & 1) != 0;
        let uses_pack_shas = (flags & 2) != 0;
        if uses_pack_shas != pack_object_shas.is_some() {
            return Err(PackError::CorruptData(if uses_pack_shas {
                "in-pack compact index requires pack object table".into()
            } else {
                "standalone compact index must not be decoded with pack object table".into()
            }));
        }
        let raw_len = u32::from_le_bytes([data[42], data[43], data[44], data[45]]) as usize;
        if raw_len > limits.max_table_len {
            return Err(PackError::AllocationLimitExceeded("compact index raw_len"));
        }

        // Charge EVERY allocation in `decode_compact` (decompressed payload, row Vecs, cloned
        // dictionary strings, byte planes, and chunk-delta Vecs) against `limits.max_total_alloc`.
        let mut budget = AllocBudget::new(limits.max_total_alloc);
        budget.charge(raw_len, "compact index payload")?;

        let decoder = zstd::stream::read::Decoder::new(Cursor::new(&data[46..]))
            .map_err(|e| PackError::CodecFailed(format!("index_web zstd init: {e}")))?;
        let mut payload = Vec::with_capacity(raw_len.min(1 << 20));
        decoder
            .take((raw_len as u64).saturating_add(1))
            .read_to_end(&mut payload)
            .map_err(|e| PackError::CodecFailed(format!("index_web zstd decode: {e}")))?;
        if payload.len() != raw_len {
            return Err(PackError::CorruptData(format!(
                "compact index decoded length mismatch: {} != {raw_len}",
                payload.len()
            )));
        }

        fn read_str_charged(
            r: &mut CursorReader<'_>,
            max_len: usize,
            what: &'static str,
            budget: &mut AllocBudget,
        ) -> Result<String, PackError> {
            let s = r.read_len_prefixed_str_slice(max_len, what)?;
            budget.charge(s.len(), what)?;
            Ok(s.to_owned())
        }

        fn read_bytes_charged(
            r: &mut CursorReader<'_>,
            max_len: usize,
            what: &'static str,
            budget: &mut AllocBudget,
        ) -> Result<Vec<u8>, PackError> {
            let b = r.read_len_prefixed_bytes(max_len, what)?;
            budget.charge(b.len(), what)?;
            Ok(b.to_vec())
        }

        fn get_str_charged(
            str_dict: &[String],
            idx: u32,
            what: &'static str,
            budget: &mut AllocBudget,
        ) -> Result<String, PackError> {
            let s = str_dict
                .get(idx as usize)
                .ok_or(PackError::OutOfRangeOrdinal("compact index str_idx"))?;
            budget.charge(s.len(), what)?;
            Ok(s.clone())
        }

        fn get_doc_charged(
            documents: &[DocumentIndexRow],
            extra_docs: &[String],
            idx: u32,
            what: &'static str,
            budget: &mut AllocBudget,
        ) -> Result<String, PackError> {
            let i = idx as usize;
            let s = if i < documents.len() {
                documents[i].doc_id.as_str()
            } else {
                extra_docs
                    .get(i - documents.len())
                    .map(String::as_str)
                    .ok_or(PackError::OutOfRangeOrdinal("compact index doc_idx"))?
            };
            budget.charge(s.len(), what)?;
            Ok(s.to_owned())
        }

        let base_shas: &[[u8; 32]] = pack_object_shas.unwrap_or(&[]);
        let mut r = CursorReader::new(&payload);

        // 0. Skipped
        let n_skip = r.read_varint_u32()? as usize;
        budget.charge_vec::<SkippedObject>(n_skip, "compact index skipped")?;
        let mut skipped =
            checked_vec_capacity(n_skip, limits.max_objects, r.remaining(), 33, "skipped")?;
        for _ in 0..n_skip {
            let object_sha256 = r.read_array::<32>()?;
            let reason = read_str_charged(&mut r, 1024, "skipped reason", &mut budget)?;
            skipped.push(SkippedObject {
                object_sha256,
                reason,
            });
        }

        // 1. Extra SHAs + string dictionary
        let n_extra_shas = r.read_varint_u32()? as usize;
        budget.charge_vec::<[u8; 32]>(n_extra_shas, "compact index extra_shas")?;
        let mut extra_shas = checked_vec_capacity(
            n_extra_shas,
            limits.max_objects.saturating_add(limits.max_blocks),
            r.remaining(),
            32,
            "extra_shas",
        )?;
        for _ in 0..n_extra_shas {
            extra_shas.push(r.read_array::<32>()?);
        }
        let get_sha = |idx: u32| -> Result<[u8; 32], PackError> {
            let i = idx as usize;
            if i < base_shas.len() {
                Ok(base_shas[i])
            } else {
                extra_shas
                    .get(i - base_shas.len())
                    .copied()
                    .ok_or(PackError::OutOfRangeOrdinal("compact index sha_idx"))
            }
        };

        let n_strs = r.read_varint_u32()? as usize;
        budget.charge_vec::<String>(n_strs, "compact index str_dict")?;
        let mut str_dict =
            checked_vec_capacity(n_strs, limits.max_objects, r.remaining(), 1, "str_dict")?;
        for _ in 0..n_strs {
            str_dict.push(read_str_charged(
                &mut r,
                1024,
                "str_dict entry",
                &mut budget,
            )?);
        }

        // 2. Documents
        let n_docs = r.read_varint_u32()? as usize;
        budget.charge_vec::<DocumentIndexRow>(n_docs, "compact index documents")?;
        let mut documents =
            checked_vec_capacity(n_docs, limits.max_objects, r.remaining(), 8, "documents")?;
        for _ in 0..n_docs {
            let doc_id = read_str_charged(&mut r, 4096, "doc_id", &mut budget)?;
            let task = get_str_charged(&str_dict, r.read_varint_u32()?, "doc task", &mut budget)?;
            let slug = match r.read_u8()? {
                0 => {
                    let s = doc_id.get(task.len() + 1..).ok_or_else(|| {
                        PackError::CorruptData("canonical doc_id shorter than task".into())
                    })?;
                    budget.charge(s.len(), "doc slug")?;
                    s.to_string()
                }
                1 => read_str_charged(&mut r, 4096, "slug", &mut budget)?,
                _ => return Err(PackError::CorruptData("invalid doc slug flag".into())),
            };
            let kind = get_str_charged(&str_dict, r.read_varint_u32()?, "doc kind", &mut budget)?;
            let mime = get_str_charged(&str_dict, r.read_varint_u32()?, "doc mime", &mut budget)?;
            let head_version_uid = read_str_charged(&mut r, 512, "head_version_uid", &mut budget)?;
            let head_sha256 = get_sha(r.read_varint_u32()?)?;
            let head_size = r.read_varint_u64()?;
            let version_count = r.read_varint_u32()?;
            let cold = match r.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(PackError::CorruptData("invalid doc cold flag".into())),
            };
            let links_in = r.read_varint_u32()?;
            let links_out = r.read_varint_u32()?;
            let updated_rank = r.read_varint_u32()?;
            documents.push(DocumentIndexRow {
                pack_digest: digest,
                doc_id,
                task,
                slug,
                kind,
                mime,
                head_version_uid,
                head_sha256,
                head_size,
                version_count,
                cold,
                links_in,
                links_out,
                updated_rank,
            });
        }

        let n_extra_docs = r.read_varint_u32()? as usize;
        budget.charge_vec::<String>(n_extra_docs, "compact index extra_docs")?;
        let mut extra_docs = checked_vec_capacity(
            n_extra_docs,
            limits.max_objects,
            r.remaining(),
            1,
            "extra_docs",
        )?;
        for _ in 0..n_extra_docs {
            extra_docs.push(read_str_charged(&mut r, 4096, "extra_doc_id", &mut budget)?);
        }

        // 3. Versions
        let n_vers = r.read_varint_u32()? as usize;
        let max_vers = limits.max_objects.saturating_mul(4);
        budget.charge_vec::<VersionIndexRow>(n_vers, "compact index versions")?;
        let mut versions = checked_vec_capacity(n_vers, max_vers, r.remaining(), 6, "versions")?;
        let mut prev_vdoc = 0i64;
        for _ in 0..n_vers {
            let zz = r.read_varint_u32()?;
            let delta = ((zz >> 1) as i64) ^ -((zz & 1) as i64);
            prev_vdoc = prev_vdoc
                .checked_add(delta)
                .ok_or(PackError::OutOfRangeOrdinal("version doc_idx delta"))?;
            let didx = u32::try_from(prev_vdoc)
                .map_err(|_| PackError::OutOfRangeOrdinal("version doc_idx"))?;
            let doc_id =
                get_doc_charged(&documents, &extra_docs, didx, "version doc_id", &mut budget)?;
            let version_uid = read_str_charged(&mut r, 512, "version_uid", &mut budget)?;
            let parent_version_uid = match r.read_u8()? {
                0 => None,
                1 => Some(read_str_charged(
                    &mut r,
                    512,
                    "parent_version_uid",
                    &mut budget,
                )?),
                _ => return Err(PackError::CorruptData("invalid version parent flag".into())),
            };
            let sha256 = get_sha(r.read_varint_u32()?)?;
            let byte_size = r.read_varint_u64()?;
            let flags = r.read_u8()?;
            let superseded = (flags & 2) != 0;
            let cold = (flags & 1) != 0;
            let mime =
                get_str_charged(&str_dict, r.read_varint_u32()?, "version mime", &mut budget)?;
            let seq_rank = r.read_varint_u32()?;
            versions.push(VersionIndexRow {
                pack_digest: digest,
                doc_id,
                version_uid,
                parent_version_uid,
                sha256,
                byte_size,
                superseded,
                cold,
                mime,
                seq_rank,
            });
        }

        // 4. Composition
        let n_comp = r.read_varint_u32()? as usize;
        budget.charge_vec::<CompositionRow>(n_comp, "compact index composition")?;
        let mut composition =
            checked_vec_capacity(n_comp, limits.max_chunks, r.remaining(), 9, "composition")?;
        let mut prev_oidx = 0i64;
        let mut prev_cid = 0i64;
        let mut expected_seq = 0u32;
        let mut expected_off = 0u32;
        for i in 0..n_comp {
            let ozz = r.read_varint_u32()?;
            let od = ((ozz >> 1) as i64) ^ -((ozz & 1) as i64);
            if od != 0 || i == 0 {
                expected_seq = 0;
                expected_off = 0;
            }
            prev_oidx = prev_oidx
                .checked_add(od)
                .ok_or(PackError::OutOfRangeOrdinal("comp sha_idx delta"))?;
            let oidx = u32::try_from(prev_oidx)
                .map_err(|_| PackError::OutOfRangeOrdinal("comp sha_idx"))?;
            let object_sha256 = get_sha(oidx)?;

            let szz = r.read_varint_u32()?;
            let sd = ((szz >> 1) as i64) ^ -((szz & 1) as i64);
            let chunk_seq = u32::try_from((expected_seq as i64).wrapping_add(sd))
                .map_err(|_| PackError::OutOfRangeOrdinal("comp chunk_seq"))?;
            expected_seq = chunk_seq.saturating_add(1);

            let czz = r.read_varint_u32()?;
            let cd = ((czz >> 1) as i64) ^ -((czz & 1) as i64);
            prev_cid = prev_cid
                .checked_add(cd)
                .ok_or(PackError::OutOfRangeOrdinal("comp chunk_id delta"))?;
            let chunk_id = u32::try_from(prev_cid)
                .map_err(|_| PackError::OutOfRangeOrdinal("comp chunk_id"))?;

            let block_id = r.read_varint_u32()?;

            let offzz = r.read_varint_u32()?;
            let ofd = ((offzz >> 1) as i64) ^ -((offzz & 1) as i64);
            let byte_offset = u32::try_from((expected_off as i64).wrapping_add(ofd))
                .map_err(|_| PackError::OutOfRangeOrdinal("comp byte_offset"))?;
            let byte_len = r.read_varint_u32()?;
            expected_off = byte_offset.saturating_add(byte_len);

            let chunk_sha_prefix = r.read_array::<4>()?;
            composition.push(CompositionRow {
                pack_digest: digest,
                object_sha256,
                chunk_seq,
                chunk_id,
                block_id,
                byte_offset,
                byte_len,
                chunk_sha_prefix,
            });
        }

        // 5. Version changes
        let n_vc = r.read_varint_u32()? as usize;
        budget.charge_vec::<VersionChangeRow>(n_vc, "compact index version_changes")?;
        let mut version_changes =
            checked_vec_capacity(n_vc, max_vers, r.remaining(), 4, "version_changes")?;
        for _ in 0..n_vc {
            let doc_id = get_doc_charged(
                &documents,
                &extra_docs,
                r.read_varint_u32()?,
                "vc doc_id",
                &mut budget,
            )?;
            let version_uid = read_str_charged(&mut r, 512, "vc version_uid", &mut budget)?;
            let parent_version_uid = match r.read_u8()? {
                0 => None,
                1 => Some(read_str_charged(
                    &mut r,
                    512,
                    "vc parent_version_uid",
                    &mut budget,
                )?),
                _ => return Err(PackError::CorruptData("invalid vc parent flag".into())),
            };
            let na = r.read_varint_u32()? as usize;
            budget.charge_vec::<u32>(na, "compact index vc added")?;
            let mut added_chunk_ids =
                checked_vec_capacity(na, limits.max_chunks, r.remaining(), 1, "vc added")?;
            let mut prev = 0u32;
            for _ in 0..na {
                prev = prev
                    .checked_add(r.read_varint_u32()?)
                    .ok_or(PackError::OutOfRangeOrdinal("vc added chunk_id"))?;
                added_chunk_ids.push(prev);
            }
            let nr = r.read_varint_u32()? as usize;
            budget.charge_vec::<u32>(nr, "compact index vc removed")?;
            let mut removed_chunk_ids =
                checked_vec_capacity(nr, limits.max_chunks, r.remaining(), 1, "vc removed")?;
            prev = 0;
            for _ in 0..nr {
                prev = prev
                    .checked_add(r.read_varint_u32()?)
                    .ok_or(PackError::OutOfRangeOrdinal("vc removed chunk_id"))?;
                removed_chunk_ids.push(prev);
            }
            version_changes.push(VersionChangeRow {
                pack_digest: digest,
                doc_id,
                version_uid,
                parent_version_uid,
                added_chunk_ids,
                removed_chunk_ids,
            });
        }

        // 6. Blocks
        let n_blk = r.read_varint_u32()? as usize;
        budget.charge_vec::<BlockIndexRow>(n_blk, "compact index blocks")?;
        let mut blocks =
            checked_vec_capacity(n_blk, limits.max_blocks, r.remaining(), 6, "blocks")?;
        for _ in 0..n_blk {
            let block_id = r.read_varint_u32()?;
            let method =
                get_str_charged(&str_dict, r.read_varint_u32()?, "block method", &mut budget)?;
            let raw_len = r.read_varint_u32()?;
            let comp_len = r.read_varint_u32()?;
            let sha256 = get_sha(r.read_varint_u32()?)?;
            let chunk_count = r.read_varint_u32()?;
            blocks.push(BlockIndexRow {
                pack_digest: digest,
                block_id,
                method,
                raw_len,
                comp_len,
                sha256,
                chunk_count,
            });
        }

        // 7. Refs
        let n_refs = r.read_varint_u32()? as usize;
        budget.charge_vec::<StampedRefRow>(n_refs, "compact index refs")?;
        let mut refs = checked_vec_capacity(n_refs, limits.max_chunks, r.remaining(), 3, "refs")?;
        let mut prev_from = 0i64;
        for _ in 0..n_refs {
            let fzz = r.read_varint_u32()?;
            let fd = ((fzz >> 1) as i64) ^ -((fzz & 1) as i64);
            prev_from = prev_from
                .checked_add(fd)
                .ok_or(PackError::OutOfRangeOrdinal("ref from_idx delta"))?;
            let fi = u32::try_from(prev_from)
                .map_err(|_| PackError::OutOfRangeOrdinal("ref from_idx"))?;
            let from_id = get_doc_charged(&documents, &extra_docs, fi, "ref from_id", &mut budget)?;
            let to_id = get_doc_charged(
                &documents,
                &extra_docs,
                r.read_varint_u32()?,
                "ref to_id",
                &mut budget,
            )?;
            let kind = get_str_charged(&str_dict, r.read_varint_u32()?, "ref kind", &mut budget)?;
            refs.push(StampedRefRow {
                pack_digest: digest,
                from_id,
                to_id,
                kind,
            });
        }

        // 8. Identifiers
        let n_ids = r.read_varint_u32()? as usize;
        budget.charge_vec::<IdentifierRow>(n_ids, "compact index identifiers")?;
        let mut identifiers = checked_vec_capacity(n_ids, 64, r.remaining(), 4, "identifiers")?;
        for _ in 0..n_ids {
            let kind = read_str_charged(&mut r, 64, "identifier kind", &mut budget)?;
            let width = r.read_u8()?;
            let entries = read_bytes_charged(
                &mut r,
                limits.max_table_len,
                "identifier entries",
                &mut budget,
            )?;
            let mask_width = r.read_u8()?;
            let block_masks = read_bytes_charged(
                &mut r,
                limits.max_table_len,
                "identifier block_masks",
                &mut budget,
            )?;
            identifiers.push(IdentifierRow {
                kind,
                width,
                entries,
                block_masks,
                mask_width,
            });
        }

        // 9. Ident refs
        let n_ir = r.read_varint_u32()? as usize;
        budget.charge_vec::<IdentOccurrenceRow>(n_ir, "compact index ident_refs")?;
        let mut ident_refs =
            checked_vec_capacity(n_ir, limits.max_chunks, r.remaining(), 5, "ident_refs")?;
        for _ in 0..n_ir {
            let kind = get_str_charged(
                &str_dict,
                r.read_varint_u32()?,
                "ident_ref kind",
                &mut budget,
            )?;
            let value_hex = read_str_charged(&mut r, 128, "ident_ref value_hex", &mut budget)?;
            let object_sha256 = get_sha(r.read_varint_u32()?)?;
            let doc_id = get_doc_charged(
                &documents,
                &extra_docs,
                r.read_varint_u32()?,
                "ident_ref doc_id",
                &mut budget,
            )?;
            let version_uid = read_str_charged(&mut r, 512, "ident_ref version_uid", &mut budget)?;
            ident_refs.push(IdentOccurrenceRow {
                pack_digest: digest,
                kind,
                value_hex,
                object_sha256,
                doc_id,
                version_uid,
            });
        }

        // 10. Search index
        let n_si = r.read_varint_u32()? as usize;
        budget.charge_vec::<SearchIndexRow>(n_si, "compact index search_index")?;
        let mut search_index = checked_vec_capacity(
            n_si,
            limits.max_blocks.saturating_mul(2),
            r.remaining(),
            8,
            "search_index",
        )?;
        for _ in 0..n_si {
            let scope = read_str_charged(&mut r, 64, "search_index scope", &mut budget)?;
            let group_id = r.read_varint_u32()?;
            let tok_buckets = r.read_varint_u32()?;
            let bg_buckets = r.read_varint_u32()?;
            let q_buckets = r.read_varint_u32()?;
            let q = r.read_u8()?;
            let win = r.read_u8()?;
            let tok_plane = read_bytes_charged(
                &mut r,
                limits.max_table_len,
                "search_index tok_plane",
                &mut budget,
            )?;
            let bg_plane = read_bytes_charged(
                &mut r,
                limits.max_table_len,
                "search_index bg_plane",
                &mut budget,
            )?;
            let q_plane = read_bytes_charged(
                &mut r,
                limits.max_table_len,
                "search_index q_plane",
                &mut budget,
            )?;
            search_index.push(SearchIndexRow {
                scope,
                group_id,
                tok_buckets,
                bg_buckets,
                q_buckets,
                q,
                win,
                tok_plane,
                bg_plane,
                q_plane,
            });
        }

        if r.remaining() != 0 {
            return Err(PackError::CorruptData(
                "trailing bytes in compact index payload".into(),
            ));
        }

        Ok(Self {
            pack_digest: digest,
            profile,
            complete,
            skipped,
            documents,
            versions,
            composition,
            version_changes,
            blocks,
            refs,
            identifiers,
            ident_refs,
            search_index,
        })
    }
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn is_uuid_at(data: &[u8], i: usize) -> bool {
    if i + 36 > data.len() {
        return false;
    }
    if i + 36 < data.len() && is_lower_hex(data[i + 36]) {
        return false;
    }
    let s = &data[i..i + 36];
    if s[8] != b'-' || s[13] != b'-' || s[18] != b'-' || s[23] != b'-' {
        return false;
    }
    for (idx, &b) in s.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            continue;
        }
        if !is_lower_hex(b) {
            return false;
        }
    }
    true
}

fn scan_ident_occurrences(
    pack_digest: [u8; 32],
    object_sha256: [u8; 32],
    doc_id: &str,
    version_uid: &str,
    data: &[u8],
    out: &mut Vec<IdentOccurrenceRow>,
) {
    let mut i = 0usize;
    let n = data.len();
    while i < n {
        if is_lower_hex(data[i]) && (i == 0 || !is_lower_hex(data[i - 1])) {
            if i + 64 <= n
                && data[i..i + 64].iter().all(|&b| is_lower_hex(b))
                && (i + 64 == n || !is_lower_hex(data[i + 64]))
                && let Ok(val) = std::str::from_utf8(&data[i..i + 64])
            {
                out.push(IdentOccurrenceRow {
                    pack_digest,
                    kind: "sha256".to_string(),
                    value_hex: val.to_string(),
                    object_sha256,
                    doc_id: doc_id.to_string(),
                    version_uid: version_uid.to_string(),
                });
                i += 64;
                continue;
            }
            if i + 40 <= n
                && data[i..i + 40].iter().all(|&b| is_lower_hex(b))
                && (i + 40 == n || !is_lower_hex(data[i + 40]))
                && let Ok(val) = std::str::from_utf8(&data[i..i + 40])
            {
                out.push(IdentOccurrenceRow {
                    pack_digest,
                    kind: "sha1".to_string(),
                    value_hex: val.to_string(),
                    object_sha256,
                    doc_id: doc_id.to_string(),
                    version_uid: version_uid.to_string(),
                });
                i += 40;
                continue;
            }
            if is_uuid_at(data, i)
                && let Ok(val) = std::str::from_utf8(&data[i..i + 36])
            {
                out.push(IdentOccurrenceRow {
                    pack_digest,
                    kind: "uuid".to_string(),
                    value_hex: val.to_string(),
                    object_sha256,
                    doc_id: doc_id.to_string(),
                    version_uid: version_uid.to_string(),
                });
                i += 36;
                continue;
            }
        }
        i += 1;
    }
}
