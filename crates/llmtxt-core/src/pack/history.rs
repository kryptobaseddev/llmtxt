//! Two-tier head-first + family-history layout planner and pure `repack` consolidation (T868).
//!
//! Layout guarantees:
//! 1. **Head-first block tier**: Every chunk referenced by a current HEAD version of any
//!    document family `(task, slug)` (and every unmanifested standalone object) is placed
//!    in Tier 0 blocks (`0..H`) before any history-only chunks. Reading a document's current
//!    version therefore decodes `O(ceil(doc_size / block_target_bytes))` blocks — strictly
//!    bounded and independent of history length.
//! 2. **Family-grouped history tier**: Chunks appearing only in superseded historical versions
//!    are grouped strictly by document family `(task, slug)` in newest-to-oldest parent-chain
//!    order inside Tier 1 blocks (`H..B`), maximizing LZ match locality across consecutive saves.
//!
//!    With [`PackLayout::Families`] there is no head tier: the versions of a document, its
//!    newest included, lie together. That is smaller, and the newest version may share its
//!    block with old ones.
//! 3. **Pure `repack`**: Consolidation is a pure function `(PackTables, &[LooseObject]) -> PackTables`.

use crate::pack::builder::{PackBuilder, PackLayout, PackOptions, PackStats};
use crate::pack::chunk::{DocKind, order_by_similarity, simhash64};
use crate::pack::codec::CodecRegistry;
use crate::pack::error::{AllocBudget, Limits, PackError, SharedStr};
use crate::pack::manifest::{ManifestAlias, ManifestRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::{Source, StageRegistry};
use crate::pack::tables::PackTables;
use std::collections::{BTreeMap, HashMap, HashSet};

/// A loose object plus optional logical manifest aliases supplied to [`repack`].
#[derive(Debug, Clone)]
pub struct LooseObject {
    /// Raw body bytes.
    pub bytes: Vec<u8>,
    /// Zero or more logical manifest aliases naming this body.
    pub aliases: Vec<ManifestAlias>,
}

/// Deterministic layout plan separating HEAD objects from family-grouped history objects.
pub(crate) struct HistoryLayoutPlan {
    /// Order in which packed objects are interned into chunks:
    /// `chunk_order[..head_count]` are HEAD/standalone objects (Tier 0),
    /// `chunk_order[head_count..]` are history-only objects grouped by `(task, slug)` newest-to-oldest.
    pub chunk_order: Vec<usize>,
    /// Number of leading entries in `chunk_order` belonging to Tier 0 (HEAD/standalone).
    pub head_count: usize,
    /// Deterministic order of packed objects in `PackTables.objects` (families grouped in chain order
    /// so consecutive versions' chunk lists compress together in `tables_blob`).
    pub table_order: Vec<usize>,
}

/// Compute a deterministic, insertion-order-independent two-tier history layout.
pub(crate) fn plan_history_layout(
    shas: &[[u8; 32]],
    bodies: &[&[u8]],
    manifest: &[ManifestRow],
    layout: PackLayout,
) -> HistoryLayoutPlan {
    let n = shas.len();
    if n == 0 {
        return HistoryLayoutPlan {
            chunk_order: Vec::new(),
            head_count: 0,
            table_order: Vec::new(),
        };
    }

    let mut sha_to_idx: HashMap<[u8; 32], usize> = HashMap::with_capacity(n);
    for (i, &s) in shas.iter().enumerate() {
        sha_to_idx.insert(s, i);
    }

    if layout == PackLayout::Sequence {
        let mut rank = vec![usize::MAX; n];
        for (place, row) in manifest.iter().enumerate() {
            if let Some(&idx) = sha_to_idx.get(&row.sha256) {
                rank[idx] = rank[idx].min(place);
            }
        }
        let mut order: Vec<usize> = (0..n).collect();
        // Objects without a row first, as in the other layouts.
        order.sort_by_key(|&i| (rank[i] != usize::MAX, rank[i]));
        return HistoryLayoutPlan {
            chunk_order: order.clone(),
            head_count: n,
            table_order: order,
        };
    }

    // Group manifest entries by document family `(task, slug)`
    let mut families: BTreeMap<(&str, &str), Vec<&ManifestRow>> = BTreeMap::new();
    let mut manifested = vec![false; n];
    for row in manifest {
        if let Some(&idx) = sha_to_idx.get(&row.sha256) {
            manifested[idx] = true;
            families
                .entry((row.task.as_str(), row.slug.as_str()))
                .or_default()
                .push(row);
        }
    }

    // Without a head tier only standalone objects go first.
    let heads_first = layout == PackLayout::HeadsFirst;
    let mut is_head = vec![false; n];
    // Standalone (unmanifested) objects belong in the head tier.
    for (i, &m) in manifested.iter().enumerate() {
        if !m {
            is_head[i] = true;
        }
    }

    // For each document family, walk newest-to-oldest along parent pointers.
    // A version is a HEAD if no other version in the same family cites it as `parent_version_uid`.
    let mut family_chains: Vec<Vec<usize>> = Vec::with_capacity(families.len());
    for rows in families.values() {
        let mut parents_cited: HashSet<&str> = HashSet::with_capacity(rows.len());
        let mut by_ver: HashMap<&str, &ManifestRow> = HashMap::with_capacity(rows.len());
        for &r in rows {
            by_ver.insert(r.version_uid.as_str(), r);
            if let Some(ref p) = r.parent_version_uid {
                parents_cited.insert(p.as_str());
            }
        }

        let mut heads: Vec<&ManifestRow> = rows
            .iter()
            .copied()
            .filter(|r| !parents_cited.contains(r.version_uid.as_str()))
            .collect();
        // Deterministic ordering of tips (handles multi-head or cycle fallback)
        heads.sort_by(|a, b| {
            a.version_uid
                .cmp(&b.version_uid)
                .then_with(|| a.sha256.cmp(&b.sha256))
        });
        if heads.is_empty() {
            // Cycle fallback: pick lexicographically largest version_uid deterministically
            let mut all_sorted = rows.clone();
            all_sorted.sort_by(|a, b| {
                b.version_uid
                    .cmp(&a.version_uid)
                    .then_with(|| a.sha256.cmp(&b.sha256))
            });
            if let Some(&tip) = all_sorted.first() {
                heads.push(tip);
            }
        }

        let mut chain_indices: Vec<usize> = Vec::new();
        let mut visited_ver: HashSet<&str> = HashSet::new();
        for tip in &heads {
            if let Some(&oi) = sha_to_idx.get(&tip.sha256) {
                is_head[oi] |= heads_first;
            }
            let mut cur = Some(*tip);
            while let Some(node) = cur {
                if !visited_ver.insert(node.version_uid.as_str()) {
                    break;
                }
                if let Some(&oi) = sha_to_idx.get(&node.sha256) {
                    chain_indices.push(oi);
                }
                cur = node
                    .parent_version_uid
                    .as_deref()
                    .and_then(|p| by_ver.get(p).copied());
            }
        }
        // Append any disconnected versions in deterministic order
        let mut remaining: Vec<&ManifestRow> = rows
            .iter()
            .copied()
            .filter(|r| !visited_ver.contains(r.version_uid.as_str()))
            .collect();
        remaining.sort_by(|a, b| {
            b.version_uid
                .cmp(&a.version_uid)
                .then_with(|| a.sha256.cmp(&b.sha256))
        });
        for r in remaining {
            if let Some(&oi) = sha_to_idx.get(&r.sha256) {
                chain_indices.push(oi);
            }
        }
        family_chains.push(chain_indices);
    }

    // Tier 0: HEAD & standalone objects ordered by SimHash similarity
    let head_indices: Vec<usize> = (0..n).filter(|&i| is_head[i]).collect();
    let head_kinds: Vec<DocKind> = head_indices
        .iter()
        .map(|&i| DocKind::classify(bodies[i]))
        .collect();
    let head_sizes: Vec<usize> = head_indices.iter().map(|&i| bodies[i].len()).collect();
    let head_shs: Vec<u64> = head_indices.iter().map(|&i| simhash64(bodies[i])).collect();
    let head_shas: Vec<[u8; 32]> = head_indices.iter().map(|&i| shas[i]).collect();
    let head_rel_order = order_by_similarity(&head_kinds, &head_sizes, &head_shs, &head_shas);

    let mut chunk_order = Vec::with_capacity(n);
    let mut placed_chunk = vec![false; n];
    for rel in head_rel_order {
        let oi = head_indices[rel];
        if !placed_chunk[oi] {
            placed_chunk[oi] = true;
            chunk_order.push(oi);
        }
    }
    // The builder starts a new block after the head tier. Without one there is no such border.
    let head_count = if heads_first { chunk_order.len() } else { n };

    // Tier 1: History-only objects grouped strictly by document family in newest-to-oldest order
    for chain in &family_chains {
        for &oi in chain {
            if !placed_chunk[oi] {
                placed_chunk[oi] = true;
                chunk_order.push(oi);
            }
        }
    }
    for (oi, &done) in placed_chunk.iter().enumerate() {
        if !done {
            chunk_order.push(oi);
        }
    }

    // Object table order: keep family members contiguous newest-to-oldest for delta-friendly
    // `slice_chunks` compression in `tables_blob`, preceded by unmanifested objects (by SHA-256).
    let mut table_order = Vec::with_capacity(n);
    let mut placed_tbl = vec![false; n];
    for (oi, &m) in manifested.iter().enumerate() {
        if !m {
            placed_tbl[oi] = true;
            table_order.push(oi);
        }
    }
    for chain in &family_chains {
        for &oi in chain {
            if !placed_tbl[oi] {
                placed_tbl[oi] = true;
                table_order.push(oi);
            }
        }
    }
    for (oi, &done) in placed_tbl.iter().enumerate() {
        if !done {
            table_order.push(oi);
        }
    }

    HistoryLayoutPlan {
        chunk_order,
        head_count,
        table_order,
    }
}

/// Pure consolidation helper: streams `existing` through a bounded [`PackReader`] plus `loose`
/// objects into a configured [`PackBuilder`] without eagerly materializing all `ObjectRow`s.
fn repack_from_reader(
    reader: &mut PackReader,
    loose: &[LooseObject],
    options: PackOptions,
    codecs: CodecRegistry,
    source: Option<&dyn Source>,
) -> Result<PackBuilder, PackError> {
    let mut builder = PackBuilder::with_codecs(options, codecs);

    // Map external object ids so external references stay external if present
    let ext_by_obj: HashMap<u32, (SharedStr, Vec<u8>)> = reader
        .references
        .iter()
        .map(|r| (r.obj_id, (r.kind.clone(), r.locator.clone())))
        .collect();

    // The builder keeps every body anyway. Add them in ordinal order, so that the
    // new pack does not depend on how the old one was read.
    let mut bodies = vec![Vec::new(); reader.objects.len()];
    let limits = reader.limits;
    reader.scan_objects(
        &limits,
        &mut AllocBudget::new(limits.max_decode_bytes),
        |_, _| true,
        |reader, oid, row, budget| {
            bodies[oid] = reader.reconstruct_row_bounded(&row, source, &limits, budget)?;
            Ok(())
        },
    )?;
    let mut addresses = Vec::with_capacity(bodies.len());
    for (oid, bytes) in bodies.into_iter().enumerate() {
        addresses.push(if let Some((kind, loc)) = ext_by_obj.get(&(oid as u32)) {
            builder.add_external_object(kind.as_str(), loc.clone(), bytes)
        } else {
            builder.add_object(bytes)
        });
    }

    // In the order of the objects, which `PackLayout::Sequence` keeps. The rows of a pack with
    // short addresses get the full ones back.
    let mut rows: Vec<(Option<usize>, ManifestRow)> = reader
        .manifest
        .iter()
        .map(|row| (reader.sha_to_obj.get(&row.sha256).copied(), row.clone()))
        .collect();
    rows.sort_by_key(|(oid, _)| *oid);
    for (oid, mut row) in rows {
        if let Some(oid) = oid {
            row.sha256 = addresses[oid];
        }
        builder.add_manifest_row(row);
    }
    for edge in &reader.ref_graph {
        builder.add_ref_edge(edge.from_id.clone(), edge.to_id.clone(), edge.kind.as_str());
    }
    for (k, v) in &reader.meta {
        if !matches!(
            k.as_str(),
            "format"
                | "meta_codec"
                | "chunk_encoding"
                | "wrt_dict"
                | "pack_search_index"
                | "ext_search_index"
                | crate::pack::index_web::INDEX_WEB_META_KEY
        ) {
            builder.add_meta(k.clone(), v.clone());
        }
    }

    // Merge loose objects and their logical aliases
    for item in loose {
        let byte_size = item.bytes.len() as u64;
        let sha = builder.add_object(item.bytes.clone());
        for alias in &item.aliases {
            builder.add_manifest_row(ManifestRow {
                task: alias.task.as_str().into(),
                slug: alias.slug.as_str().into(),
                version_uid: alias.version_uid.clone(),
                parent_version_uid: alias.parent_version_uid.clone(),
                mime: alias.mime.as_str().into(),
                sha256: sha,
                byte_size,
                cold: alias.cold,
            });
        }
    }

    Ok(builder)
}

/// Pure consolidation function: combines an existing pack (`PackTables`) plus zero or more
/// [`LooseObject`]s into a newly consolidated [`PackTables`] with heads laid out together
/// and history grouped by document family.
///
/// Preserves all existing objects, logical manifest aliases, reference graph edges, and
/// non-internal host metadata. Duplicate bodies and duplicate aliases are stored once.
pub fn repack(
    existing: &PackTables,
    loose: &[LooseObject],
    options: PackOptions,
    codecs: CodecRegistry,
    source: Option<&dyn Source>,
) -> Result<(PackTables, PackStats), PackError> {
    let limits = options.limits;
    let mut reader = PackReader::from_tables_with(
        existing.clone(),
        codecs.clone(),
        StageRegistry::default(),
        limits,
    )?;
    let builder = repack_from_reader(&mut reader, loose, options, codecs, source)?;
    builder.build_tables()
}

/// Pure flat-file consolidation wrapper: reads `existing_flat` through the paged [`PackReader`]
/// (never eagerly materializing all `ObjectRow`s), merges `loose` objects, and emits a newly
/// consolidated flat pack. Any pack accepted by [`PackBuilder`] under `read_limits` can be
/// opened, read, and repacked under the same limits.
pub fn repack_flat(
    existing_flat: &[u8],
    loose: &[LooseObject],
    options: PackOptions,
    codecs: CodecRegistry,
    source: Option<&dyn Source>,
    read_limits: &Limits,
) -> Result<(Vec<u8>, PackStats), PackError> {
    let mut reader = PackReader::from_flat_with(
        existing_flat,
        codecs.clone(),
        StageRegistry::default(),
        *read_limits,
    )?;
    let builder = repack_from_reader(&mut reader, loose, options, codecs, source)?;
    builder.build_flat()
}
