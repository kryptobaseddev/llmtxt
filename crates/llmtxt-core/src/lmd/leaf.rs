//! A document is an ordered sequence of independently addressed payloads.
//! Imported text keeps its exact syntax. Native records keep only typed fields.
use super::{BlockIdMap, BlockKind, EditConflict, Reference, scan};
use crate::hash_content;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::HashMap};

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Leaf {
    pub id: String,
    pub sha256: String,
    #[serde(flatten)]
    pub content: LeafContent,
    pub outgoing: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum LeafContent {
    Heading(String),
    Prose(String),
    Code(String),
    Table(String),
    List(String),
    Record(Map<String, Value>),
}

pub(super) const RECORD_OPEN: &str = ":::record\n";
pub(super) const RECORD_CLOSE: &str = "\n:::\n";

pub(super) fn record_text(fields: &Map<String, Value>) -> String {
    format!(
        "{RECORD_OPEN}{}{RECORD_CLOSE}",
        Value::Object(fields.clone())
    )
}

pub(super) fn record_fields(text: &str) -> Option<Map<String, Value>> {
    let json = text.strip_prefix(RECORD_OPEN)?.strip_suffix(RECORD_CLOSE)?;
    let fields = serde_json::from_str(json).ok()?;
    (record_text(&fields) == text).then_some(fields)
}

fn outgoing(r: &Reference<'_>) -> String {
    match r.fragment {
        Some(fragment) => format!("{}#{fragment}", r.address),
        None => r.address.to_owned(),
    }
}

impl Leaf {
    pub fn record(id: String, fields: Map<String, Value>) -> Self {
        let text = record_text(&fields);
        Self {
            id,
            sha256: hash_content(&text),
            outgoing: scan(&text).references.iter().map(outgoing).collect(),
            content: LeafContent::Record(fields),
        }
    }

    pub(super) fn markdown(&self) -> Cow<'_, str> {
        use LeafContent::*;
        match &self.content {
            Record(fields) => Cow::Owned(record_text(fields)),
            Heading(s) | Prose(s) | Code(s) | Table(s) | List(s) => Cow::Borrowed(s),
        }
    }
}

fn content(kind: BlockKind, text: &str) -> LeafContent {
    use LeafContent::*;
    match kind {
        BlockKind::Heading => Heading(text.into()),
        BlockKind::Table => Table(text.into()),
        BlockKind::List => List(text.into()),
        BlockKind::CodeFence | BlockKind::CleoHtml => Code(text.into()),
        BlockKind::Other if text.starts_with("    ") || text.starts_with('\t') => Code(text.into()),
        BlockKind::Component => record_fields(text).map_or_else(|| Prose(text.into()), Record),
        _ => Prose(text.into()),
    }
}

/// Import a complete revision. Every block including separators needs an ID.
/// References belong to the leaf containing the first byte of the occurrence.
pub fn leaves(source: &str, ids: &BlockIdMap) -> Result<Vec<Leaf>, EditConflict> {
    let doc = scan(source);
    ids.validate(source, &doc.blocks)?;
    let names: HashMap<_, _> = ids
        .blocks
        .iter()
        .map(|(id, a)| (a.span.start, id))
        .collect();
    let mut refs = doc.references.into_iter().peekable();
    doc.blocks
        .into_iter()
        .map(|b| {
            let id = names.get(&b.span.start).ok_or(EditConflict::UnknownBlock)?;
            let mut links = Vec::new();
            while let Some(r) = refs.next_if(|r| r.span.start < b.span.end) {
                links.push(outgoing(&r));
            }
            Ok(Leaf {
                id: (*id).clone(),
                sha256: b.sha256,
                content: content(b.kind, &source[b.span]),
                outgoing: links,
            })
        })
        .collect()
}

/// Generate Markdown on demand. Feed the same projection to `render_html`.
pub fn human_view(leaves: &[Leaf]) -> String {
    let mut markdown = String::new();
    for leaf in leaves {
        markdown.push_str(&leaf.markdown());
    }
    markdown
}
