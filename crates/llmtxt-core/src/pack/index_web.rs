//! Rebuildable, pack-digest-stamped SQL-row Index Web (`T875` / `T876`).
//!
//! Pure functions over [`PackTables`] and host-supplied [`RefEdgeRow`]s with zero I/O and
//! zero Markdown parsing. Every index table carries the deterministic `pack_digest` it covers
//! and can be dropped and rebuilt identically from the pack.

use crate::pack::chunk::ChunkRef;
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{Limits, PackError, sha256_bytes};
use crate::pack::ids::IdentifierRow;
use crate::pack::manifest::{ManifestRow, RefEdgeRow, SearchIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::{Source, StageRegistry};
use crate::pack::tables::PackTables;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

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

/// One object-to-chunk composition row (`composition` SQL table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionRow {
    pub pack_digest: [u8; 32],
    pub object_sha256: [u8; 32],
    pub chunk_seq: u32,
    pub chunk_id: u32,
    pub block_id: u32,
    /// Byte offset of this chunk within the reconstructed object.
    pub offset: u32,
    /// Uncompressed byte length of this chunk.
    pub byte_len: u32,
    /// First 4 bytes (8 lowercase hex chars) of the chunk's uncompressed SHA-256.
    pub chunk_sha_prefix: [u8; 4],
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

/// Byte-size breakdown of every table in an [`IndexWeb`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexTableSizes {
    pub documents_bytes: usize,
    pub versions_bytes: usize,
    pub composition_bytes: usize,
    pub blocks_bytes: usize,
    pub refs_bytes: usize,
    pub identifiers_bytes: usize,
    pub ident_refs_bytes: usize,
    pub search_index_bytes: usize,
    pub total_bytes: usize,
}

/// Complete, rebuildable, pack-digest-stamped Index Web over an LTXP v2 pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexWeb {
    pub pack_digest: [u8; 32],
    pub documents: Vec<DocumentIndexRow>,
    pub versions: Vec<VersionIndexRow>,
    pub composition: Vec<CompositionRow>,
    pub blocks: Vec<BlockIndexRow>,
    pub refs: Vec<StampedRefRow>,
    pub identifiers: Vec<IdentifierRow>,
    pub ident_refs: Vec<IdentOccurrenceRow>,
    pub search_index: Vec<SearchIndexRow>,
}

impl IndexWeb {
    /// Pure function: rebuild every index web table deterministically from `tables` and
    /// host-supplied `host_refs` (never parses Markdown, performs zero I/O).
    pub fn rebuild(
        tables: &PackTables,
        host_refs: &[RefEdgeRow],
        source: Option<&dyn Source>,
        limits: &Limits,
    ) -> Result<Self, PackError> {
        let digest = pack_digest(tables);

        // Merge host-supplied refs with any refs already stored in `tables.ref_graph`
        let mut refs: Vec<StampedRefRow> =
            Vec::with_capacity(host_refs.len() + tables.ref_graph.len());
        for e in host_refs.iter().chain(tables.ref_graph.iter()) {
            refs.push(StampedRefRow {
                pack_digest: digest,
                from_id: e.from_id.clone(),
                to_id: e.to_id.clone(),
                kind: e.kind.clone(),
            });
        }
        refs.sort();
        refs.dedup();

        // Count global in/out links per id (unfiltered baseline; atlas calls recompute per allowed_ids!)
        let mut out_counts: HashMap<&str, u32> = HashMap::new();
        let mut in_counts: HashMap<&str, u32> = HashMap::new();
        for r in &refs {
            *out_counts.entry(r.from_id.as_str()).or_insert(0) += 1;
            *in_counts.entry(r.to_id.as_str()).or_insert(0) += 1;
        }

        // Build `versions` and `documents` from `tables.manifest` (falling back to synthetic rows
        // for unmanifested standalone objects so every object in the pack is addressable).
        let mut families: BTreeMap<(String, String), Vec<&ManifestRow>> = BTreeMap::new();
        let mut manifested_shas: HashSet<[u8; 32]> = HashSet::new();
        for m in &tables.manifest {
            manifested_shas.insert(m.sha256);
            families
                .entry((m.task.clone(), m.slug.clone()))
                .or_default()
                .push(m);
        }

        let mut documents: Vec<DocumentIndexRow> = Vec::new();
        let mut versions: Vec<VersionIndexRow> = Vec::new();
        let mut sha_to_doc_ver: HashMap<[u8; 32], (String, String)> = HashMap::new();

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

            // Compute chain depth (0 = root, higher = newer) deterministically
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
                    mime: r.mime.clone(),
                    seq_rank,
                });
                sha_to_doc_ver
                    .entry(r.sha256)
                    .or_insert_with(|| (doc_id.clone(), r.version_uid.clone()));
            }

            // Pick canonical head (non-superseded with highest seq_rank, tie-break version_uid DESC)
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

            let head_rank = depth_map
                .get(head.version_uid.as_str())
                .copied()
                .unwrap_or(0);
            documents.push(DocumentIndexRow {
                pack_digest: digest,
                doc_id: doc_id.clone(),
                task: task.clone(),
                slug: slug.clone(),
                kind: head.mime.clone(),
                mime: head.mime.clone(),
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
                method: b.method.clone(),
                raw_len: b.raw_len,
                comp_len: b.data.len() as u32,
                sha256: b.sha256,
                chunk_count: chunks_per_block[i],
            })
            .collect();

        // Build `composition` and `ident_refs` using PackReader (each unique chunk decoded ONCE!)
        let mut reader = PackReader::from_tables_with(
            tables.clone(),
            CodecRegistry::default(),
            StageRegistry::default(),
            *limits,
        )?;
        let mut chunk_sha4: HashMap<u32, [u8; 4]> = HashMap::new();
        let mut composition: Vec<CompositionRow> = Vec::new();
        let mut ident_refs: Vec<IdentOccurrenceRow> = Vec::new();

        for obj in &tables.objects {
            if let Some(slice) = obj.slice_chunks.first() {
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
                            let full = sha256_bytes(dec);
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
                            offset: obj_off,
                            byte_len: blen,
                            chunk_sha_prefix: prefix,
                        });
                        obj_off = obj_off.saturating_add(blen);
                    }
                }
            }

            // Scan object bytes for typed identifiers (sha256, sha1, uuid) — zero Markdown parsing!
            if let Ok(bytes) = reader.get(&obj.sha256, source) {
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
        }
        ident_refs.sort();
        ident_refs.dedup();

        // Rebuild or reuse identifiers & search_index rows cleanly
        let identifiers = if !tables.identifiers.is_empty() {
            tables.identifiers.clone()
        } else {
            reader.rebuild_identifier_index(source)?
        };
        let search_index = tables.search_index.clone();

        Ok(Self {
            pack_digest: digest,
            documents,
            versions,
            composition,
            blocks,
            refs,
            identifiers,
            ident_refs,
            search_index,
        })
    }

    /// Estimate exact serialized payload byte size per index table (for benchmark reporting).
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
            + blocks_bytes
            + refs_bytes
            + identifiers_bytes
            + ident_refs_bytes
            + search_index_bytes;
        IndexTableSizes {
            documents_bytes,
            versions_bytes,
            composition_bytes,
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
