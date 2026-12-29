//! Pure Agent Map (`atlas`) query functions over [`IndexWeb`] rows (T875 / T876).
//!
//! Design invariants:
//! - Pure functions over rows with zero I/O and zero Markdown parsing.
//! - Every call takes a token budget (`estimate_tokens(bytes) = bytes.div_ceil(4)`), returns
//!   `tokens_used`, a `next_cursor` when more results exist, and reports any budget stop as
//!   [`StopReason::BudgetLimit`] (never as `"none"` / empty complete!).
//! - Strict authorization isolation via `allowed_ids: Option<&HashSet<String>>`: when provided,
//!   any id outside `allowed_ids` never influences any result, snippet, link, backlink, or count.
//! - Cold items (`cold == true`) are excluded unless explicitly requested; superseded versions
//!   are explicitly marked (`superseded: true`).

use crate::pack::error::{Limits, ReadOutcome};
use crate::pack::index_web::{DocumentIndexRow, IndexWeb, VersionIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::Source;
use std::collections::{BTreeMap, HashMap, HashSet};

pub use crate::pack::atlas_read::{
    AddressReadResult, LinkItem, LinksResult, SearchHit, SearchOptions, SearchResult, backlinks,
    links, read_address, search_atlas,
};

/// Deterministic token estimator specified in T875: `ceil(bytes / 4)`.
pub const fn estimate_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// Explicit reason a budgeted agent-map call stopped returning items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// All matching items were returned.
    Complete,
    /// Stopped because `budget_tokens` was reached; more items remain (see `next_cursor`).
    BudgetLimit,
    /// Requested identifier or address was not found (or not in `allowed_ids`).
    NotFound,
}

pub(crate) fn is_allowed(
    allowed_ids: Option<&HashSet<String>>,
    doc_id: &str,
    sha256: &[u8; 32],
) -> bool {
    match allowed_ids {
        None => true,
        Some(set) => set.contains(doc_id) || set.contains(&hex::encode(sha256)),
    }
}

pub(crate) fn is_id_allowed(allowed_ids: Option<&HashSet<String>>, id: &str) -> bool {
    match allowed_ids {
        None => true,
        Some(set) => set.contains(id),
    }
}

pub(crate) fn parse_cursor(cursor: Option<&str>) -> usize {
    cursor.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0)
}

pub(crate) fn hex_prefix4(sha: &[u8; 32]) -> String {
    hex::encode(&sha[..4])
}

/// Result of [`lookup`]: one budgeted, cited answer for a known id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupResult {
    pub stop_reason: StopReason,
    pub doc_id: Option<String>,
    pub version_uid: Option<String>,
    pub sha256: Option<[u8; 32]>,
    pub citation: Option<String>,
    pub superseded: bool,
    pub cold: bool,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub tokens_used: usize,
    pub budget_tokens: usize,
}

/// Look up a single known id (`doc_id`, `slug`, `version_uid`, or 64-hex `sha256`), returning
/// one budgeted, cited answer directly without scanning the map.
pub fn lookup(
    web: &IndexWeb,
    reader: &mut PackReader,
    id: &str,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> LookupResult {
    let found_ver: Option<&VersionIndexRow> = web
        .documents
        .iter()
        .find(|d| {
            is_allowed(allowed_ids, &d.doc_id, &d.head_sha256)
                && (d.doc_id == id || d.slug == id || hex::encode(d.head_sha256) == id)
        })
        .and_then(|d| {
            web.versions
                .iter()
                .find(|v| v.doc_id == d.doc_id && v.version_uid == d.head_version_uid)
        })
        .or_else(|| {
            web.versions.iter().find(|v| {
                is_allowed(allowed_ids, &v.doc_id, &v.sha256)
                    && (v.version_uid == id || hex::encode(v.sha256) == id)
            })
        });

    let Some(ver) = found_ver else {
        return LookupResult {
            stop_reason: StopReason::NotFound,
            doc_id: None,
            version_uid: None,
            sha256: None,
            citation: None,
            superseded: false,
            cold: false,
            body: Vec::new(),
            truncated: false,
            tokens_used: 0,
            budget_tokens,
        };
    };

    let citation = format!(
        "ltxp://{}@{}#{}",
        ver.doc_id,
        ver.version_uid,
        hex_prefix4(&ver.sha256)
    );
    let header_tokens = estimate_tokens(citation.len() + ver.doc_id.len() + ver.version_uid.len());
    if budget_tokens < header_tokens {
        return LookupResult {
            stop_reason: StopReason::BudgetLimit,
            doc_id: Some(ver.doc_id.clone()),
            version_uid: Some(ver.version_uid.clone()),
            sha256: Some(ver.sha256),
            citation: Some(citation),
            superseded: ver.superseded,
            cold: ver.cold,
            body: Vec::new(),
            truncated: true,
            tokens_used: header_tokens,
            budget_tokens,
        };
    }

    let max_body_bytes = budget_tokens
        .saturating_sub(header_tokens)
        .saturating_mul(4);
    let want_len = (ver.byte_size as usize).min(max_body_bytes);
    let body = match reader.read_range(&ver.sha256, 0, want_len, source, limits) {
        ReadOutcome::Found(b) => b,
        _ => Vec::new(),
    };
    let truncated = (body.len() as u64) < ver.byte_size;
    let tokens_used = header_tokens + estimate_tokens(body.len());

    LookupResult {
        stop_reason: if truncated {
            StopReason::BudgetLimit
        } else {
            StopReason::Complete
        },
        doc_id: Some(ver.doc_id.clone()),
        version_uid: Some(ver.version_uid.clone()),
        sha256: Some(ver.sha256),
        citation: Some(citation),
        superseded: ver.superseded,
        cold: ver.cold,
        body,
        truncated,
        tokens_used,
        budget_tokens,
    }
}

/// One kind/area count line in [`EntryMapResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindCount {
    pub kind: String,
    pub documents: u32,
    pub versions: u32,
}

