//! Address reads, budgeted literal search, and forward/reverse link traversal for [`crate::pack::atlas`] (T875 / T876).

use crate::pack::atlas::{
    StopReason, estimate_tokens, hex_prefix4, is_allowed, is_id_allowed, parse_cursor,
};
use crate::pack::error::{Limits, ReadOutcome};
use crate::pack::index_web::{IndexWeb, VersionIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::Source;
use memchr::memmem::Finder;
use std::collections::HashSet;

/// Result of [`read_address`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressReadResult {
    pub stop_reason: StopReason,
    pub address: String,
    pub sha256: Option<[u8; 32]>,
    pub citation: Option<String>,
    pub superseded: bool,
    pub cold: bool,
    pub bytes: Vec<u8>,
    pub truncated: bool,
    pub tokens_used: usize,
    pub budget_tokens: usize,
}

fn not_found_read(address: &str, budget_tokens: usize) -> AddressReadResult {
    AddressReadResult {
        stop_reason: StopReason::NotFound,
        address: address.to_string(),
        sha256: None,
        citation: None,
        superseded: false,
        cold: false,
        bytes: Vec::new(),
        truncated: false,
        tokens_used: 0,
        budget_tokens,
    }
}

/// Read exact bytes for an address (`<doc_id>`, `<doc_id>@<ver>`, `<doc_id>@<ver>#c<seq>`,
/// `<doc_id>@<ver>#b<start>..<end>`, or `<64-hex-sha256>`), honoring `allowed_ids` & `budget_tokens`.
pub fn read_address(
    web: &IndexWeb,
    reader: &mut PackReader,
    address: &str,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> AddressReadResult {
    let (base, frag) = match address.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (address, None),
    };
    let (doc_part, ver_part) = match base.split_once('@') {
        Some((d, v)) => (d, Some(v)),
        None => (base, None),
    };

    let target_ver: Option<&VersionIndexRow> = if let Some(vuid) = ver_part {
        web.versions.iter().find(|v| {
            (v.doc_id == doc_part || v.doc_id.ends_with(&format!("/{doc_part}")))
                && v.version_uid == vuid
                && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
        })
    } else {
        web.documents
            .iter()
            .find(|d| {
                (d.doc_id == doc_part
                    || d.slug == doc_part
                    || hex::encode(d.head_sha256) == doc_part)
                    && is_allowed(allowed_ids, &d.doc_id, &d.head_sha256)
            })
            .and_then(|d| {
                web.versions
                    .iter()
                    .find(|v| v.doc_id == d.doc_id && v.version_uid == d.head_version_uid)
            })
            .or_else(|| {
                web.versions.iter().find(|v| {
                    hex::encode(v.sha256) == doc_part
                        && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
                })
            })
    };

    let Some(ver) = target_ver else {
        return not_found_read(address, budget_tokens);
    };

    // Resolve byte range from fragment (`c<chunk_seq>` or `b<start>..<end>`)
    let (range_start, range_len) = match frag.and_then(|f| {
        if let Some(rest) = f.strip_prefix('c') {
            Some(('c', rest))
        } else {
            f.strip_prefix('b').map(|rest| ('b', rest))
        }
    }) {
        Some(('c', rest)) => {
            let Ok(seq) = rest.parse::<u32>() else {
                return not_found_read(address, budget_tokens);
            };
            let Some(comp) = web
                .composition
                .iter()
                .find(|c| c.object_sha256 == ver.sha256 && c.chunk_seq == seq)
            else {
                return not_found_read(address, budget_tokens);
            };
            (comp.offset as usize, comp.byte_len as usize)
        }
        Some(('b', rest)) => {
            let Some((s_str, e_str)) = rest.split_once("..") else {
                return not_found_read(address, budget_tokens);
            };
            let (Ok(s), Ok(e)) = (s_str.parse::<usize>(), e_str.parse::<usize>()) else {
                return not_found_read(address, budget_tokens);
            };
            (s, e.saturating_sub(s))
        }
        _ => (0, ver.byte_size as usize),
    };

    let citation = format!(
        "ltxp://{}@{}#{}",
        ver.doc_id,
        ver.version_uid,
        hex_prefix4(&ver.sha256)
    );
    let header_tokens = estimate_tokens(citation.len());
    if budget_tokens < header_tokens {
        return AddressReadResult {
            stop_reason: StopReason::BudgetLimit,
            address: address.to_string(),
            sha256: Some(ver.sha256),
            citation: Some(citation),
            superseded: ver.superseded,
            cold: ver.cold,
            bytes: Vec::new(),
            truncated: true,
            tokens_used: header_tokens,
            budget_tokens,
        };
    }

    let max_bytes = budget_tokens
        .saturating_sub(header_tokens)
        .saturating_mul(4);
    let fetch_len = range_len.min(max_bytes);
    let bytes = match reader.read_range(&ver.sha256, range_start, fetch_len, source, limits) {
        ReadOutcome::Found(b) => b,
        _ => Vec::new(),
    };
    let truncated = bytes.len() < range_len && fetch_len < range_len;
    let tokens_used = header_tokens + estimate_tokens(bytes.len());

    AddressReadResult {
        stop_reason: if truncated {
            StopReason::BudgetLimit
        } else {
            StopReason::Complete
        },
        address: address.to_string(),
        sha256: Some(ver.sha256),
        citation: Some(citation),
        superseded: ver.superseded,
        cold: ver.cold,
        bytes,
        truncated,
        tokens_used,
        budget_tokens,
    }
}

