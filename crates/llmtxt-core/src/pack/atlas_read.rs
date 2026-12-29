//! Address reads, budgeted literal search, and forward/reverse link traversal for [`crate::pack::atlas`] (T875 / T876).
//!
//! Strict non-silent failure invariants (T876 AC2):
//! - Any unrecognized or unresolvable `#fragment` (`#h-...`, `#^...`, out-of-range `#cN`, invalid `#b...`)
//!   returns `StopReason::NotFound` — NEVER falls back to returning the whole document.
//! - Any failed pack read (`Corrupt`, `Incomplete`, `ExternalNeeded`) returns `StopReason::Error`
//!   with `error: Some(...)` — NEVER `StopReason::Complete` with empty bytes.
//! - Any failed search or hit read in `search_atlas` returns `StopReason::Error` — NEVER swallows
//!   errors into zero hits marked `Complete`.

use crate::pack::atlas::{
    StopReason, TargetMatch, estimate_tokens, hex_prefix4, is_allowed, is_id_allowed, parse_cursor,
    resolve_document, resolve_version_by_doc_and_ver,
};
use crate::pack::chunk::ChunkRef;
use crate::pack::error::{Limits, PackError, ReadOutcome, sha256_bytes};
use crate::pack::index_web::{IndexWeb, VersionIndexRow};
use crate::pack::reader::PackReader;
use crate::pack::stage::Source;
use memchr::memmem::Finder;
use std::collections::HashSet;

/// Result of [`read_address`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressReadResult {
    pub stop_reason: StopReason,
    pub error: Option<String>,
    pub ambiguous_candidates: Vec<String>,
    pub index_complete: bool,
    pub address: String,
    /// Exact SHA-256 of the addressed document, section, heading, or block bytes.
    pub sha256: Option<[u8; 32]>,
    /// Exact SHA-256 of the containing document version.
    pub doc_sha256: Option<[u8; 32]>,
    pub citation: Option<String>,
    pub superseded: bool,
    pub cold: bool,
    pub bytes: Vec<u8>,
    pub truncated: bool,
    pub tokens_used: usize,
    pub budget_tokens: usize,
}

fn not_found_read(address: &str, budget_tokens: usize, index_complete: bool) -> AddressReadResult {
    AddressReadResult {
        stop_reason: StopReason::NotFound,
        error: None,
        ambiguous_candidates: Vec::new(),
        index_complete,
        address: address.to_string(),
        sha256: None,
        doc_sha256: None,
        citation: None,
        superseded: false,
        cold: false,
        bytes: Vec::new(),
        truncated: false,
        tokens_used: 0,
        budget_tokens,
    }
}

fn ambiguous_read(
    address: &str,
    candidates: Vec<String>,
    budget_tokens: usize,
    index_complete: bool,
) -> AddressReadResult {
    let msg = format!(
        "ambiguous address '{address}': matches {}",
        candidates.join(", ")
    );
    AddressReadResult {
        stop_reason: StopReason::Ambiguous,
        error: Some(msg),
        ambiguous_candidates: candidates,
        index_complete,
        address: address.to_string(),
        sha256: None,
        doc_sha256: None,
        citation: None,
        superseded: false,
        cold: false,
        bytes: Vec::new(),
        truncated: false,
        tokens_used: 0,
        budget_tokens,
    }
}

fn error_read(
    address: &str,
    ver: &VersionIndexRow,
    citation: String,
    header_tokens: usize,
    budget_tokens: usize,
    index_complete: bool,
    msg: String,
) -> AddressReadResult {
    AddressReadResult {
        stop_reason: StopReason::Error,
        error: Some(msg),
        ambiguous_candidates: Vec::new(),
        index_complete,
        address: address.to_string(),
        sha256: None,
        doc_sha256: Some(ver.sha256),
        citation: Some(citation),
        superseded: ver.superseded,
        cold: ver.cold,
        bytes: Vec::new(),
        truncated: false,
        tokens_used: header_tokens,
        budget_tokens,
    }
}