/// One named entry point or recent item line in [`EntryMapResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPointLine {
    pub doc_id: String,
    pub head_version_uid: String,
    pub size: u64,
    pub hash_prefix: String,
    pub links_in: u32,
    pub links_out: u32,
    pub cold: bool,
}

/// Result of [`entry`]: budgeted high-level map of the pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMapResult {
    pub pack_digest: [u8; 32],
    pub total_documents: u32,
    pub total_versions: u32,
    pub kind_counts: Vec<KindCount>,
    pub entry_points: Vec<EntryPointLine>,
    pub recent: Vec<EntryPointLine>,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

/// Compute filtered in/out link counts considering ONLY edges where BOTH endpoints are allowed.
fn filtered_link_counts(
    web: &IndexWeb,
    allowed_ids: Option<&HashSet<String>>,
) -> (HashMap<String, u32>, HashMap<String, u32>) {
    let mut in_c: HashMap<String, u32> = HashMap::new();
    let mut out_c: HashMap<String, u32> = HashMap::new();
    for r in &web.refs {
        if is_id_allowed(allowed_ids, &r.from_id) && is_id_allowed(allowed_ids, &r.to_id) {
            *out_c.entry(r.from_id.clone()).or_insert(0) += 1;
            *in_c.entry(r.to_id.clone()).or_insert(0) += 1;
        }
    }
    (in_c, out_c)
}

