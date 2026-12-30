//! Checked wikilinks carry an immutable version and the exact UTF-8 range
//! of a passage in that version. Nothing here searches a newer document.
use super::{DiagnosticCode, ExpandOptions, Reference, Resolver, Span, expand::Expansion, scan};
use crate::hash_content;
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;

/// An AKB counter must round-trip through a JavaScript safe integer. Digest
/// pins are opaque even when every digit happens to be decimal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum AkbPin<'a> {
    Revision(u64),
    Digest(&'a str),
}

pub(super) fn digest(value: &str) -> bool {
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
        self.revision?;
        pin(self.address)
    }
}

pub(super) fn pin(address: &str) -> Option<AkbPin<'_>> {
    let (base, revision) = address.rsplit_once('@')?;
    if let Some(id) = base.strip_prefix("ref:") {
        return (key(id) && digest(revision)).then_some(AkbPin::Digest(revision));
    }
    let valid = match base.strip_prefix("project:") {
        Some(path) => path
            .split_once('/')
            .is_some_and(|(space, k)| key(space) && key(k)),
        None => key(base),
    };
    valid
        .then(|| counter(revision))
        .flatten()
        .map(AkbPin::Revision)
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
#[derive(Debug, Deserialize)]
pub struct CitationTarget {
    /// Canonical address shared with all aliases, including ordinary resolves.
    pub address: String,
    pub revision: String,
    pub text: String,
    pub state: RevisionState,
}

/// The host selects the digest domain from the record type, never by
/// retrying a failed digest in another domain.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DigestTarget {
    Document(CitationTarget),
    Section {
        /// Canonical address shared with other routes to this section.
        address: String,
        id: String,
        text: String,
        #[serde(default, deserialize_with = "present")]
        title: Option<String>,
        state: RevisionState,
    },
}

/// An absent title is valid, but JSON null is not part of the pinned object.
fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    String::deserialize(value).map(Some)
}

/// AKB section pins hash compact UTF-8 JSON in key order id, text, title.
/// An absent title is omitted. No trailing newline or text normalization.
fn section_digest(id: &str, text: &str, title: Option<&str>) -> String {
    let mut section = serde_json::json!({ "id": id, "text": text });
    if let Some(title) = title {
        section["title"] = title.into();
    }
    hash_content(&section.to_string())
}

impl DigestTarget {
    pub(super) fn address(&self) -> &str {
        match self {
            Self::Document(doc) => &doc.address,
            Self::Section { address, .. } => address,
        }
    }

    pub(super) fn verify(
        self,
        r: &Reference<'_>,
        pin: &str,
    ) -> Result<CitationTarget, DiagnosticCode> {
        match self {
            Self::Document(doc) => {
                if doc.revision != pin {
                    return Err(DiagnosticCode::Missing);
                }
                if hash_content(&doc.text) != pin {
                    return Err(DiagnosticCode::DigestMismatch);
                }
                Ok(doc)
            }
            Self::Section {
                address,
                id,
                text,
                title,
                state,
            } => {
                if id != r.target || section_digest(&id, &text, title.as_deref()) != pin {
                    return Err(DiagnosticCode::DigestMismatch);
                }
                Ok(CitationTarget {
                    address,
                    revision: pin.into(),
                    text,
                    state,
                })
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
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

/// Editor-only checks. Resolve each occurrence separately as the iterator advances.
pub fn check_citations<'a>(
    source: &'a str,
    resolver: &'a dyn Resolver,
) -> impl Iterator<Item = CheckedCitation<'a>> {
    let mut state = Expansion::new(resolver, ExpandOptions::default(), source.len());
    let refs = scan(source).references;
    refs.into_iter().filter_map(move |r| {
        if r.passage.is_none() && !matches!(r.akb_pin(), Some(AkbPin::Digest(_))) {
            return None;
        }
        let (status, text) = match state.lookup(&r) {
            Ok(result) => (result.binding.status, result.text),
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
