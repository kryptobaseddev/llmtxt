//! Rebuildable, pack-digest-stamped SQL-row Index Web (`T875` / `T876`).
//!
//! Pure functions over [`PackTables`] and host-supplied [`RefEdgeRow`]s with zero I/O and
//! zero Markdown parsing. Every index table carries the deterministic `pack_digest` it covers
//! and can be dropped and rebuilt identically from the pack.
//!
//! Supports three index profiles:
//! - [`IndexProfile::Minimal`]: omits `composition` (rebuilt on demand from pack object recipes).
//! - [`IndexProfile::Default`]: indexes HEAD (latest) versions in `composition` and `ident_refs`,
//!   plus a compact `version_changes` delta table for version-to-version chunk diffs (keeping the
//!   compact index web under 15% of pack size while preserving lookup, entry, outline, and backlinks).
//! - [`IndexProfile::Full`]: indexes every historical version in `composition` and `ident_refs`.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{
    Limits, PackError, encode_len_prefixed, encode_varint_u32, encode_varint_u64, sha256_bytes,
};
use crate::pack::ids::IdentifierRow;
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::{Source, StageRegistry};
use crate::pack::tables::PackTables;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;

/// Compute the canonical 32-byte digest of a [`PackTables`] snapshot.
///
/// Covers every block's `(id, method, raw_len, sha256)` plus the deterministic `tables_blob`.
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
    let blob = tables.encode_tables_blob();
    h.update((blob.len() as u64).to_le_bytes());
    h.update(&blob);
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
    /// Index latest (HEAD) versions in `composition` and `ident_refs` plus compact
    /// `version_changes` chunk deltas (default: compact index < 15% of pack size).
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

        for obj in &tables.objects {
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
                            let dec = reader.get_decoded_chunk_bounded(cid, limits)?;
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
                match reader.get(&obj.sha256, source) {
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
        }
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

    /// Encode each table as sorted, delta-coded, zstd-compressed compact postings inside the pack
    /// (storing `pack_digest` once in the header instead of repeating 32 B per row) and report
    /// exact compressed bytes per table!
    pub fn compact_table_byte_sizes(&self) -> IndexTableSizes {
        let zstd_len = |raw: &[u8]| -> usize {
            if raw.is_empty() {
                0
            } else {
                zstd::encode_all(Cursor::new(raw), 19)
                    .map(|v| v.len())
                    .unwrap_or(raw.len())
            }
        };

        // 1. documents (dict-coded task/mime, delta-coded doc slugs, no repeated pack_digest!)
        let mut buf_docs = Vec::new();
        let mut doc_id_to_idx: HashMap<&str, u32> = HashMap::with_capacity(self.documents.len());
        let mut sha_to_idx: HashMap<[u8; 32], u32> = HashMap::with_capacity(self.versions.len());
        let mut mime_dict: BTreeMap<&str, u32> = BTreeMap::new();
        for d in &self.documents {
            mime_dict.entry(d.mime.as_str()).or_insert(0);
        }
        for (i, (_, slot)) in mime_dict.iter_mut().enumerate() {
            *slot = i as u32;
        }
        encode_varint_u32(self.documents.len() as u32, &mut buf_docs);
        for (i, d) in self.documents.iter().enumerate() {
            doc_id_to_idx.insert(d.doc_id.as_str(), i as u32);
            encode_len_prefixed(d.doc_id.as_bytes(), &mut buf_docs);
            encode_len_prefixed(d.head_version_uid.as_bytes(), &mut buf_docs);
            encode_varint_u32(mime_dict[d.mime.as_str()], &mut buf_docs);
            encode_varint_u64(d.head_size, &mut buf_docs);
            encode_varint_u32(d.version_count, &mut buf_docs);
            buf_docs.push(u8::from(d.cold));
            encode_varint_u32(d.links_in, &mut buf_docs);
            encode_varint_u32(d.links_out, &mut buf_docs);
            encode_varint_u32(d.updated_rank, &mut buf_docs);
        }
        let documents_bytes = zstd_len(&buf_docs);

        // 2. versions (doc_idx + delta-coded seq_rank + compact flags; SHA references pack object table)
        let mut buf_vers = Vec::new();
        encode_varint_u32(self.versions.len() as u32, &mut buf_vers);
        let mut prev_doc = 0u32;
        for (i, v) in self.versions.iter().enumerate() {
            sha_to_idx.entry(v.sha256).or_insert(i as u32);
            let didx = doc_id_to_idx.get(v.doc_id.as_str()).copied().unwrap_or(0);
            let d = didx.wrapping_sub(prev_doc);
            encode_varint_u32(d, &mut buf_vers);
            prev_doc = didx;
            encode_len_prefixed(v.version_uid.as_bytes(), &mut buf_vers);
            encode_varint_u64(v.byte_size, &mut buf_vers);
            buf_vers.push((u8::from(v.superseded) << 1) | u8::from(v.cold));
            encode_varint_u32(v.seq_rank, &mut buf_vers);
        }
        let versions_bytes = zstd_len(&buf_vers);

        // 3. composition (grouped by object_idx, delta-coded chunk_id + byte_len + 4B sha prefix)
        let mut buf_comp = Vec::new();
        encode_varint_u32(self.composition.len() as u32, &mut buf_comp);
        let mut prev_cid = 0i64;
        for c in &self.composition {
            let oidx = sha_to_idx.get(&c.object_sha256).copied().unwrap_or(0);
            encode_varint_u32(oidx, &mut buf_comp);
            let delta = (c.chunk_id as i64) - prev_cid;
            let zz = ((delta << 1) ^ (delta >> 63)) as u32;
            encode_varint_u32(zz, &mut buf_comp);
            prev_cid = c.chunk_id as i64;
            encode_varint_u32(c.block_id, &mut buf_comp);
            encode_varint_u32(c.byte_len, &mut buf_comp);
            buf_comp.extend_from_slice(&c.chunk_sha_prefix);
        }
        let composition_bytes = zstd_len(&buf_comp);

        // 4. version_changes (sorted delta-coded added/removed chunk IDs per version!)
        let mut buf_vc = Vec::new();
        encode_varint_u32(self.version_changes.len() as u32, &mut buf_vc);
        for vc in &self.version_changes {
            let didx = doc_id_to_idx.get(vc.doc_id.as_str()).copied().unwrap_or(0);
            encode_varint_u32(didx, &mut buf_vc);
            encode_len_prefixed(vc.version_uid.as_bytes(), &mut buf_vc);
            encode_varint_u32(vc.added_chunk_ids.len() as u32, &mut buf_vc);
            let mut prev = 0u32;
            for &cid in &vc.added_chunk_ids {
                encode_varint_u32(cid.saturating_sub(prev), &mut buf_vc);
                prev = cid;
            }
            encode_varint_u32(vc.removed_chunk_ids.len() as u32, &mut buf_vc);
            prev = 0;
            for &cid in &vc.removed_chunk_ids {
                encode_varint_u32(cid.saturating_sub(prev), &mut buf_vc);
                prev = cid;
            }
        }
        let version_changes_bytes = zstd_len(&buf_vc);

        // 5. blocks
        let mut buf_blk = Vec::new();
        for b in &self.blocks {
            encode_varint_u32(b.block_id, &mut buf_blk);
            encode_varint_u32(b.raw_len, &mut buf_blk);
            encode_varint_u32(b.comp_len, &mut buf_blk);
            encode_varint_u32(b.chunk_count, &mut buf_blk);
            buf_blk.extend_from_slice(&b.sha256);
        }
        let blocks_bytes = zstd_len(&buf_blk);

        // 6. refs (sorted delta-coded adjacency postings by doc_idx + kind_idx)
        let mut buf_refs = Vec::new();
        let mut rkind_dict: BTreeMap<&str, u32> = BTreeMap::new();
        for r in &self.refs {
            rkind_dict.entry(r.kind.as_str()).or_insert(0);
        }
        for (i, (_, slot)) in rkind_dict.iter_mut().enumerate() {
            *slot = i as u32;
        }
        encode_varint_u32(self.refs.len() as u32, &mut buf_refs);
        let mut prev_from = 0u32;
        for r in &self.refs {
            let fi = doc_id_to_idx.get(r.from_id.as_str()).copied().unwrap_or(0);
            let ti = doc_id_to_idx.get(r.to_id.as_str()).copied().unwrap_or(0);
            encode_varint_u32(fi.wrapping_sub(prev_from), &mut buf_refs);
            prev_from = fi;
            encode_varint_u32(ti, &mut buf_refs);
            encode_varint_u32(rkind_dict[r.kind.as_str()], &mut buf_refs);
        }
        let refs_bytes = zstd_len(&buf_refs);

        // 7. identifiers
        let mut buf_ids = Vec::new();
        for idr in &self.identifiers {
            encode_len_prefixed(idr.kind.as_bytes(), &mut buf_ids);
            buf_ids.push(idr.width);
            encode_len_prefixed(&idr.entries, &mut buf_ids);
            buf_ids.push(idr.mask_width);
            encode_len_prefixed(&idr.block_masks, &mut buf_ids);
        }
        let identifiers_bytes = zstd_len(&buf_ids);

        // 8. ident_refs (sorted postings: unique value -> delta-coded doc_idx list!)
        let mut postings: BTreeMap<(&str, &str), Vec<u32>> = BTreeMap::new();
        for ir in &self.ident_refs {
            let didx = doc_id_to_idx.get(ir.doc_id.as_str()).copied().unwrap_or(0);
            postings
                .entry((ir.kind.as_str(), ir.value_hex.as_str()))
                .or_default()
                .push(didx);
        }
        let mut buf_ir = Vec::new();
        encode_varint_u32(postings.len() as u32, &mut buf_ir);
        for ((k, val), mut docs) in postings {
            docs.sort_unstable();
            docs.dedup();
            encode_len_prefixed(k.as_bytes(), &mut buf_ir);
            encode_len_prefixed(val.as_bytes(), &mut buf_ir);
            encode_varint_u32(docs.len() as u32, &mut buf_ir);
            let mut prev = 0u32;
            for d in docs {
                encode_varint_u32(d.saturating_sub(prev), &mut buf_ir);
                prev = d;
            }
        }
        let ident_refs_bytes = zstd_len(&buf_ir);

        // 9. search_index
        let mut buf_si = Vec::new();
        for s in &self.search_index {
            encode_len_prefixed(s.scope.as_bytes(), &mut buf_si);
            encode_varint_u32(s.group_id, &mut buf_si);
            encode_len_prefixed(&s.tok_plane, &mut buf_si);
            encode_len_prefixed(&s.bg_plane, &mut buf_si);
            encode_len_prefixed(&s.q_plane, &mut buf_si);
        }
        let search_index_bytes = zstd_len(&buf_si);

        // Header stores pack_digest(32) + profile(1) + complete(1) ONCE!
        let header_bytes = 34;
        let total_bytes = header_bytes
            + documents_bytes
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