/// Build the budgeted entry map: kinds & counts, top linked entry points, and recent changes.
pub fn entry(
    web: &IndexWeb,
    budget_tokens: usize,
    include_cold: bool,
    allowed_ids: Option<&HashSet<String>>,
) -> EntryMapResult {
    let (in_c, out_c) = filtered_link_counts(web, allowed_ids);
    let visible_docs: Vec<&DocumentIndexRow> = web
        .documents
        .iter()
        .filter(|d| (include_cold || !d.cold) && is_allowed(allowed_ids, &d.doc_id, &d.head_sha256))
        .collect();

    let mut by_kind: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    let mut total_versions = 0u32;
    for d in &visible_docs {
        let e = by_kind.entry(d.kind.as_str()).or_insert((0, 0));
        e.0 += 1;
        e.1 += d.version_count;
        total_versions += d.version_count;
    }

    let mut tokens_used = estimate_tokens(64); // summary header
    let mut stop_reason = StopReason::Complete;
    let mut kind_counts = Vec::new();
    for (k, (dc, vc)) in by_kind {
        let cost = estimate_tokens(k.len() + 24);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        kind_counts.push(KindCount {
            kind: k.to_string(),
            documents: dc,
            versions: vc,
        });
    }

    // Named entry points: highest filtered links_in, tie-break doc_id ASC
    let mut by_links = visible_docs.clone();
    by_links.sort_by(|a, b| {
        let ia = in_c.get(&a.doc_id).copied().unwrap_or(0);
        let ib = in_c.get(&b.doc_id).copied().unwrap_or(0);
        ib.cmp(&ia).then_with(|| a.doc_id.cmp(&b.doc_id))
    });

    let mut entry_points = Vec::new();
    if stop_reason == StopReason::Complete {
        for d in by_links.iter().take(10) {
            let line = EntryPointLine {
                doc_id: d.doc_id.clone(),
                head_version_uid: d.head_version_uid.clone(),
                size: d.head_size,
                hash_prefix: hex_prefix4(&d.head_sha256),
                links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
                links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
                cold: d.cold,
            };
            let cost = estimate_tokens(line.doc_id.len() + line.head_version_uid.len() + 36);
            if tokens_used + cost > budget_tokens {
                stop_reason = StopReason::BudgetLimit;
                break;
            }
            tokens_used += cost;
            entry_points.push(line);
        }
    }

    // Recently updated: highest updated_rank DESC, tie-break doc_id ASC
    let mut by_recent = visible_docs.clone();
    by_recent.sort_by(|a, b| {
        b.updated_rank
            .cmp(&a.updated_rank)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    let mut recent = Vec::new();
    if stop_reason == StopReason::Complete {
        for d in by_recent.iter().take(10) {
            let line = EntryPointLine {
                doc_id: d.doc_id.clone(),
                head_version_uid: d.head_version_uid.clone(),
                size: d.head_size,
                hash_prefix: hex_prefix4(&d.head_sha256),
                links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
                links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
                cold: d.cold,
            };
            let cost = estimate_tokens(line.doc_id.len() + line.head_version_uid.len() + 36);
            if tokens_used + cost > budget_tokens {
                stop_reason = StopReason::BudgetLimit;
                break;
            }
            tokens_used += cost;
            recent.push(line);
        }
    }

    let next_cursor = if stop_reason == StopReason::BudgetLimit {
        Some(entry_points.len().to_string())
    } else {
        None
    };

    EntryMapResult {
        pack_digest: web.pack_digest,
        total_documents: visible_docs.len() as u32,
        total_versions,
        kind_counts,
        entry_points,
        recent,
        tokens_used,
        budget_tokens,
        stop_reason,
        next_cursor,
    }
}

/// Filter options for [`list`].
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    /// Optional match against `kind`, `mime`, or `task` area.
    pub kind_or_area: Option<String>,
    /// Include cold-flagged items (default: `false`).
    pub include_cold: bool,
    /// Include superseded historical versions (default: `false`).
    pub include_superseded: bool,
}

/// One line returned by [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListLine {
    pub address: String,
    pub doc_id: String,
    pub version_uid: String,
    pub status: &'static str,
    pub superseded: bool,
    pub cold: bool,
    pub size: u64,
    pub hash_prefix: String,
    pub links_in: u32,
    pub links_out: u32,
}

/// Result of [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListResult {
    pub items: Vec<ListLine>,
    pub total_matching: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

/// List matching records within `budget_tokens`: in-force first, superseded marked, cold excluded
/// unless requested.
pub fn list(
    web: &IndexWeb,
    filter: &ListFilter,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> ListResult {
    let (in_c, out_c) = filtered_link_counts(web, allowed_ids);
    let mut rows: Vec<&VersionIndexRow> = web
        .versions
        .iter()
        .filter(|v| {
            if !filter.include_cold && v.cold {
                return false;
            }
            if !filter.include_superseded && v.superseded {
                return false;
            }
            if !is_allowed(allowed_ids, &v.doc_id, &v.sha256) {
                return false;
            }
            if let Some(ref ka) = filter.kind_or_area {
                let task = v.doc_id.split('/').next().unwrap_or("");
                if v.mime != *ka && task != *ka {
                    return false;
                }
            }
            true
        })
        .collect();

    // In-force first, non-cold first, then doc_id ASC, seq_rank DESC
    rows.sort_by(|a, b| {
        a.superseded
            .cmp(&b.superseded)
            .then_with(|| a.cold.cmp(&b.cold))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
            .then_with(|| b.seq_rank.cmp(&a.seq_rank))
    });

    let total_matching = rows.len();
    let start = parse_cursor(cursor).min(total_matching);
    let mut items = Vec::new();
    let mut tokens_used = 0usize;
    let mut stop_reason = StopReason::Complete;
    let mut next_idx = start;

    for v in &rows[start..] {
        let address = format!("{}@{}", v.doc_id, v.version_uid);
        let status = if v.cold {
            "cold"
        } else if v.superseded {
            "superseded"
        } else {
            "in_force"
        };
        let line = ListLine {
            address: address.clone(),
            doc_id: v.doc_id.clone(),
            version_uid: v.version_uid.clone(),
            status,
            superseded: v.superseded,
            cold: v.cold,
            size: v.byte_size,
            hash_prefix: hex_prefix4(&v.sha256),
            links_in: in_c.get(&v.doc_id).copied().unwrap_or(0),
            links_out: out_c.get(&v.doc_id).copied().unwrap_or(0),
        };
        let cost = estimate_tokens(line.address.len() + line.status.len() + 36);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        items.push(line);
        next_idx += 1;
    }

    let next_cursor = if next_idx < total_matching {
        Some(next_idx.to_string())
    } else {
        None
    };

    ListResult {
        items,
        total_matching,
        tokens_used,
        budget_tokens,
        stop_reason,
        next_cursor,
    }
}

/// One structural block/chunk entry returned by [`outline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineEntry {
    pub address: String,
    pub chunk_seq: u32,
    pub offset: u32,
    pub byte_len: u32,
    pub hash_prefix: String,
    pub changed_since: bool,
}

