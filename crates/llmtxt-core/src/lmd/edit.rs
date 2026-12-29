//! In-memory edits over source byte ranges. No resolver or storage is involved.
use super::{Component, Reference, Span, scan, scan::sections};
use serde::Serialize;
use std::{borrow::Borrow, collections::BTreeMap};

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SectionEdit {
    pub source: String,
    pub old_span: Span,
    pub new_span: Span,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EditConflict {
    UnknownSection,
    UnknownBlock,
    InvalidView,
    BaseMismatch { current_sha256: String },
    InvalidIdentity { id: String },
    Ambiguous { ids: Vec<String> },
    HashMismatch { current_sha256: String },
}

/// Replace the complete section (including its heading and line endings) only
/// when its exact bytes still match the editor's snapshot.
pub fn edit_section(
    source: &str,
    section_id: &str,
    new_text: &str,
    expected_sha256: &str,
) -> Result<SectionEdit, EditConflict> {
    let section = sections(source)
        .into_iter()
        .find(|s| s.id.as_ref() == section_id)
        .ok_or(EditConflict::UnknownSection)?;
    replace(
        source,
        section.span,
        section.sha256,
        new_text,
        expected_sha256,
    )
}

/// Replace a single scanned block by its revision-local ID.
pub fn edit_block(
    source: &str,
    block_id: &str,
    new_text: &str,
    expected_sha256: &str,
) -> Result<SectionEdit, EditConflict> {
    let block = scan(source)
        .blocks
        .into_iter()
        .find(|b| b.id == block_id)
        .ok_or(EditConflict::UnknownBlock)?;
    replace(source, block.span, block.sha256, new_text, expected_sha256)
}

pub(super) fn replace(
    source: &str,
    old_span: Span,
    current_sha256: String,
    new_text: &str,
    expected_sha256: &str,
) -> Result<SectionEdit, EditConflict> {
    if current_sha256 != expected_sha256 {
        return Err(EditConflict::HashMismatch { current_sha256 });
    }
    let mut source = source.to_owned();
    source.replace_range(old_span.clone(), new_text);
    Ok(SectionEdit {
        source,
        new_span: old_span.start..old_span.start + new_text.len(),
        old_span,
    })
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpanChange {
    pub old_span: Span,
    pub new_span: Span,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Rewrite {
    pub source: String,
    pub changes: Vec<SpanChange>,
}

/// Apply simultaneous, case-sensitive substitutions to the scanner's local
/// targets. A replacement is never scanned again in the same operation.
pub fn rewrite_references<K, V>(source: &str, mapping: &BTreeMap<K, V>) -> Rewrite
where
    K: Borrow<str> + Ord,
    V: AsRef<str>,
{
    rewrite(source, mapping, scan(source).references)
}

pub(super) fn rewrite<K, V>(
    source: &str,
    mapping: &BTreeMap<K, V>,
    refs: Vec<Reference<'_>>,
) -> Rewrite
where
    K: Borrow<str> + Ord,
    V: AsRef<str>,
{
    let mut output = String::with_capacity(source.len());
    let mut changes = Vec::new();
    let mut cursor = 0;
    for r in refs {
        let Some(value) = mapping.get(r.target).map(AsRef::as_ref) else {
            continue;
        };
        if value == r.target {
            continue;
        }
        let old_span = r.target_span;
        output.push_str(&source[cursor..old_span.start]);
        let start = output.len();
        output.push_str(value);
        cursor = old_span.end;
        changes.push(SpanChange {
            old_span,
            new_span: start..output.len(),
        });
    }
    output.push_str(&source[cursor..]);
    Rewrite {
        source: output,
        changes,
    }
}

#[derive(Debug, Serialize)]
pub struct Provenance {
    pub sha256: String,
    pub bytes: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentManifest<'a> {
    pub components: Vec<Component<'a>>,
    pub unresolved_references: Vec<Reference<'a>>,
    pub provenance: Provenance,
}

/// Pages can inspect declarations and their original source locations without
/// executing components, following references or evaluating a query.
pub fn component_manifest(source: &str) -> ComponentManifest<'_> {
    let doc = scan(source);
    ComponentManifest {
        components: doc.components,
        unresolved_references: doc.references,
        provenance: Provenance {
            sha256: crate::hash_content(source),
            bytes: source.len(),
        },
    }
}
