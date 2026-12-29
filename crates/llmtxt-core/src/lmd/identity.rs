//! Caller IDs are external to the document. Validate the entire snapshot before
//! using a single anchor, then return a map tied to the edited bytes.
use super::{
    Block, EditConflict, ReferenceKind, Rewrite, SectionEdit, Span, SpanChange, edit, scan,
};
use crate::hash_content;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockAnchor {
    pub span: Span,
    pub sha256: String,
}

impl From<&Block> for BlockAnchor {
    fn from(block: &Block) -> Self {
        Self {
            span: block.span.clone(),
            sha256: block.sha256.clone(),
        }
    }
}

/// Keys are opaque caller IDs. The map can cover a subset of the blocks.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockIdMap {
    pub base_sha256: String,
    pub blocks: BTreeMap<String, BlockAnchor>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TrackedEdit<T> {
    #[serde(flatten)]
    pub edit: T,
    pub preserved: BlockIdMap,
    pub deleted: Vec<String>,
}

impl BlockIdMap {
    pub(super) fn validate(&self, source: &str, blocks: &[Block]) -> Result<(), EditConflict> {
        let current_sha256 = hash_content(source);
        if self.base_sha256 != current_sha256 {
            return Err(EditConflict::BaseMismatch { current_sha256 });
        }
        let mut seen = HashSet::new();
        for (id, anchor) in &self.blocks {
            if !seen.insert(anchor.span.start)
                || !at(blocks, &anchor.span).is_some_and(|b| b.sha256 == anchor.sha256)
            {
                return Err(EditConflict::InvalidIdentity { id: id.clone() });
            }
        }
        Ok(())
    }

    /// A caller-addressed replacement has explicit identity even when the
    /// resulting block is byte-identical to a sibling.
    pub fn edit_block(
        &self,
        source: &str,
        id: &str,
        new_text: &str,
        expected_sha256: &str,
    ) -> Result<TrackedEdit<SectionEdit>, EditConflict> {
        self.validate(source, &scan(source).blocks)?;
        let block = self.blocks.get(id).ok_or(EditConflict::UnknownBlock)?;
        let edit = edit::replace(
            source,
            block.span.clone(),
            block.sha256.clone(),
            new_text,
            expected_sha256,
        )?;
        let change = SpanChange::from(&edit);
        let blocks = scan(&edit.source).blocks;
        let (preserved, deleted) = self.remap(&edit.source, |span| {
            project(span, std::slice::from_ref(&change), &blocks)
        })?;
        Ok(TrackedEdit {
            edit,
            preserved,
            deleted,
        })
    }

    pub fn rewrite_references<K: Borrow<str> + Ord, V: AsRef<str>>(
        &self,
        source: &str,
        mapping: &BTreeMap<K, V>,
    ) -> Result<TrackedEdit<Rewrite>, EditConflict> {
        self.rewrite_references_in(source, ReferenceKind::Link, None, mapping)
    }

    pub fn rewrite_references_in<K: Borrow<str> + Ord, V: AsRef<str>>(
        &self,
        source: &str,
        kind: ReferenceKind,
        scheme: Option<&str>,
        mapping: &BTreeMap<K, V>,
    ) -> Result<TrackedEdit<Rewrite>, EditConflict> {
        let doc = scan(source);
        self.validate(source, &doc.blocks)?;
        self.track_rewrite(edit::rewrite(
            source,
            mapping,
            doc.references,
            kind,
            scheme,
        )?)
    }

    pub(super) fn track_rewrite(
        &self,
        edit: Rewrite,
    ) -> Result<TrackedEdit<Rewrite>, EditConflict> {
        let blocks = scan(&edit.source).blocks;
        let changes = &edit.changes;
        let (preserved, deleted) =
            self.remap(&edit.source, |span| project(span, changes, &blocks))?;
        Ok(TrackedEdit {
            edit,
            preserved,
            deleted,
        })
    }

    pub fn edit_section(
        &self,
        source: &str,
        section_id: &str,
        new_text: &str,
        expected_sha256: &str,
    ) -> Result<TrackedEdit<SectionEdit>, EditConflict> {
        let before = scan(source);
        self.validate(source, &before.blocks)?;
        let section = before
            .sections
            .into_iter()
            .find(|s| s.id.as_ref() == section_id)
            .ok_or(EditConflict::UnknownSection)?;
        let edit = edit::replace_section(source, section, new_text, expected_sha256)?;
        let after = scan(&edit.source);
        let change = SpanChange::from(&edit);
        let unchanged = source == edit.source;
        let moves = section_moves(&before.blocks, &after.blocks, &change);
        let (preserved, deleted) = self.remap(&edit.source, |span| {
            if unchanged {
                return at(&after.blocks, span).map_or(Destination::Ambiguous, Destination::Block);
            }
            if let Some(dest) = moves.get(&span.start) {
                return *dest;
            }
            project(span, std::slice::from_ref(&change), &after.blocks)
        })?;
        Ok(TrackedEdit {
            edit,
            preserved,
            deleted,
        })
    }

