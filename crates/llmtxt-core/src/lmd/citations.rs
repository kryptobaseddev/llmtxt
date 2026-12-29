//! Checked wikilinks carry an immutable version and the exact UTF-8 range
//! of a passage in that version. Nothing here searches a newer document.
use super::{DiagnosticCode, ExpandOptions, Reference, Resolver, Span, expand::Expansion, scan};
use crate::hash_content;
use serde::Serialize;
use std::sync::Arc;

/// An AKB counter must round-trip through a JavaScript safe integer. Digest
/// pins are opaque even when every digit happens to be decimal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AkbPin<'a> {
    Revision(u64),
    Digest(&'a str),
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn decimal(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'))
}

fn counter(value: &str) -> Option<u64> {
    decimal(value)
        .then(|| value.parse().ok())
        .flatten()
        .filter(|n| (1..=9_007_199_254_740_991).contains(n))
}

fn key(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl<'a> Reference<'a> {
    /// Recognize the complete AKB address, without matching a prefix of a
    /// longer key, digest or revision. Generic LMD pins remain separate.
    pub fn akb_pin(&self) -> Option<AkbPin<'a>> {
        let revision = self.revision?;
        match self.scheme {
            Some("ref") if key(self.target) && digest(revision) => Some(AkbPin::Digest(revision)),
            Some("project")
                if self
                    .target
                    .split_once('/')
                    .is_some_and(|(space, k)| key(space) && key(k)) =>
            {
                counter(revision).map(AkbPin::Revision)
            }
            None if key(self.target) => counter(revision).map(AkbPin::Revision),
            _ => None,
        }
    }
}

/// A literal at-sign is valid in ordinary wikilink titles, email addresses
/// and dotted package versions. Reserved namespaces never fall back.
pub(super) fn ordinary_at(base: &str, suffix: &str) -> bool {
    if base.starts_with("ref:") || base.starts_with("project:") || base.contains('@') {
        return false;
    }
    base.is_empty()
        || base.contains(char::is_whitespace)
        || suffix.contains('.') && suffix.split('.').all(|s| !s.is_empty())
        || !suffix.is_empty()
            && !suffix.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '+' | '-'))
            && !digest(suffix)
}

/// Only plain LMD permits symbolic revisions. A malformed numeric pin must
/// never be interpreted as a symbolic or unpinned address.
pub(super) fn valid_revision(base: &str, revision: &str) -> bool {
    if base.is_empty() || base.contains(['@', '[']) || base.contains(char::is_whitespace) {
        return false;
    }
    if let Some(id) = base.strip_prefix("ref:") {
        return key(id) && digest(revision);
    }
    counter(revision).is_some()
        || (revision.len() < 64
            && revision.starts_with(|c: char| c.is_ascii_alphabetic())
            && super::scan::name(revision))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Passage<'a> {
    /// Always UTF-8 bytes in the pinned target, including in a UTF-16 scan.
    pub bytes: Span,
    pub sha256: &'a str,
    /// The suffix and its parts in the citing document (without delimiters).
    pub span: Span,
    pub start_span: Span,
    pub end_span: Span,
    pub sha256_span: Span,
}

impl std::fmt::Display for Passage<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.bytes.start, self.bytes.end, self.sha256)
    }
}

