//! Linked Markdown v1. Spans are half-open UTF-8 byte ranges in the original
//! source. Lines are one-based. Malformed extensions remain ordinary Markdown.

mod address;
mod agent;
mod blocks;
mod citations;
mod corpus;
mod edit;
mod expand;
mod handles;
mod html;
mod identity;
mod leaf;
mod offsets;
mod reference;
mod scan;
#[cfg(feature = "wasm")]
pub mod wasm;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

#[cfg(feature = "pack")]
pub(crate) use address::resolve_fragment;
pub use agent::{AgentViewOptions, agent_view, from_agent_view};
pub use blocks::{Block, BlockKind, Fence};
pub use citations::{
    AkbPin, CheckedCitation, CitationStatus, CitationTarget, CiteError, DigestTarget, Passage,
    RevisionState, SubjectLookup, SubjectRecord, check_citations, cite, lookup_subject,
};
pub use corpus::{Edge, LinkGraph, graph, map, read, reader_graph, reader_map};
pub use edit::{
    ComponentManifest, EditConflict, Provenance, Rewrite, SectionEdit, SpanChange,
    component_manifest, edit_block, edit_block_at, edit_section, rewrite_references,
    rewrite_references_in,
};
pub use expand::{
    Check, ExpandOptions, Expanded, ImmutableSource, Resolution, Resolver, Source, SourceKey, View,
    expand,
};
pub use html::{RenderOptions, Rendered, TocEntry, render_html};
pub use identity::{BlockAnchor, BlockIdMap, TrackedEdit};
pub use leaf::{Leaf, LeafContent, human_view, leaves};
pub use offsets::scan_utf16;
pub use scan::scan;

pub type Span = Range<usize>;

/// Sections and top-level blocks independently partition the input, including line endings.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LmdDoc<'a> {
    pub frontmatter: Option<Span>,
    pub sections: Vec<Section<'a>>,
    pub blocks: Vec<Block>,
    pub fences: Vec<Fence>,
    pub headings: Vec<Heading<'a>>,
    pub references: Vec<Reference<'a>>,
    pub block_ids: Vec<BlockId<'a>>,
    pub components: Vec<Component<'a>>,
    pub first_paragraph: Option<Span>,
}

#[derive(Debug, Serialize)]
pub struct Section<'a> {
    pub id: Arc<str>,
    pub sha256: String,
    pub title: &'a str,
    pub span: Span,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Heading<'a> {
    pub title: &'a str,
    pub level: u8,
    pub section_id: Arc<str>,
    pub marker_span: Span,
    pub text_span: Span,
    pub span: Span,
    pub line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReferenceKind {
    Link,
    Embed,
    Relation,
    Mention,
    Tag,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reference<'a> {
    pub kind: ReferenceKind,
    /// Includes any scheme and revision, or the leading @ or # for prose references.
    pub address: &'a str,
    pub scheme: Option<&'a str>,
    /// Local target without the scheme, revision, or mention/tag prefix.
    pub target: &'a str,
    pub revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage<'a>>,
    /// Heading or section id, or a block id including its leading caret.
    pub fragment: Option<&'a str>,
    pub label: Option<&'a str>,
    pub view: Option<&'a str>,
    pub relation: Option<&'a str>,
    pub target_span: Span,
    pub fragment_span: Option<Span>,
    pub revision_span: Option<Span>,
    pub label_span: Option<Span>,
    pub view_span: Option<Span>,
    pub span: Span,
    pub line: usize,
}

#[derive(Debug, Serialize)]
pub struct BlockId<'a> {
    pub id: &'a str,
    /// The marker, including its caret.
    pub span: Span,
    /// The addressed text, without the marker.
    pub block: Span,
    pub line: usize,
}

#[derive(Debug, Serialize)]
pub struct Component<'a> {
    pub name: &'a str,
    pub attributes: BTreeMap<&'a str, String>,
    /// Index in the document's component list, in opening-fence order.
    pub parent: Option<usize>,
    pub span: Span,
    pub opening: Span,
    pub body: Span,
    pub closing: Option<Span>,
    pub line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticCode {
    Missing,
    PassageNotFound,
    DigestMismatch,
    DuplicateBlockId,
    ResolutionLimit,
    UnsafeUrl,
    Cycle,
    DepthLimit,
    EmbedLimit,
    ByteLimit,
    UnknownView,
    ZeroWidth,
    BidiControl,
    UnexpectedBom,
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub code: DiagnosticCode,
    /// Canonical address for diagnostics inside expanded documents.
    pub address: Option<Arc<str>>,
    pub span: Span,
    pub line: usize,
}

/// Report hidden characters anywhere in the source without rewriting it.
pub fn lint(source: &str) -> Vec<Diagnostic> {
    let mut line = 1;
    let mut diagnostics = Vec::new();
    for (start, c) in source.char_indices() {
        let code = match c {
            '\r' if source.as_bytes().get(start + 1) == Some(&b'\n') => continue,
            '\n' | '\r' => {
                line += 1;
                continue;
            }
            '\u{feff}' if start != 0 => DiagnosticCode::UnexpectedBom,
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => DiagnosticCode::BidiControl,
            '\u{034f}' | '\u{180e}' | '\u{200b}'..='\u{200d}' | '\u{2060}'..='\u{2064}' => {
                DiagnosticCode::ZeroWidth
            }
            _ => continue,
        };
        diagnostics.push(Diagnostic {
            code,
            address: None,
            span: start..start + c.len_utf8(),
            line,
        });
    }
    diagnostics
}

#[cfg(test)]
mod agent_tests;
#[cfg(test)]
mod citation_tests;
#[cfg(test)]
mod edit_review;
#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod html_tests;
#[cfg(test)]
mod tests;
