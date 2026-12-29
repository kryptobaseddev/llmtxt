//! Pure Agent Map (`atlas`) query functions over [`IndexWeb`] rows (T875 / T876).
//!
//! Design invariants:
//! - Pure functions over rows with zero I/O and zero Markdown parsing.
//! - Every call takes a token budget (`estimate_tokens(bytes) = bytes.div_ceil(4)`), returns
//!   `tokens_used`, a `next_cursor` when more results exist, reports any budget stop as
//!   [`StopReason::BudgetLimit`] (never as `"none"` / empty complete), and surfaces read or
//!   search failures as [`StopReason::Error`] (never silent empty `Complete`).
//! - Every result exposes `index_complete` from [`IndexWeb::complete`] so callers know when an
//!   index rebuild had skipped objects.
//! - Strict authorization isolation via `allowed_ids: Option<&HashSet<String>>`.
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
    /// All matching items were returned completely.
    Complete,
    /// Stopped because `budget_tokens` was reached; more items remain (see `next_cursor`).
    BudgetLimit,
    /// Requested identifier, version, or fragment address was not found (or not in `allowed_ids`).
    NotFound,
    /// Bare slug or unqualified identifier matched multiple allowed documents/versions; caller
    /// must qualify with `<task>/<slug>` (see `ambiguous_candidates`).
    Ambiguous,
    /// Underlying pack read or search failed (see `error` field); never conflated with `Complete`.
    Error,
}

pub(crate) enum TargetMatch<'a, T> {
    Unique(&'a T),
    NotFound,
    Ambiguous(Vec<String>),
}

/// Resolve a document by canonical `doc_id`, head `sha256`, or unique bare `slug`.
///
/// If a bare slug matches 2+ allowed documents across different tasks, returns
/// [`TargetMatch::Ambiguous`] with the sorted matching `doc_id`s rather than silently picking
/// the first one.
pub(crate) fn resolve_document<'a>(
    web: &'a IndexWeb,
    query: &str,
    allowed_ids: Option<&HashSet<String>>,
) -> TargetMatch<'a, DocumentIndexRow> {
    if let Some(d) = web.documents.iter().find(|d| {
        is_allowed(allowed_ids, &d.doc_id, &d.head_sha256)
            && (d.doc_id == query || hex::encode(d.head_sha256) == query)
    }) {
        return TargetMatch::Unique(d);
    }
    let mut slug_matches: Vec<&DocumentIndexRow> = web
        .documents
        .iter()
        .filter(|d| is_allowed(allowed_ids, &d.doc_id, &d.head_sha256) && d.slug == query)
        .collect();
    match slug_matches.len() {
        0 => TargetMatch::NotFound,
        1 => TargetMatch::Unique(slug_matches.remove(0)),
        _ => {
            let mut cands: Vec<String> = slug_matches.iter().map(|d| d.doc_id.clone()).collect();
            cands.sort();
            cands.dedup();
            TargetMatch::Ambiguous(cands)
        }
    }
}

/// Resolve a version by `<doc_id>@<ver>` or unique bare `<slug>@<ver>`.
pub(crate) fn resolve_version_by_doc_and_ver<'a>(
    web: &'a IndexWeb,
    doc_part: &str,
    vuid: &str,
    allowed_ids: Option<&HashSet<String>>,
) -> TargetMatch<'a, VersionIndexRow> {
    if let Some(v) = web.versions.iter().find(|v| {
        v.doc_id == doc_part
            && v.version_uid == vuid
            && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
    }) {
        return TargetMatch::Unique(v);
    }
    let suffix = format!("/{doc_part}");
    let mut matches: Vec<&VersionIndexRow> = web
        .versions
        .iter()
        .filter(|v| {
            v.doc_id.ends_with(&suffix)
                && v.version_uid == vuid
                && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
        })
        .collect();
    match matches.len() {
        0 => TargetMatch::NotFound,
        1 => TargetMatch::Unique(matches.remove(0)),
        _ => {
            let mut cands: Vec<String> = matches
                .iter()
                .map(|v| format!("{}@{}", v.doc_id, v.version_uid))
                .collect();
            cands.sort();
            cands.dedup();
            TargetMatch::Ambiguous(cands)
        }
    }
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
    pub error: Option<String>,
    pub ambiguous_candidates: Vec<String>,
    pub index_complete: bool,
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