impl<'a> Passage<'a> {
    pub(super) fn parse(raw: &'a str, offset: usize) -> Option<Self> {
        let (start, rest) = raw.split_once(':')?;
        let (end, sha256) = rest.split_once(':')?;
        if !decimal(start) || !decimal(end) || !digest(sha256) {
            return None;
        }
        let bytes = start.parse().ok()?..end.parse().ok()?;
        let start_span = offset..offset + start.len();
        let end_span = start_span.end + 1..start_span.end + 1 + end.len();
        let span = offset..offset + raw.len();
        (!bytes.is_empty()).then_some(Self {
            bytes,
            sha256,
            sha256_span: end_span.end + 1..span.end,
            span,
            start_span,
            end_span,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CiteError {
    InvalidSpan,
    InvalidAddress,
}

/// Pass a scanned block's span, or any nonempty UTF-8 range in the pinned source.
pub fn cite(address: &str, target_source: &str, bytes: Span) -> Result<String, CiteError> {
    let text = target_source
        .get(bytes.clone())
        .filter(|s| !s.is_empty())
        .ok_or(CiteError::InvalidSpan)?;
    if address.chars().take(257).count() > 256 {
        return Err(CiteError::InvalidAddress);
    }
    let token = format!(
        "[[{address}~{}:{}:{}]]",
        bytes.start,
        bytes.end,
        hash_content(text)
    );
    // Reuse the scanner's complete grammar, including the 256-character cap.
    if !matches!(scan(&token).references.as_slice(), [r]
        if r.span == (0..token.len()) && r.address == address && r.passage.is_some())
    {
        return Err(CiteError::InvalidAddress);
    }
    Ok(token)
}

/// Metadata for the revision actually returned by the host. There is no
/// slot for the body of the latest revision or of a successor.
#[derive(Debug)]
pub struct CitationTarget {
    pub revision: String,
    pub text: String,
    pub state: RevisionState,
}

#[derive(Debug)]
pub enum RevisionState {
    Current,
    Changed,
    Replaced { successor: String },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CitationStatus {
    Current,
    Changed,
    Replaced { successor: Arc<str> },
    Missing,
    PassageNotFound,
    DigestMismatch,
    ResolutionLimit,
    ByteLimit,
}

#[derive(Debug, Serialize)]
pub struct CheckedCitation<'a> {
    pub address: &'a str,
    pub span: Span,
    pub status: CitationStatus,
    /// Only the verified passage, including when the pin is outdated.
    pub text: Option<Arc<str>>,
}

/// Stream fingerprinted passages and whole-document digest pins. The
/// bounded cache and all authority decisions expire with this iterator.
pub fn check_citations<'a>(
    source: &'a str,
    resolver: &'a dyn Resolver,
) -> impl Iterator<Item = CheckedCitation<'a>> {
    let mut state = Expansion::new(resolver, ExpandOptions::default(), source.len(), true);
    scan(source).references.into_iter().filter_map(move |r| {
        if r.passage.is_none() && !matches!(r.akb_pin(), Some(AkbPin::Digest(_))) {
            return None;
        }
        let (status, text) = match state.lookup(&r) {
            Ok(result) => (result.status, result.text),
            Err(code) => (
                match code {
                    DiagnosticCode::PassageNotFound => CitationStatus::PassageNotFound,
                    DiagnosticCode::DigestMismatch => CitationStatus::DigestMismatch,
                    DiagnosticCode::ResolutionLimit => CitationStatus::ResolutionLimit,
                    DiagnosticCode::ByteLimit => CitationStatus::ByteLimit,
                    _ => CitationStatus::Missing,
                },
                None,
            ),
        };
        Some(CheckedCitation {
            address: r.address,
            span: r.span,
            status,
            text,
        })
    })
}

/// A candidate from the host's authorized snapshot. The address identifies
/// this particular revision, even when two records have the same subject.
#[derive(Debug)]
pub struct SubjectRecord<'a> {
    pub subject: &'a str,
    pub scope: &'a str,
    pub address: &'a str,
    pub target: &'a CitationTarget,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SubjectLookup<'a> {
    Missing,
    Found {
        address: &'a str,
        revision: &'a str,
        text: &'a str,
    },
    Conflict {
        addresses: Vec<&'a str>,
    },
}

/// Match both keys exactly. Never pick a winner by version or input order.
pub fn lookup_subject<'a>(
    records: &[SubjectRecord<'a>],
    subject: &str,
    scope: &str,
) -> SubjectLookup<'a> {
    let mut live = records.iter().filter(|r| {
        r.subject == subject && r.scope == scope && matches!(r.target.state, RevisionState::Current)
    });
    let Some(first) = live.next() else {
        return SubjectLookup::Missing;
    };
    let Some(second) = live.next() else {
        return SubjectLookup::Found {
            address: first.address,
            revision: &first.target.revision,
            text: &first.target.text,
        };
    };
    let mut addresses = vec![first.address, second.address];
    addresses.extend(live.map(|r| r.address));
    addresses.sort_unstable();
    SubjectLookup::Conflict { addresses }
}