fn heading_slug(title: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for c in title.to_lowercase().chars() {
        if c.is_alphanumeric() {
            if separator {
                out.push('-');
            }
            out.push(c);
            separator = false;
        } else {
            separator = !out.is_empty();
        }
    }
    out
}

/// Resolve structural Markdown / LMD fragments (`#h-<slug>`, `#^<block_id>`, `#b<idx>`,
/// `#s<idx_or_id>`) against UTF-8 document text using [`crate::lmd::scan`].
///
/// Returns `None` when the fragment does not match any section, heading, or block — never falls
/// back to returning the whole document.
fn resolve_lmd_fragment(text: &str, frag: &str) -> Option<(usize, usize)> {
    let doc = crate::lmd::scan(text);

    // 1. Heading address: `#h-<slug>` (returns heading + body until next heading of <= level)
    if let Some(target_slug) = frag.strip_prefix("h-") {
        if target_slug.is_empty() {
            return None;
        }
        let target_norm = heading_slug(target_slug);
        for (i, heading) in doc.headings.iter().enumerate() {
            if heading_slug(heading.title) == target_norm || heading.title == target_slug {
                let end = doc.headings[i + 1..]
                    .iter()
                    .find(|next| next.level <= heading.level)
                    .map_or(text.len(), |next| next.span.start);
                return Some((heading.span.start, end.saturating_sub(heading.span.start)));
            }
        }
        return None;
    }

    // 2. Explicit LMD block anchor: `#^<block_id>`
    if let Some(bid) = frag.strip_prefix('^') {
        if bid.is_empty() {
            return None;
        }
        return doc
            .block_ids
            .iter()
            .find(|b| b.id == bid)
            .map(|b| (b.block.start, b.block.end.saturating_sub(b.block.start)));
    }

    // 3. Top-level block index (`#b<idx>`, distinct from `#b<start>..<end>`) or LMD block id (`#b-<sha>`)
    if let Some(blk) = doc.blocks.iter().find(|b| b.id == frag) {
        return Some((blk.span.start, blk.span.end.saturating_sub(blk.span.start)));
    }
    if let Some(rest) = frag.strip_prefix('b')
        && !rest.contains("..")
    {
        let idx = rest.parse::<usize>().ok()?;
        let blk = doc.blocks.get(idx)?;
        return Some((blk.span.start, blk.span.end.saturating_sub(blk.span.start)));
    }

    // 4. LMD section id or 0-based section index: `#s<idx>`, `#s-<id>`, or exact `section.id`
    if let Some(sec) = doc.sections.iter().find(|s| s.id.as_ref() == frag) {
        return Some((sec.span.start, sec.span.end.saturating_sub(sec.span.start)));
    }
    if let Some(rest) = frag.strip_prefix("s-")
        && let Some(sec) = doc.sections.iter().find(|s| s.id.as_ref() == rest)
    {
        return Some((sec.span.start, sec.span.end.saturating_sub(sec.span.start)));
    }
    if let Some(rest) = frag.strip_prefix('s')
        && let Ok(idx) = rest.parse::<usize>()
        && let Some(sec) = doc.sections.get(idx)
    {
        return Some((sec.span.start, sec.span.end.saturating_sub(sec.span.start)));
    }

    None
}