/// Look up a single known id (`doc_id`, unique `slug`, unique `version_uid`, or 64-hex `sha256`),
/// returning one budgeted, cited answer directly without scanning the map.
///
/// Ambiguous bare slugs or version UIDs shared across multiple allowed documents return
/// [`StopReason::Ambiguous`] with `ambiguous_candidates` rather than silently returning the first.
pub fn lookup(
    web: &IndexWeb,
    reader: &mut PackReader,
    id: &str,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> LookupResult {
    if let Some(error) = web.pack_mismatch(reader) {
        return LookupResult {
            stop_reason: StopReason::Error,
            error: Some(error),
            ambiguous_candidates: Vec::new(),
            index_complete: web.complete,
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
    }
    let resolved: TargetMatch<'_, VersionIndexRow> = match resolve_document(web, id, allowed_ids) {
        TargetMatch::Unique(d) => match web
            .versions
            .iter()
            .find(|v| v.doc_id == d.doc_id && v.version_uid == d.head_version_uid)
        {
            Some(v) => TargetMatch::Unique(v),
            None => TargetMatch::NotFound,
        },
        TargetMatch::Ambiguous(cands) => TargetMatch::Ambiguous(cands),
        TargetMatch::NotFound => {
            let mut sha_hits: Vec<&VersionIndexRow> = web
                .versions
                .iter()
                .filter(|v| {
                    is_allowed(allowed_ids, &v.doc_id, &v.sha256) && hex::encode(v.sha256) == id
                })
                .collect();
            if !sha_hits.is_empty() {
                if sha_hits.len() == 1 {
                    TargetMatch::Unique(sha_hits.remove(0))
                } else {
                    let mut cands: Vec<String> = sha_hits
                        .iter()
                        .map(|v| format!("{}@{}", v.doc_id, v.version_uid))
                        .collect();
                    cands.sort();
                    cands.dedup();
                    TargetMatch::Ambiguous(cands)
                }
            } else {
                let mut ver_hits: Vec<&VersionIndexRow> = web
                    .versions
                    .iter()
                    .filter(|v| {
                        is_allowed(allowed_ids, &v.doc_id, &v.sha256) && v.version_uid == id
                    })
                    .collect();
                match ver_hits.len() {
                    0 => TargetMatch::NotFound,
                    1 => TargetMatch::Unique(ver_hits.remove(0)),
                    _ => {
                        let mut cands: Vec<String> = ver_hits
                            .iter()
                            .map(|v| format!("{}@{}", v.doc_id, v.version_uid))
                            .collect();
                        cands.sort();
                        cands.dedup();
                        TargetMatch::Ambiguous(cands)
                    }
                }
            }
        }
    };

    let ver = match resolved {
        TargetMatch::Unique(v) => v,
        TargetMatch::NotFound => {
            return LookupResult {
                stop_reason: StopReason::NotFound,
                error: None,
                ambiguous_candidates: Vec::new(),
                index_complete: web.complete,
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
        }
        TargetMatch::Ambiguous(cands) => {
            return LookupResult {
                stop_reason: StopReason::Ambiguous,
                error: Some(format!(
                    "ambiguous identifier '{id}': matches {}",
                    cands.join(", ")
                )),
                ambiguous_candidates: cands,
                index_complete: web.complete,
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
        }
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
            error: None,
            ambiguous_candidates: Vec::new(),
            index_complete: web.complete,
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
        ReadOutcome::Absent => {
            return LookupResult {
                stop_reason: StopReason::NotFound,
                error: Some("object absent from pack".to_string()),
                ambiguous_candidates: Vec::new(),
                index_complete: web.complete,
                doc_id: Some(ver.doc_id.clone()),
                version_uid: Some(ver.version_uid.clone()),
                sha256: Some(ver.sha256),
                citation: Some(citation),
                superseded: ver.superseded,
                cold: ver.cold,
                body: Vec::new(),
                truncated: false,
                tokens_used: header_tokens,
                budget_tokens,
            };
        }
        ReadOutcome::Corrupt(msg) => {
            return LookupResult {
                stop_reason: StopReason::Error,
                error: Some(format!("corrupt: {msg}")),
                ambiguous_candidates: Vec::new(),
                index_complete: web.complete,
                doc_id: Some(ver.doc_id.clone()),
                version_uid: Some(ver.version_uid.clone()),
                sha256: Some(ver.sha256),
                citation: Some(citation),
                superseded: ver.superseded,
                cold: ver.cold,
                body: Vec::new(),
                truncated: false,
                tokens_used: header_tokens,
                budget_tokens,
            };
        }
        ReadOutcome::Incomplete(msg) => {
            return LookupResult {
                stop_reason: StopReason::Error,
                error: Some(format!("incomplete: {msg}")),
                ambiguous_candidates: Vec::new(),
                index_complete: web.complete,
                doc_id: Some(ver.doc_id.clone()),
                version_uid: Some(ver.version_uid.clone()),
                sha256: Some(ver.sha256),
                citation: Some(citation),
                superseded: ver.superseded,
                cold: ver.cold,
                body: Vec::new(),
                truncated: false,
                tokens_used: header_tokens,
                budget_tokens,
            };
        }
        ReadOutcome::ExternalNeeded { kind, reason } => {
            return LookupResult {
                stop_reason: StopReason::Error,
                error: Some(format!("external source needed ({kind}): {reason}")),
                ambiguous_candidates: Vec::new(),
                index_complete: web.complete,
                doc_id: Some(ver.doc_id.clone()),
                version_uid: Some(ver.version_uid.clone()),
                sha256: Some(ver.sha256),
                citation: Some(citation),
                superseded: ver.superseded,
                cold: ver.cold,
                body: Vec::new(),
                truncated: false,
                tokens_used: header_tokens,
                budget_tokens,
            };
        }
    };
    let truncated = (body.len() as u64) < ver.byte_size;
    let tokens_used = header_tokens + estimate_tokens(body.len());

    LookupResult {
        stop_reason: if truncated {
            StopReason::BudgetLimit
        } else {
            StopReason::Complete
        },
        error: None,
        ambiguous_candidates: Vec::new(),
        index_complete: web.complete,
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
    pub error: Option<String>,
    pub pack_digest: [u8; 32],
    pub index_complete: bool,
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
/// A foreign index returns [`StopReason::Error`] before reading any rows.
pub fn entry(
    web: &IndexWeb,
    reader: &PackReader,
    budget_tokens: usize,
    include_cold: bool,
    allowed_ids: Option<&HashSet<String>>,
) -> EntryMapResult {
    if let Some(error) = web.pack_mismatch(reader) {
        return EntryMapResult {
            error: Some(error),
            index_complete: web.complete,
            pack_digest: reader.pack_digest(),
            total_documents: 0,
            total_versions: 0,
            kind_counts: Vec::new(),
            entry_points: Vec::new(),
            recent: Vec::new(),
            next_cursor: None,
            tokens_used: 0,
            budget_tokens,
            stop_reason: StopReason::Error,
        };
    }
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

    let mut by_links = visible_docs.clone();
    by_links.sort_by(|a, b| {
        let la =
            in_c.get(&a.doc_id).copied().unwrap_or(0) + out_c.get(&a.doc_id).copied().unwrap_or(0);
        let lb =
            in_c.get(&b.doc_id).copied().unwrap_or(0) + out_c.get(&b.doc_id).copied().unwrap_or(0);
        lb.cmp(&la)
            .then_with(|| b.version_count.cmp(&a.version_count))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    let mut entry_points = Vec::new();
    for d in by_links.into_iter().take(10) {
        let cost = estimate_tokens(d.doc_id.len() + d.head_version_uid.len() + 32);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        entry_points.push(EntryPointLine {
            doc_id: d.doc_id.clone(),
            head_version_uid: d.head_version_uid.clone(),
            size: d.head_size,
            hash_prefix: hex_prefix4(&d.head_sha256),
            links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
            links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
            cold: d.cold,
        });
    }

    let mut by_recent = visible_docs.clone();
    by_recent.sort_by(|a, b| {
        b.updated_rank
            .cmp(&a.updated_rank)
            .then_with(|| b.version_count.cmp(&a.version_count))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    let mut recent = Vec::new();
    for d in by_recent.into_iter().take(10) {
        let cost = estimate_tokens(d.doc_id.len() + d.head_version_uid.len() + 32);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        recent.push(EntryPointLine {
            doc_id: d.doc_id.clone(),
            head_version_uid: d.head_version_uid.clone(),
            size: d.head_size,
            hash_prefix: hex_prefix4(&d.head_sha256),
            links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
            links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
            cold: d.cold,
        });
    }

    let next_cursor = if stop_reason == StopReason::BudgetLimit {
        Some("1".to_string())
    } else {
        None
    };

    EntryMapResult {
        error: None,
        pack_digest: web.pack_digest,
        index_complete: web.complete,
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
    /// Optional kind/MIME or task/area prefix filter.
    pub kind_or_area: Option<String>,
    /// Include cold archive items (default `false`).
    pub include_cold: bool,
    /// Include superseded historical versions (default `false`; heads only by default).
    pub include_superseded: bool,
}

/// One row line in [`ListResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListLine {
    pub doc_id: String,
    pub version_uid: String,
    pub address: String,
    pub status: String,
    pub superseded: bool,
    pub cold: bool,
    pub size: u64,
    pub hash_prefix: String,
    pub links_in: u32,
    pub links_out: u32,
}

/// Paginated, budgeted result of [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListResult {
    pub error: Option<String>,
    pub index_complete: bool,
    pub items: Vec<ListLine>,
    pub total_matching: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

/// List matching documents or versions with explicit status, cold/superseded handling, cursor, and token budget.
/// A foreign index returns [`StopReason::Error`] before reading any rows.
pub fn list(
    web: &IndexWeb,
    reader: &PackReader,
    filter: &ListFilter,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> ListResult {
    if let Some(error) = web.pack_mismatch(reader) {
        return ListResult {
            error: Some(error),
            index_complete: web.complete,
            items: Vec::new(),
            total_matching: 0,
            next_cursor: None,
            tokens_used: 0,
            budget_tokens,
            stop_reason: StopReason::Error,
        };
    }
    let (in_c, out_c) = filtered_link_counts(web, allowed_ids);
    let mut matching: Vec<&VersionIndexRow> = web
        .versions
        .iter()
        .filter(|v| {
            (filter.include_cold || !v.cold)
                && (filter.include_superseded || !v.superseded)
                && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
                && filter.kind_or_area.as_deref().is_none_or(|ka| {
                    v.mime == ka || v.doc_id.starts_with(&format!("{ka}/")) || v.doc_id.contains(ka)
                })
        })
        .collect();

    matching.sort_by(|a, b| {
        a.superseded
            .cmp(&b.superseded)
            .then_with(|| a.cold.cmp(&b.cold))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
            .then_with(|| b.seq_rank.cmp(&a.seq_rank))
    });

    let total_matching = matching.len();
    let start = parse_cursor(cursor).min(total_matching);
    let mut items = Vec::new();
    let mut tokens_used = 0usize;
    let mut stop_reason = StopReason::Complete;
    let mut next_idx = start;

    for v in &matching[start..] {
        let status = match (v.cold, v.superseded) {
            (true, true) => "cold,superseded",
            (true, false) => "cold",
            (false, true) => "superseded",
            (false, false) => "in-force",
        };
        let line = ListLine {
            doc_id: v.doc_id.clone(),
            version_uid: v.version_uid.clone(),
            address: format!("{}@{}", v.doc_id, v.version_uid),
            status: status.to_string(),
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
        error: None,
        index_complete: web.complete,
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
    pub byte_offset: u32,
    pub byte_len: u32,
    pub hash_prefix: String,
    pub changed_since: bool,
}

/// Result of [`outline`]: structural chunks/blocks of a document with change markers since a version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineResult {
    pub index_complete: bool,
    pub error: Option<String>,
    pub ambiguous_candidates: Vec<String>,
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

/// Compute chunk IDs changed between `since_version` and `head_version` using either full
/// `composition` (when present for `since_version`) or `version_changes` chain deltas.
///
/// Never silently returns 0 changed when `since_version` does not exist or cannot be diffed.
fn changed_chunks_since(
    web: &IndexWeb,
    doc: &DocumentIndexRow,
    since_version: &str,
) -> Result<HashSet<u32>, (StopReason, String)> {
    let head_chunks: Vec<_> = web
        .composition
        .iter()
        .filter(|c| c.object_sha256 == doc.head_sha256)
        .collect();
    let Some(target_ver) = web
        .versions
        .iter()
        .find(|v| v.doc_id == doc.doc_id && v.version_uid == since_version)
    else {
        return Err((
            StopReason::NotFound,
            format!(
                "unknown since_version '{since_version}' for document '{}'",
                doc.doc_id
            ),
        ));
    };

    if since_version == doc.head_version_uid {
        return Ok(HashSet::new());
    }

    // Fast path 1: Full composition present for `since_version`
    let prev_comp: HashSet<u32> = web
        .composition
        .iter()
        .filter(|c| c.object_sha256 == target_ver.sha256)
        .map(|c| c.chunk_id)
        .collect();
    if !prev_comp.is_empty() || target_ver.byte_size == 0 {
        let changed: HashSet<u32> = head_chunks
            .iter()
            .filter(|c| !prev_comp.contains(&c.chunk_id))
            .map(|c| c.chunk_id)
            .collect();
        return Ok(changed);
    }

    // Fast path 2: Walk `version_changes` deltas from `head` back to `since_version`!
    let mut cur_set: HashSet<u32> = head_chunks.iter().map(|c| c.chunk_id).collect();
    let vc_by_ver: HashMap<&str, &crate::pack::index_web::VersionChangeRow> = web
        .version_changes
        .iter()
        .filter(|vc| vc.doc_id == doc.doc_id)
        .map(|vc| (vc.version_uid.as_str(), vc))
        .collect();

    let mut cur_ver = doc.head_version_uid.as_str();
    let mut guard = 0usize;
    while cur_ver != since_version {
        guard += 1;
        if guard > web.versions.len() + 1 {
            return Err((
                StopReason::Error,
                format!(
                    "cycle in version_changes chain while diffing '{}' since '{since_version}'",
                    doc.doc_id
                ),
            ));
        }
        let Some(vc) = vc_by_ver.get(cur_ver) else {
            return Err((
                StopReason::Error,
                format!(
                    "cannot compute chunk diff for '{}' since '{since_version}' under {:?} profile (missing version_changes at '{cur_ver}')",
                    doc.doc_id, web.profile
                ),
            ));
        };
        for &cid in &vc.added_chunk_ids {
            cur_set.remove(&cid);
        }
        for &cid in &vc.removed_chunk_ids {
            cur_set.insert(cid);
        }
        let Some(parent) = vc.parent_version_uid.as_deref() else {
            return Err((
                StopReason::Error,
                format!(
                    "version '{since_version}' is not an ancestor of '{}' on document '{}'",
                    doc.head_version_uid, doc.doc_id
                ),
            ));
        };
        cur_ver = parent;
    }
    let changed: HashSet<u32> = head_chunks
        .iter()
        .filter(|c| !cur_set.contains(&c.chunk_id))
        .map(|c| c.chunk_id)
        .collect();
    Ok(changed)
}

/// Pure outline over `IndexWeb` rows (`versions` + HEAD `composition` + `version_changes` — zero block decompression!).
///
/// Returns [`StopReason::Ambiguous`] if a bare slug matches 2+ allowed documents, and
/// [`StopReason::NotFound`] / [`StopReason::Error`] if `since_version` is unknown or cannot be diffed.
/// A foreign index returns [`StopReason::Error`] before resolving the document.
pub fn outline(
    web: &IndexWeb,
    reader: &PackReader,
    doc_id: &str,
    since_version: Option<&str>,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> OutlineResult {
    let empty = |stop_reason, error, ambiguous_candidates| OutlineResult {
        index_complete: web.complete,
        error,
        ambiguous_candidates,
        doc_id: doc_id.to_string(),
        version_uid: String::new(),
        since_version: since_version.map(str::to_string),
        entries: Vec::new(),
        total_entries: 0,
        changed_count: 0,
        tokens_used: 0,
        budget_tokens,
        stop_reason,
        next_cursor: None,
    };
    if let Some(error) = web.pack_mismatch(reader) {
        return empty(StopReason::Error, Some(error), Vec::new());
    }
    let doc = match resolve_document(web, doc_id, allowed_ids) {
        TargetMatch::Unique(d) => d,
        TargetMatch::NotFound => return empty(StopReason::NotFound, None, Vec::new()),
        TargetMatch::Ambiguous(cands) => {
            let error = format!(
                "ambiguous document identifier '{doc_id}': matches {}",
                cands.join(", ")
            );
            return empty(StopReason::Ambiguous, Some(error), cands);
        }
    };

    let head_chunks: Vec<_> = web
        .composition
        .iter()
        .filter(|c| c.object_sha256 == doc.head_sha256)
        .collect();

    let changed_set = match since_version {
        None => None,
        Some(sv) => match changed_chunks_since(web, doc, sv) {
            Ok(cs) => Some(cs),
            Err((reason, msg)) => {
                return OutlineResult {
                    index_complete: web.complete,
                    error: Some(msg),
                    ambiguous_candidates: Vec::new(),
                    doc_id: doc.doc_id.clone(),
                    version_uid: doc.head_version_uid.clone(),
                    since_version: Some(sv.to_string()),
                    entries: Vec::new(),
                    total_entries: 0,
                    changed_count: 0,
                    tokens_used: 0,
                    budget_tokens,
                    stop_reason: reason,
                    next_cursor: None,
                };
            }
        },
    };

    let all_entries: Vec<OutlineEntry> = head_chunks
        .iter()
        .map(|c| {
            let changed = match &changed_set {
                Some(cs) => cs.contains(&c.chunk_id),
                None => false,
            };
            OutlineEntry {
                address: format!("{}@{}#c{}", doc.doc_id, doc.head_version_uid, c.chunk_seq),
                chunk_seq: c.chunk_seq,
                byte_offset: c.byte_offset,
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
        index_complete: web.complete,
        error: None,
        ambiguous_candidates: Vec::new(),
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

/// Granularity level chosen by [`corpus_map`] to fit a stated token budget (T876 AC1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapLevel {
    /// Full detail: one line per document plus one line per section/chunk (`#cN`).
    Sections,
    /// Degraded level 1: one line per document (omits per-section lines).
    Documents,
    /// Degraded level 2: kind counts and ranked entry points fitting strictly inside budget.
    Summary,
}

/// One document (and optional nested sections) in [`CorpusMapResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusMapDocLine {
    pub address: String,
    pub doc_id: String,
    pub head_version_uid: String,
    pub size: u64,
    pub hash_prefix: String,
    pub links_in: u32,
    pub links_out: u32,
    pub cold: bool,
    pub section_count: usize,
    /// Populated when `level == MapLevel::Sections`; empty when degraded to `Documents` or `Summary`.
    pub sections: Vec<OutlineEntry>,
}

/// Budgeted whole-corpus map that degrades cleanly by level: `Sections -> Documents -> Summary` (T876 AC1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusMapResult {
    pub error: Option<String>,
    pub pack_digest: [u8; 32],
    pub index_complete: bool,
    pub level: MapLevel,
    pub degraded: bool,
    pub total_documents: usize,
    pub total_sections: usize,
    pub kind_counts: Vec<KindCount>,
    pub documents: Vec<CorpusMapDocLine>,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
}

/// Build a budgeted map of the entire visible corpus that fits `budget_tokens` and degrades
/// cleanly by level: all documents + sections (`MapLevel::Sections`), then documents only
/// (`MapLevel::Documents`), then kind summary + top ranked documents (`MapLevel::Summary`).
/// A foreign index returns [`StopReason::Error`] before reading any rows.
pub fn corpus_map(
    web: &IndexWeb,
    reader: &PackReader,
    budget_tokens: usize,
    include_cold: bool,
    allowed_ids: Option<&HashSet<String>>,
) -> CorpusMapResult {
    if let Some(error) = web.pack_mismatch(reader) {
        return CorpusMapResult {
            error: Some(error),
            index_complete: web.complete,
            pack_digest: reader.pack_digest(),
            level: MapLevel::Summary,
            degraded: true,
            total_documents: 0,
            total_sections: 0,
            kind_counts: Vec::new(),
            documents: Vec::new(),
            tokens_used: 0,
            budget_tokens,
            stop_reason: StopReason::Error,
        };
    }
    let (in_c, out_c) = filtered_link_counts(web, allowed_ids);
    let mut visible_docs: Vec<&DocumentIndexRow> = web
        .documents
        .iter()
        .filter(|d| (include_cold || !d.cold) && is_allowed(allowed_ids, &d.doc_id, &d.head_sha256))
        .collect();
    visible_docs.sort_by(|a, b| {
        let la =
            in_c.get(&a.doc_id).copied().unwrap_or(0) + out_c.get(&a.doc_id).copied().unwrap_or(0);
        let lb =
            in_c.get(&b.doc_id).copied().unwrap_or(0) + out_c.get(&b.doc_id).copied().unwrap_or(0);
        lb.cmp(&la)
            .then_with(|| b.version_count.cmp(&a.version_count))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });

    let mut comp_by_sha: HashMap<[u8; 32], Vec<&crate::pack::index_web::CompositionRow>> =
        HashMap::new();
    for c in &web.composition {
        comp_by_sha.entry(c.object_sha256).or_default().push(c);
    }

    let mut by_kind: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    for d in &visible_docs {
        let e = by_kind.entry(d.kind.as_str()).or_insert((0, 0));
        e.0 += 1;
        e.1 += d.version_count;
    }
    let all_kinds: Vec<KindCount> = by_kind
        .into_iter()
        .map(|(k, (dc, vc))| KindCount {
            kind: k.to_string(),
            documents: dc,
            versions: vc,
        })
        .collect();

    let header_cost = estimate_tokens(64);
    let doc_line_cost = |d: &DocumentIndexRow| -> usize {
        estimate_tokens(d.doc_id.len() + d.head_version_uid.len() + 36)
    };
    let section_line_cost = |d: &DocumentIndexRow, seq: u32| -> usize {
        let addr_len =
            d.doc_id.len() + d.head_version_uid.len() + 4 + if seq >= 100 { 4 } else { 2 };
        estimate_tokens(addr_len + 28)
    };

    let mut total_sections = 0usize;
    let mut docs_only_cost = header_cost;
    let mut sections_cost = header_cost;
    for d in &visible_docs {
        let dc = doc_line_cost(d);
        docs_only_cost += dc;
        sections_cost += dc;
        if let Some(rows) = comp_by_sha.get(&d.head_sha256) {
            total_sections += rows.len();
            for r in rows {
                sections_cost += section_line_cost(d, r.chunk_seq);
            }
        }
    }

    // Level 1 (fullest): documents + all sections fit within budget!
    if sections_cost <= budget_tokens {
        let mut docs_out = Vec::with_capacity(visible_docs.len());
        for d in &visible_docs {
            let secs: Vec<OutlineEntry> = comp_by_sha
                .get(&d.head_sha256)
                .map(|rows| {
                    rows.iter()
                        .map(|c| OutlineEntry {
                            address: format!(
                                "{}@{}#c{}",
                                d.doc_id, d.head_version_uid, c.chunk_seq
                            ),
                            chunk_seq: c.chunk_seq,
                            byte_offset: c.byte_offset,
                            byte_len: c.byte_len,
                            hash_prefix: hex::encode(c.chunk_sha_prefix),
                            changed_since: false,
                        })
                        .collect()
                })
                .unwrap_or_default();
            docs_out.push(CorpusMapDocLine {
                address: format!("{}@{}", d.doc_id, d.head_version_uid),
                doc_id: d.doc_id.clone(),
                head_version_uid: d.head_version_uid.clone(),
                size: d.head_size,
                hash_prefix: hex_prefix4(&d.head_sha256),
                links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
                links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
                cold: d.cold,
                section_count: secs.len(),
                sections: secs,
            });
        }
        return CorpusMapResult {
            error: None,
            pack_digest: web.pack_digest,
            index_complete: web.complete,
            level: MapLevel::Sections,
            degraded: false,
            total_documents: visible_docs.len(),
            total_sections,
            kind_counts: all_kinds,
            documents: docs_out,
            tokens_used: sections_cost,
            budget_tokens,
            stop_reason: StopReason::Complete,
        };
    }

    // Level 2 (degraded): all document lines fit without per-section outlines!
    if docs_only_cost <= budget_tokens {
        let mut docs_out = Vec::with_capacity(visible_docs.len());
        for d in &visible_docs {
            let sc = comp_by_sha.get(&d.head_sha256).map_or(0, Vec::len);
            docs_out.push(CorpusMapDocLine {
                address: format!("{}@{}", d.doc_id, d.head_version_uid),
                doc_id: d.doc_id.clone(),
                head_version_uid: d.head_version_uid.clone(),
                size: d.head_size,
                hash_prefix: hex_prefix4(&d.head_sha256),
                links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
                links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
                cold: d.cold,
                section_count: sc,
                sections: Vec::new(),
            });
        }
        return CorpusMapResult {
            error: None,
            pack_digest: web.pack_digest,
            index_complete: web.complete,
            level: MapLevel::Documents,
            degraded: true,
            total_documents: visible_docs.len(),
            total_sections,
            kind_counts: all_kinds,
            documents: docs_out,
            tokens_used: docs_only_cost,
            budget_tokens,
            stop_reason: StopReason::Complete,
        };
    }

    // Level 3 (summary): fit kind summary + as many top-ranked documents as fit inside budget!
    let mut tokens_used = header_cost.min(budget_tokens);
    let mut kind_counts = Vec::new();
    for kc in all_kinds {
        let cost = estimate_tokens(kc.kind.len() + 24);
        if tokens_used + cost > budget_tokens {
            break;
        }
        tokens_used += cost;
        kind_counts.push(kc);
    }
    let mut docs_out = Vec::new();
    for d in &visible_docs {
        let cost = doc_line_cost(d);
        if tokens_used + cost > budget_tokens {
            break;
        }
        tokens_used += cost;
        let sc = comp_by_sha.get(&d.head_sha256).map_or(0, Vec::len);
        docs_out.push(CorpusMapDocLine {
            address: format!("{}@{}", d.doc_id, d.head_version_uid),
            doc_id: d.doc_id.clone(),
            head_version_uid: d.head_version_uid.clone(),
            size: d.head_size,
            hash_prefix: hex_prefix4(&d.head_sha256),
            links_in: in_c.get(&d.doc_id).copied().unwrap_or(0),
            links_out: out_c.get(&d.doc_id).copied().unwrap_or(0),
            cold: d.cold,
            section_count: sc,
            sections: Vec::new(),
        });
    }
    let stop_reason = if docs_out.len() < visible_docs.len() {
        StopReason::BudgetLimit
    } else {
        StopReason::Complete
    };

    CorpusMapResult {
        error: None,
        pack_digest: web.pack_digest,
        index_complete: web.complete,
        level: MapLevel::Summary,
        degraded: true,
        total_documents: visible_docs.len(),
        total_sections,
        kind_counts,
        documents: docs_out,
        tokens_used,
        budget_tokens,
        stop_reason,
    }
}
