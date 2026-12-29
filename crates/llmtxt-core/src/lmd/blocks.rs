//! Root Markdown ranges interleaved with LMD components and source trivia.
use super::{LmdDoc, Span};
use crate::hash_content;
use pulldown_cmark::{CodeBlockKind, Event, Tag};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BlockKind {
    Paragraph,
    Heading,
    List,
    Table,
    Frontmatter,
    CodeFence,
    Component,
    #[serde(rename = "cleo-html")]
    CleoHtml,
    ThematicBreak,
    BlockQuote,
    HtmlBlock,
    Other,
}

#[derive(Debug, Serialize)]
pub struct Block {
    pub id: String,
    pub kind: BlockKind,
    pub span: Span,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Fence {
    pub span: Span,
    pub opening: Span,
    pub body: Span,
    pub closing: Option<Span>,
}

impl Fence {
    pub(super) fn new(source: &str, span: Span, body_end: usize) -> Self {
        let first = super::scan::lines(&source[span.clone()])
            .next()
            .unwrap_or_default();
        let start = span.start + first.len();
        let end = body_end.clamp(start, span.end);
        Self {
            opening: span.start..start,
            body: start..end,
            closing: (end < span.end).then_some(end..span.end),
            span,
        }
    }
}

pub(super) fn root_kind(event: &Event<'_>) -> Option<BlockKind> {
    use BlockKind::*;
    Some(match event {
        Event::Rule => ThematicBreak,
        Event::Start(tag) => match tag {
            Tag::Paragraph => Paragraph,
            Tag::Heading { .. } => Heading,
            Tag::List(_) => List,
            Tag::Table(_) => Table,
            Tag::BlockQuote(_) => BlockQuote,
            Tag::HtmlBlock => HtmlBlock,
            Tag::CodeBlock(CodeBlockKind::Fenced(_)) => CodeFence,
            _ => Other,
        },
        _ => return None,
    })
}

pub(super) fn partition(source: &str, doc: &LmdDoc<'_>, roots: &[(BlockKind, Span)]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut counts = HashMap::new();
    let mut emit = |kind, span: Span| {
        if span.is_empty() {
            return;
        }
        let sha256 = hash_content(&source[span.clone()]);
        let count = counts.entry(sha256.clone()).or_insert(0usize);
        *count += 1;
        let mut id = format!("b-{sha256}");
        if *count > 1 {
            id.push_str(&format!("~{count}"));
        }
        blocks.push(Block {
            id,
            kind,
            span,
            sha256,
        });
    };

    // CommonMark can parse an entire component and adjacent prose as one
    // paragraph. Clip that paragraph on both sides of the outer component.
    let components = doc
        .components
        .iter()
        .filter(|c| c.parent.is_none())
        .filter_map(|c| {
            let i = roots.partition_point(|(_, r)| r.end <= c.span.start);
            if let Some((BlockKind::List | BlockKind::BlockQuote, r)) = roots.get(i)
                && r.contains(&c.span.start)
            {
                return None;
            }
            let kind = if c.name == "cleo-html" && !source[c.span.clone()].starts_with(":::") {
                BlockKind::CleoHtml
            } else {
                BlockKind::Component
            };
            Some((kind, c.span.clone()))
        });
    let frontmatter = doc
        .frontmatter
        .clone()
        .map(|span| (BlockKind::Frontmatter, span));
    let eof = (BlockKind::Other, source.len()..source.len());
    let mut cursor = 0;
    let mut i = 0;
    for (kind, span) in frontmatter.into_iter().chain(components).chain([eof]) {
        while cursor < span.start {
            while roots.get(i).is_some_and(|(_, r)| r.end <= cursor) {
                i += 1;
            }
            let (md_kind, end) = match roots.get(i) {
                Some((k, r)) if r.start <= cursor => (*k, r.end.min(span.start)),
                Some((_, r)) => (BlockKind::Other, r.start.min(span.start)),
                None => (BlockKind::Other, span.start),
            };
            emit(md_kind, cursor..end);
            cursor = end;
        }
        if cursor < span.end {
            emit(kind, cursor..span.end);
            cursor = span.end;
        }
    }
    blocks
}