/// Options for [`search_atlas`].
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub budget_tokens: usize,
    pub include_cold: bool,
    pub include_superseded: bool,
    pub snippet_bytes: usize,
    pub cursor: Option<String>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            budget_tokens: 1024,
            include_cold: false,
            include_superseded: false,
            snippet_bytes: 160,
            cursor: None,
        }
    }
}

/// One budgeted search match returned by [`search_atlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub doc_id: String,
    pub version_uid: String,
    pub address: String,
    pub sha256: [u8; 32],
    pub superseded: bool,
    pub cold: bool,
    pub match_offset: usize,
    pub snippet: String,
}

/// Result of [`search_atlas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub total_matching: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

/// Exact literal search over the pack, filtered by `allowed_ids`, cold/superseded flags,
/// and `budget_tokens`. Never reports a budget stop as empty/`Complete`.
pub fn search_atlas(
    web: &IndexWeb,
    reader: &mut PackReader,
    literal: &[u8],
    options: &SearchOptions,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> SearchResult {
    let raw_hits = match reader.search(literal, source) {
        Ok(h) => h,
        Err(_) => Vec::new(),
    };
    let hit_set: HashSet<[u8; 32]> = raw_hits.into_iter().collect();

    let mut matching_vers: Vec<&VersionIndexRow> = web
        .versions
        .iter()
        .filter(|v| {
            hit_set.contains(&v.sha256)
                && (options.include_cold || !v.cold)
                && (options.include_superseded || !v.superseded)
                && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
        })
        .collect();
    matching_vers.sort_by(|a, b| {
        a.superseded
            .cmp(&b.superseded)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
            .then_with(|| b.seq_rank.cmp(&a.seq_rank))
    });

    let total_matching = matching_vers.len();
    let start = parse_cursor(options.cursor.as_deref()).min(total_matching);
    let finder = Finder::new(literal);
    let mut hits = Vec::new();
    let mut tokens_used = 0usize;
    let mut stop_reason = StopReason::Complete;
    let mut next_idx = start;

    for v in &matching_vers[start..] {
        let body = match reader.read(&v.sha256, source, limits) {
            ReadOutcome::Found(b) => b,
            _ => continue,
        };
        let match_offset = finder.find(&body).unwrap_or(0);
        let chunk_frag = web
            .composition
            .iter()
            .find(|c| {
                c.object_sha256 == v.sha256
                    && (match_offset as u32) >= c.offset
                    && (match_offset as u32) < c.offset.saturating_add(c.byte_len)
            })
            .map(|c| format!("#c{}", c.chunk_seq))
            .unwrap_or_default();
        let address = format!("{}@{}{}", v.doc_id, v.version_uid, chunk_frag);

        let half = options.snippet_bytes / 2;
        let s_lo = match_offset.saturating_sub(half);
        let s_hi = (match_offset + literal.len() + half).min(body.len());
        let snippet = String::from_utf8_lossy(&body[s_lo..s_hi]).into_owned();
        let cost = estimate_tokens(address.len() + snippet.len() + 24);
        if tokens_used + cost > options.budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        hits.push(SearchHit {
            doc_id: v.doc_id.clone(),
            version_uid: v.version_uid.clone(),
            address,
            sha256: v.sha256,
            superseded: v.superseded,
            cold: v.cold,
            match_offset,
            snippet,
        });
        next_idx += 1;
    }

    let next_cursor = if next_idx < total_matching {
        Some(next_idx.to_string())
    } else {
        None
    };

    SearchResult {
        hits,
        total_matching,
        tokens_used,
        budget_tokens: options.budget_tokens,
        stop_reason,
        next_cursor,
    }
}

/// One directed edge line returned by [`links`] or [`backlinks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkItem {
    pub from_id: String,
    pub to_id: String,
    pub kind: String,
}