/// Result of [`outline`]: structural chunks/blocks of a document with change markers since a version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineResult {
    pub doc_id: String,
    pub version_uid: String,
    pub since_version: Option<String>,
    pub entries: Vec<OutlineEntry>,
    pub total_entries: usize,
    pub changed_count: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

/// Pure outline over `IndexWeb` rows (`versions` + `composition` — zero block decompression!).
pub fn outline(
    web: &IndexWeb,
    doc_id: &str,
    since_version: Option<&str>,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> OutlineResult {
    let Some(doc) = web.documents.iter().find(|d| {
        (d.doc_id == doc_id || d.slug == doc_id)
            && is_allowed(allowed_ids, &d.doc_id, &d.head_sha256)
    }) else {
        return OutlineResult {
            doc_id: doc_id.to_string(),
            version_uid: String::new(),
            since_version: since_version.map(str::to_string),
            entries: Vec::new(),
            total_entries: 0,
            changed_count: 0,
            tokens_used: 0,
            budget_tokens,
            stop_reason: StopReason::NotFound,
            next_cursor: None,
        };
    };

    let head_chunks: Vec<_> = web
        .composition
        .iter()
        .filter(|c| c.object_sha256 == doc.head_sha256)
        .collect();

    let prev_chunk_ids: Option<HashSet<u32>> = since_version.and_then(|sv| {
        web.versions
            .iter()
            .find(|v| v.doc_id == doc.doc_id && v.version_uid == sv)
            .map(|v| {
                web.composition
                    .iter()
                    .filter(|c| c.object_sha256 == v.sha256)
                    .map(|c| c.chunk_id)
                    .collect()
            })
    });

    let all_entries: Vec<OutlineEntry> = head_chunks
        .iter()
        .map(|c| {
            let changed = match &prev_chunk_ids {
                Some(prev) => !prev.contains(&c.chunk_id),
                None => false,
            };
            OutlineEntry {
                address: format!("{}@{}#c{}", doc.doc_id, doc.head_version_uid, c.chunk_seq),
                chunk_seq: c.chunk_seq,
                offset: c.offset,
                byte_len: c.byte_len,
                hash_prefix: hex::encode(c.chunk_sha_prefix),
                changed_since: changed,
            }
        })
        .collect();

    let total_entries = all_entries.len();
    let changed_count = all_entries.iter().filter(|e| e.changed_since).count();
    let start = parse_cursor(cursor).min(total_entries);
    let mut entries = Vec::new();
    let mut tokens_used = 0usize;
    let mut stop_reason = StopReason::Complete;
    let mut next_idx = start;

    for e in &all_entries[start..] {
        let cost = estimate_tokens(e.address.len() + 32);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        entries.push(e.clone());
        next_idx += 1;
    }

    let next_cursor = if next_idx < total_entries {
        Some(next_idx.to_string())
    } else {
        None
    };

    OutlineResult {
        doc_id: doc.doc_id.clone(),
        version_uid: doc.head_version_uid.clone(),
        since_version: since_version.map(str::to_string),
        entries,
        total_entries,
        changed_count,
        tokens_used,
        budget_tokens,
        stop_reason,
        next_cursor,
    }
}