/// Resolve chunk `seq`'s `(byte_offset, byte_len)` either from `IndexWeb.composition` or directly
/// from `PackReader`'s chunk table when `composition` is head-only/minimal.
///
/// Propagates pack/object-table corruption as `Err(PackError)` rather than conflating it with
/// `Ok(None)` (`NotFound`).
fn resolve_chunk_span(
    web: &IndexWeb,
    reader: &mut PackReader,
    sha256: &[u8; 32],
    seq: u32,
) -> Result<Option<(usize, usize)>, PackError> {
    if let Some(comp) = web
        .composition
        .iter()
        .find(|c| c.object_sha256 == *sha256 && c.chunk_seq == seq)
    {
        return Ok(Some((comp.byte_offset as usize, comp.byte_len as usize)));
    }
    // Fallback to PackReader's chunk recipe (supports Minimal/Default profiles on historical versions!)
    let obj = match reader.object_row(sha256) {
        Ok(o) => o,
        Err(PackError::ObjectNotFound(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(slice) = obj.slice_chunks.first() else {
        return Ok(None);
    };
    let mut off = 0usize;
    for (idx, cr) in slice.iter().enumerate() {
        let len = match *cr {
            ChunkRef::Local(cid) => {
                let loc = reader
                    .chunks
                    .get(cid as usize)
                    .ok_or(PackError::OutOfRangeOrdinal("composition chunk_id"))?;
                if loc.decoded_len > 0 {
                    loc.decoded_len as usize
                } else {
                    loc.len as usize
                }
            }
            ChunkRef::BorrowedExternal { len, .. } => len as usize,
        };
        if idx as u32 == seq {
            return Ok(Some((off, len)));
        }
        off = off.saturating_add(len);
    }
    Ok(None)
}

/// Read exact bytes for an address (`<doc_id>`, `<doc_id>@<ver>`, `<doc_id>@<ver>#c<seq>`,
/// `<doc_id>@<ver>#b<start>..<end>`, or `<64-hex-sha256>`), honoring `allowed_ids` & `budget_tokens`.
///
/// Any unrecognized or unresolvable `#fragment` returns [`StopReason::NotFound`].
/// Any ambiguous bare slug returns [`StopReason::Ambiguous`] with `ambiguous_candidates`.
/// Any failed pack read or corrupt chunk metadata returns [`StopReason::Error`].
pub fn read_address(
    web: &IndexWeb,
    reader: &mut PackReader,
    address: &str,
    budget_tokens: usize,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> AddressReadResult {
    if web.pack_digest != reader.pack_digest() {
        return AddressReadResult {
            stop_reason: StopReason::Error,
            error: Some(format!(
                "index pack_digest mismatch: index={} pack={}",
                hex::encode(web.pack_digest),
                hex::encode(reader.pack_digest())
            )),
            ambiguous_candidates: Vec::new(),
            index_complete: web.complete,
            address: address.to_string(),
            sha256: None,
            doc_sha256: None,
            citation: None,
            superseded: false,
            cold: false,
            bytes: Vec::new(),
            truncated: false,
            tokens_used: 0,
            budget_tokens,
        };
    }
    let (base, frag) = match address.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (address, None),
    };
    let (doc_part, ver_part) = match base.split_once('@') {
        Some((d, v)) => (d, Some(v)),
        None => (base, None),
    };

    let target_match: TargetMatch<'_, VersionIndexRow> = if let Some(vuid) = ver_part {
        resolve_version_by_doc_and_ver(web, doc_part, vuid, allowed_ids)
    } else {
        match resolve_document(web, doc_part, allowed_ids) {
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
                let mut hits: Vec<&VersionIndexRow> = web
                    .versions
                    .iter()
                    .filter(|v| {
                        hex::encode(v.sha256) == doc_part
                            && is_allowed(allowed_ids, &v.doc_id, &v.sha256)
                    })
                    .collect();
                match hits.len() {
                    0 => TargetMatch::NotFound,
                    1 => TargetMatch::Unique(hits.remove(0)),
                    _ => {
                        let mut cands: Vec<String> = hits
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

    let ver = match target_match {
        TargetMatch::Unique(v) => v,
        TargetMatch::NotFound => return not_found_read(address, budget_tokens, web.complete),
        TargetMatch::Ambiguous(cands) => {
            return ambiguous_read(address, cands, budget_tokens, web.complete);
        }
    };

    let citation = format!(
        "ltxp://{}@{}#{}",
        ver.doc_id,
        ver.version_uid,
        hex_prefix4(&ver.sha256)
    );
    let header_tokens = estimate_tokens(citation.len());

    // Resolve byte range strictly from fragment:
    // - `#c<seq>` -> chunk span (indexed or fallback via PackReader)
    // - `#b<start>..<end>` -> byte range
    // - `#h-<slug>`, `#^<block_id>`, `#b<idx>`, `#s<idx_or_id>` -> LMD heading/block/section span
    // ANY unknown or unresolvable fragment -> NotFound (never falls back to whole document).
    // ANY corrupt object_row / pack read failure -> Error.
    let mut preloaded_doc: Option<Vec<u8>> = None;
    let (range_start, range_len) = match frag {
        None => (0, ver.byte_size as usize),
        Some(f) => {
            if let Some(rest) = f.strip_prefix('c') {
                let Ok(seq) = rest.parse::<u32>() else {
                    return not_found_read(address, budget_tokens, web.complete);
                };
                match resolve_chunk_span(web, reader, &ver.sha256, seq) {
                    Ok(Some((s, l))) => (s, l),
                    Ok(None) => return not_found_read(address, budget_tokens, web.complete),
                    Err(err) => {
                        return error_read(
                            address,
                            ver,
                            citation,
                            header_tokens,
                            budget_tokens,
                            web.complete,
                            format!("corrupt chunk metadata for #c{seq}: {err}"),
                        );
                    }
                }
            } else if let Some(rest) = f.strip_prefix('b')
                && rest.contains("..")
            {
                let Some((s_str, e_str)) = rest.split_once("..") else {
                    return not_found_read(address, budget_tokens, web.complete);
                };
                let (Ok(s), Ok(e)) = (s_str.parse::<usize>(), e_str.parse::<usize>()) else {
                    return not_found_read(address, budget_tokens, web.complete);
                };
                if e < s || (s as u64) > ver.byte_size {
                    return not_found_read(address, budget_tokens, web.complete);
                }
                let clamped_end = e.min(ver.byte_size as usize);
                (s, clamped_end - s)
            } else {
                // Structural Markdown / LMD address (`#h-...`, `#^...`, `#b<idx>`, `#s...`)
                let full_bytes = match reader.read(&ver.sha256, source, limits) {
                    ReadOutcome::Found(b) => b,
                    ReadOutcome::Absent => {
                        return not_found_read(address, budget_tokens, web.complete);
                    }
                    ReadOutcome::Corrupt(msg) => {
                        return error_read(
                            address,
                            ver,
                            citation,
                            header_tokens,
                            budget_tokens,
                            web.complete,
                            format!("corrupt: {msg}"),
                        );
                    }
                    ReadOutcome::Incomplete(msg) => {
                        return error_read(
                            address,
                            ver,
                            citation,
                            header_tokens,
                            budget_tokens,
                            web.complete,
                            format!("incomplete: {msg}"),
                        );
                    }
                    ReadOutcome::ExternalNeeded { kind, reason } => {
                        return error_read(
                            address,
                            ver,
                            citation,
                            header_tokens,
                            budget_tokens,
                            web.complete,
                            format!("external source needed ({kind}): {reason}"),
                        );
                    }
                };
                let Ok(text) = std::str::from_utf8(&full_bytes) else {
                    return not_found_read(address, budget_tokens, web.complete);
                };
                let Some((s, l)) = resolve_lmd_fragment(text, f) else {
                    return not_found_read(address, budget_tokens, web.complete);
                };
                preloaded_doc = Some(full_bytes);
                (s, l)
            }
        }
    };

    if budget_tokens < header_tokens {
        return AddressReadResult {
            stop_reason: StopReason::BudgetLimit,
            error: None,
            ambiguous_candidates: Vec::new(),
            index_complete: web.complete,
            address: address.to_string(),
            sha256: if frag.is_none() {
                Some(ver.sha256)
            } else {
                None
            },
            doc_sha256: Some(ver.sha256),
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
    let (bytes, addr_sha256) = if let Some(full_doc) = preloaded_doc {
        let span_end = range_start.saturating_add(range_len).min(full_doc.len());
        let span_slice = &full_doc[range_start.min(span_end)..span_end];
        let full_span_sha = sha256_bytes(span_slice);
        let out_bytes = span_slice[..fetch_len.min(span_slice.len())].to_vec();
        (out_bytes, full_span_sha)
    } else {
        let b = match reader.read_range(&ver.sha256, range_start, fetch_len, source, limits) {
            ReadOutcome::Found(b) => b,
            ReadOutcome::Absent => return not_found_read(address, budget_tokens, web.complete),
            ReadOutcome::Corrupt(msg) => {
                return error_read(
                    address,
                    ver,
                    citation,
                    header_tokens,
                    budget_tokens,
                    web.complete,
                    format!("corrupt: {msg}"),
                );
            }
            ReadOutcome::Incomplete(msg) => {
                return error_read(
                    address,
                    ver,
                    citation,
                    header_tokens,
                    budget_tokens,
                    web.complete,
                    format!("incomplete: {msg}"),
                );
            }
            ReadOutcome::ExternalNeeded { kind, reason } => {
                return error_read(
                    address,
                    ver,
                    citation,
                    header_tokens,
                    budget_tokens,
                    web.complete,
                    format!("external source needed ({kind}): {reason}"),
                );
            }
        };
        let sha = if frag.is_none() {
            ver.sha256
        } else {
            sha256_bytes(&b)
        };
        (b, sha)
    };
    let truncated = bytes.len() < range_len && fetch_len < range_len;
    let tokens_used = header_tokens + estimate_tokens(bytes.len());

    AddressReadResult {
        stop_reason: if truncated {
            StopReason::BudgetLimit
        } else {
            StopReason::Complete
        },
        error: None,
        ambiguous_candidates: Vec::new(),
        index_complete: web.complete,
        address: address.to_string(),
        sha256: Some(addr_sha256),
        doc_sha256: Some(ver.sha256),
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
    pub index_complete: bool,
    pub hits: Vec<SearchHit>,
    pub total_matching: usize,
    pub tokens_used: usize,
    pub budget_tokens: usize,
    pub stop_reason: StopReason,
    pub error: Option<String>,
    pub next_cursor: Option<String>,
}

/// Exact literal search over the pack, filtered by `allowed_ids`, cold/superseded flags,
/// and `budget_tokens`. Never reports a budget stop or reader error as empty/`Complete`.
pub fn search_atlas(
    web: &IndexWeb,
    reader: &mut PackReader,
    literal: &[u8],
    options: &SearchOptions,
    allowed_ids: Option<&HashSet<String>>,
    source: Option<&dyn Source>,
    limits: &Limits,
) -> SearchResult {
    if web.pack_digest != reader.pack_digest() {
        return SearchResult {
            index_complete: web.complete,
            hits: Vec::new(),
            total_matching: 0,
            tokens_used: 0,
            budget_tokens: options.budget_tokens,
            stop_reason: StopReason::Error,
            error: Some(format!(
                "index pack_digest mismatch: index={} pack={}",
                hex::encode(web.pack_digest),
                hex::encode(reader.pack_digest())
            )),
            next_cursor: None,
        };
    }
    let raw_hits = match reader.search(literal, source) {
        Ok(h) => h,
        Err(err) => {
            return SearchResult {
                index_complete: web.complete,
                hits: Vec::new(),
                total_matching: 0,
                tokens_used: 0,
                budget_tokens: options.budget_tokens,
                stop_reason: StopReason::Error,
                error: Some(err.to_string()),
                next_cursor: None,
            };
        }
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
            other => {
                return SearchResult {
                    index_complete: web.complete,
                    hits,
                    total_matching,
                    tokens_used,
                    budget_tokens: options.budget_tokens,
                    stop_reason: StopReason::Error,
                    error: Some(format!("failed to read search hit {}: {other:?}", v.doc_id)),
                    next_cursor: None,
                };
            }
        };
        let match_offset = finder.find(&body).unwrap_or(0);
        let chunk_frag = web
            .composition
            .iter()
            .find(|c| {
                c.object_sha256 == v.sha256
                    && (match_offset as u32) >= c.byte_offset
                    && (match_offset as u32) < c.byte_offset.saturating_add(c.byte_len)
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
        index_complete: web.complete,
        hits,
        total_matching,
        tokens_used,
        budget_tokens: options.budget_tokens,
        stop_reason,
        error: None,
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
    pub index_complete: bool,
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
            index_complete: web.complete,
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
        index_complete: web.complete,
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
