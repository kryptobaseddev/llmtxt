//! In-memory edits over source byte ranges. No resolver or storage is involved.
use super::{Component, Reference, ReferenceKind, Section, Span, scan, scan::sections};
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
    MissingSectionNewline,
    InvalidTarget { span: Span },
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
    replace_section(source, section, new_text, expected_sha256)
}

pub(super) fn replace_section(
    source: &str,
    section: Section<'_>,
    new_text: &str,
    expected_sha256: &str,
) -> Result<SectionEdit, EditConflict> {
    if section.sha256 == expected_sha256
        && section.span.end < source.len()
        && !new_text.is_empty()
        && !new_text.ends_with('\n')
    {
        return Err(EditConflict::MissingSectionNewline);
    }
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
    let blocks = scan(source).blocks;
    let block = blocks
        .iter()
        .find(|b| b.id == block_id)
        .ok_or(EditConflict::UnknownBlock)?;
    let ids: Vec<_> = blocks
        .iter()
        .filter(|b| b.sha256 == block.sha256)
        .map(|b| b.id.clone())
        .collect();
    if ids.len() > 1 {
        return Err(EditConflict::Ambiguous { ids });
    }
    replace(
        source,
        block.span.clone(),
        block.sha256.clone(),
        new_text,
        expected_sha256,
    )
}

/// Explicitly choose a complete current block when identical siblings exist.
pub fn edit_block_at(
    source: &str,
    span: Span,
    new_text: &str,
    expected_sha256: &str,
) -> Result<SectionEdit, EditConflict> {
    let block = scan(source)
        .blocks
        .into_iter()
        .find(|b| b.span == span)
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

/// Bare links only. Invalid substitutions leave the entire source unchanged.
/// Use `rewrite_references_in` to inspect the conflict or select another scope.
pub fn rewrite_references<K, V>(source: &str, mapping: &BTreeMap<K, V>) -> Rewrite
where
    K: Borrow<str> + Ord,
    V: AsRef<str>,
{
    rewrite_references_in(source, ReferenceKind::Link, None, mapping).unwrap_or_else(|_| Rewrite {
        source: source.to_owned(),
        changes: Vec::new(),
    })
}

pub fn rewrite_references_in<K: Borrow<str> + Ord, V: AsRef<str>>(
    source: &str,
    kind: ReferenceKind,
    scheme: Option<&str>,
    mapping: &BTreeMap<K, V>,
) -> Result<Rewrite, EditConflict> {
    rewrite(source, mapping, scan(source).references, kind, scheme)
}

pub(super) fn rewrite<K, V>(
    source: &str,
    mapping: &BTreeMap<K, V>,
    refs: Vec<Reference<'_>>,
    kind: ReferenceKind,
    scheme: Option<&str>,
) -> Result<Rewrite, EditConflict>
where
    K: Borrow<str> + Ord,
    V: AsRef<str>,
{
    let mut output = String::with_capacity(source.len());
    let mut changes = Vec::new();
    let mut cursor = 0;
    for r in &refs {
        if r.kind != kind || r.scheme != scheme {
            continue;
        }
        let Some(value) = mapping.get(r.target).map(AsRef::as_ref) else {
            continue;
        };
        if value == r.target {
            continue;
        }
        let old_span = r.target_span.clone();
        if value.is_empty()
            || value.trim() != value
            || value.contains(char::is_control)
            || value.contains(['[', ']', '#', '|', '<', '>', '`', '\\'])
            || value.chars().take(257).count() > 256
        {
            return Err(EditConflict::InvalidTarget { span: old_span });
        }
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
    // Reparse once to catch boundaries, length limits and a target that
    // would introduce a different scheme, pin or Markdown construct.
    if let Some(first) = changes.first() {
        let updated = scan(&output);
        if updated.references.len() != refs.len() {
            return Err(EditConflict::InvalidTarget {
                span: first.old_span.clone(),
            });
        }
        for (old, new) in refs.iter().zip(updated.references) {
            let target = if old.kind == kind && old.scheme == scheme {
                mapping.get(old.target).map_or(old.target, AsRef::as_ref)
            } else {
                old.target
            };
            if new.kind != old.kind
                || new.scheme != old.scheme
                || new.target != target
                || new.revision != old.revision
                || new.fragment != old.fragment
                || new.label != old.label
                || new.view != old.view
                || new.relation != old.relation
            {
                return Err(EditConflict::InvalidTarget {
                    span: old.target_span.clone(),
                });
            }
        }
    }
    Ok(Rewrite {
        source: output,
        changes,
    })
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