    fn remap<'a>(
        &self,
        source: &str,
        mut locate: impl FnMut(&Span) -> Destination<'a>,
    ) -> Result<(Self, Vec<String>), EditConflict> {
        let mut blocks = BTreeMap::new();
        let mut deleted = Vec::new();
        let mut ids = Vec::new();
        for (id, anchor) in &self.blocks {
            match locate(&anchor.span) {
                Destination::Block(block) => {
                    blocks.insert(id.clone(), block.into());
                }
                Destination::Deleted => deleted.push(id.clone()),
                Destination::Ambiguous => ids.push(id.clone()),
            }
        }
        if !ids.is_empty() {
            return Err(EditConflict::Ambiguous { ids });
        }
        Ok((
            Self {
                base_sha256: hash_content(source),
                blocks,
            },
            deleted,
        ))
    }
}

impl From<&SectionEdit> for SpanChange {
    fn from(edit: &SectionEdit) -> Self {
        Self {
            old_span: edit.old_span.clone(),
            new_span: edit.new_span.clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum Destination<'a> {
    Block(&'a Block),
    Deleted,
    Ambiguous,
}

fn at<'a>(blocks: &'a [Block], span: &Span) -> Option<&'a Block> {
    let i = blocks
        .binary_search_by_key(&span.start, |b| b.span.start)
        .ok()?;
    blocks.get(i).filter(|b| b.span == *span)
}

// Project exact edit boundaries. A Markdown split or merge invalidates a
// projected span, even if another block happens to have the same bytes.
fn project<'a>(span: &Span, changes: &[SpanChange], blocks: &'a [Block]) -> Destination<'a> {
    let offset = |pos| {
        let i = changes.partition_point(|c| c.old_span.end <= pos);
        if changes.get(i).is_some_and(|c| c.old_span.start < pos) {
            return None;
        }
        Some(
            changes[..i]
                .last()
                .map_or(pos, |c| c.new_span.end + (pos - c.old_span.end)),
        )
    };
    let (Some(start), Some(end)) = (offset(span.start), offset(span.end)) else {
        return Destination::Ambiguous;
    };
    if start == end {
        return Destination::Deleted;
    }
    at(blocks, &(start..end)).map_or(Destination::Ambiguous, Destination::Block)
}

// A section replacement has no per-block operation log. Match exact, unique
// moves only. Unmatched insertions never inherit a removed block’s ID.
fn section_moves<'a>(
    old: &[Block],
    new: &'a [Block],
    change: &SpanChange,
) -> HashMap<usize, Destination<'a>> {
    fn by_hash<'b>(blocks: &'b [Block], range: &Span) -> HashMap<&'b str, Vec<&'b Block>> {
        let mut groups = HashMap::<&str, Vec<&Block>>::new();
        for b in blocks {
            if range.start <= b.span.start && b.span.end <= range.end {
                groups.entry(&b.sha256).or_default().push(b);
            }
        }
        groups
    }
    let before = by_hash(old, &change.old_span);
    let after = by_hash(new, &change.new_span);
    let mut moves = HashMap::new();
    let mut unmatched = Vec::new();
    // Extra copies or a replacement merged across the section boundary may
    // also be the result of an edit to an otherwise unmatched block.
    let mut extra_candidates = new.iter().any(|b| {
        b.span.start < change.new_span.end
            && change.new_span.start < b.span.end
            && (b.span.start < change.new_span.start || b.span.end > change.new_span.end)
    });
    for (hash, originals) in before {
        if let Some(candidates) = after.get(hash) {
            extra_candidates |= candidates.len() > originals.len();
            let dest = match (originals.as_slice(), candidates.as_slice()) {
                ([_], [b]) => Destination::Block(b),
                _ => Destination::Ambiguous,
            };
            for block in originals {
                moves.insert(block.span.start, dest);
            }
        } else {
            unmatched.extend(originals);
        }
    }
    let dest = if extra_candidates {
        Destination::Ambiguous
    } else {
        Destination::Deleted
    };
    for block in unmatched {
        moves.insert(block.span.start, dest);
    }
    moves
}