/// Result of [`links`] or [`backlinks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinksResult {
    pub items: Vec<LinkItem>,
    pub total_matching: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub next_cursor: Option<String>,
}

fn query_links_dir(
    web: &IndexWeb,
    address: &str,
    outgoing: bool,
    kind: Option<&str>,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> LinksResult {
    if !is_id_allowed(allowed_ids, address) {
        return LinksResult {
            items: Vec::new(),
            total_matching: 0,
            tokens_used: 0,
            budget_tokens,
            stop_reason: StopReason::Complete,
            next_cursor: None,
        };
    }

    let matching: Vec<LinkItem> = web
        .refs
        .iter()
        .filter(|r| {
            let dir_ok = if outgoing {
                r.from_id == address
            } else {
                r.to_id == address
            };
            dir_ok
                && kind.is_none_or(|k| r.kind == k)
                && is_id_allowed(allowed_ids, &r.from_id)
                && is_id_allowed(allowed_ids, &r.to_id)
        })
        .map(|r| LinkItem {
            from_id: r.from_id.clone(),
            to_id: r.to_id.clone(),
            kind: r.kind.clone(),
        })
        .collect();

    let total_matching = matching.len();
    let start = parse_cursor(cursor).min(total_matching);
    let mut items = Vec::new();
    let mut tokens_used = 0usize;
    let mut stop_reason = StopReason::Complete;
    let mut next_idx = start;

    for item in &matching[start..] {
        let cost = estimate_tokens(item.from_id.len() + item.to_id.len() + item.kind.len() + 12);
        if tokens_used + cost > budget_tokens {
            stop_reason = StopReason::BudgetLimit;
            break;
        }
        tokens_used += cost;
        items.push(item.clone());
        next_idx += 1;
    }

    let next_cursor = if next_idx < total_matching {
        Some(next_idx.to_string())
    } else {
        None
    };

    LinksResult {
        items,
        total_matching,
        tokens_used,
        budget_tokens,
        stop_reason,
        next_cursor,
    }
}

/// Outgoing edges from `address` in the host-supplied reference graph, budgeted and authorized.
pub fn links(
    web: &IndexWeb,
    address: &str,
    kind: Option<&str>,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> LinksResult {
    query_links_dir(web, address, true, kind, cursor, budget_tokens, allowed_ids)
}

/// Incoming edges targeting `address` in the host-supplied reference graph, budgeted and authorized.
pub fn backlinks(
    web: &IndexWeb,
    address: &str,
    kind: Option<&str>,
    cursor: Option<&str>,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
) -> LinksResult {
    query_links_dir(
        web,
        address,
        false,
        kind,
        cursor,
        budget_tokens,
        allowed_ids,
    )
}
