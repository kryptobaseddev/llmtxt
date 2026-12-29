//! Editable, budgeted projections of the same leaves used by the human view.
use super::handles::{Handles, decode};
use super::leaf::{RECORD_CLOSE, RECORD_OPEN};
use super::scan::{heading_parts, lines, sections};
use super::{
    BlockIdMap, EditConflict, Leaf, LeafContent, Rewrite, Span, SpanChange, TrackedEdit,
    human_view, leaves,
};
use crate::hash_content;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
pub struct AgentViewOptions<'a> {
    pub leaf_ids: Option<&'a [&'a str]>,
    pub section: Option<&'a str>,
    pub max_bytes: Option<usize>,
    /// Estimated as ceil(UTF-8 bytes / 4).
    pub max_tokens: Option<usize>,
}

// Field ranges are local to a leaf. Keeping only these ranges writable lets
// the inverse preserve alignment, separators, heading markers and line endings.
struct Layout {
    kind: &'static str,
    rows: Vec<Vec<Span>>,
}

fn layout(content: &LeafContent, text: &str) -> Layout {
    use LeafContent::*;
    let body = text.trim_end_matches(['\r', '\n']);
    let (kind, range) = match content {
        Heading(_) => {
            let (marker, title) = heading_parts(body, 0);
            let tag = match &body[marker] {
                "#" => "h1",
                "##" => "h2",
                "###" => "h3",
                "####" => "h4",
                "#####" => "h5",
                "######" => "h6",
                s if s.starts_with('=') => "h1",
                _ => "h2",
            };
            (tag, title)
        }
        Table(_) => {
            return Layout {
                kind: "table",
                rows: table_rows(text),
            };
        }
        Record(_) => ("record", RECORD_OPEN.len()..text.len() - RECORD_CLOSE.len()),
        Code(_) => ("code", 0..body.len()),
        Prose(_) => ("prose", 0..body.len()),
        List(_) => ("list", 0..body.len()),
    };
    Layout {
        kind,
        rows: vec![vec![range]],
    }
}

fn table_rows(text: &str) -> Vec<Vec<Span>> {
    let mut pos = 0;
    let mut rows = Vec::new();
    for (i, line) in lines(text).enumerate() {
        if i != 1 && !line.trim().is_empty() {
            rows.push(cells(line, pos));
        }
        pos += line.len();
    }
    rows
}

fn cells(line: &str, pos: usize) -> Vec<Span> {
    let start = line.len() - line.trim_start().len();
    let end = line.trim_end().len();
    let mut left = start + usize::from(line[start..].starts_with('|'));
    let mut spans = Vec::new();
    let cell = |a: usize, b: usize| {
        let raw = &line[a..b];
        let at = pos + b - raw.trim_start().len();
        at..at + raw.trim().len()
    };
    for (i, _) in line.match_indices('|') {
        if i >= left && line[..i].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0 {
            spans.push(cell(left, i));
            left = i + 1;
        }
    }
    if left < end || spans.is_empty() {
        spans.push(cell(left, end.max(left)));
    }
    spans
}

// One commitment to all expected full hashes, positions and IDs instead of
// repeating 64 hex characters per leaf. The handle table is read-only too.
fn guard(header: &str, expected: &str) -> String {
    hash_content(&format!("{header}!{expected}"))
}

fn expect(expected: &mut String, index: usize, leaf: &Leaf, tag: &str) {
    expected.push_str(&format!(
        "{index}\t{tag}\t{}\t{}:{}\n",
        leaf.sha256,
        leaf.id.len(),
        leaf.id
    ));
}

/// Emit the selected headings first, then content in source order. A budget
/// admits a whole leaf with all of its new handles, or stops before it.
pub fn agent_view(source: &[Leaf], options: AgentViewOptions<'_>) -> Result<String, EditConflict> {
    let allowed = options
        .max_bytes
        .unwrap_or(usize::MAX)
        .min(options.max_tokens.unwrap_or(usize::MAX).saturating_mul(4));
    let section = options
        .section
        .map(|id| {
            sections(&human_view(source))
                .into_iter()
                .find(|s| s.id.as_ref() == id)
                .map(|s| s.span)
                .ok_or(EditConflict::UnknownSection)
        })
        .transpose()?;
    let mut selected = options
        .leaf_ids
        .map(|ids| ids.iter().copied().collect::<HashSet<_>>());
    let mut seen = HashSet::new();
    let mut offset = 0;
    let mut outline = Vec::new();
    let mut body = Vec::new();
    for (i, leaf) in source.iter().enumerate() {
        if !seen.insert(&leaf.id) {
            return Err(EditConflict::Ambiguous {
                ids: vec![leaf.id.clone()],
            });
        }
        let text = leaf.markdown();
        let inside = section.as_ref().is_none_or(|s| s.contains(&offset));
        offset += text.len();
        if selected
            .as_mut()
            .is_some_and(|ids| !ids.remove(leaf.id.as_str()))
            || !inside
            || text.trim().is_empty()
        {
            continue;
        }
        if matches!(leaf.content, LeafContent::Heading(_)) {
            outline.push(i);
        } else {
            body.push(i);
        }
    }
    if selected.is_some_and(|ids| !ids.is_empty()) {
        return Err(EditConflict::UnknownBlock);
    }

    let mut handles = Handles::default();
    let mut expected = String::new();
    let mut rows = String::new();
    for i in outline.into_iter().chain(body) {
        let leaf = &source[i];
        let text = leaf.markdown();
        let layout = layout(&leaf.content, &text);
        let checkpoint = (handles.header.len(), rows.len());
        rows.push_str(layout.kind);
        rows.push('\t');
        handles.encode(&leaf.id, &mut rows);
        for row in layout.rows {
            for field in row {
                rows.push('\t');
                handles.encode(&text[field], &mut rows);
            }
            rows.push('\n');
        }
        // '!', 64 hex digits, LF.
        if rows.len() + handles.header.len() + 66 > allowed {
            handles.header.truncate(checkpoint.0);
            rows.truncate(checkpoint.1);
            break;
        }
        expect(&mut expected, i, leaf, layout.kind);
    }
    if rows.is_empty() {
        return Ok(String::new());
    }
    let hash = guard(&handles.header, &expected);
    Ok(format!("{}!{hash}\n{rows}", handles.header))
}

fn replace_fields<'a>(
    text: &str,
    layout: Layout,
    first: &'a str,
    lines: &mut impl Iterator<Item = &'a str>,
    handles: &[&str],
    remaining: &mut usize,
) -> Result<String, EditConflict> {
    let mut result = String::new();
    let mut cursor = 0;
    for (i, spans) in layout.rows.iter().enumerate() {
        let row = if i == 0 {
            first
        } else {
            lines
                .next()
                .and_then(|s| s.strip_prefix('\t'))
                .ok_or(EditConflict::InvalidView)?
        };
        let mut fields = row.split('\t');
        for span in spans {
            let value = decode(
                fields.next().ok_or(EditConflict::InvalidView)?,
                handles,
                remaining,
            )?;
            result.push_str(&text[cursor..span.start]);
            result.push_str(&value);
            cursor = span.end;
        }
        if fields.next().is_some() {
            return Err(EditConflict::InvalidView);
        }
    }
    result.push_str(&text[cursor..]);
    if result != text {
        if layout.kind == "record" && super::leaf::record_fields(&result).is_none() {
            return Err(EditConflict::InvalidView);
        }
        if layout.kind == "table"
            && table_rows(&result)
                .iter()
                .map(Vec::len)
                .ne(layout.rows.iter().map(Vec::len))
        {
            return Err(EditConflict::InvalidView);
        }
    }
    Ok(result)
}

/// Verify the original identity map and view controls before committing any
/// field changes. Omitted leaves are never deleted.
pub fn from_agent_view(
    base_source: &str,
    id_map: &BlockIdMap,
    edited_view: &str,
) -> Result<TrackedEdit<Rewrite>, EditConflict> {
    let doc = leaves(base_source, id_map)?;
    let names: HashMap<_, _> = doc
        .iter()
        .enumerate()
        .map(|(i, l)| (l.id.as_str(), i))
        .collect();
    let mut remaining = doc
        .iter()
        .fold(base_source.len(), |n, l| n.saturating_add(l.id.len()))
        .saturating_add(edited_view.len())
        .saturating_add(crate::DEFAULT_MAX_CONTENT_BYTES as usize);
    let mut input = edited_view.split_terminator('\n').peekable();
    let mut handles = Vec::new();
    let mut header_len = 0;
    while let Some(line) = input.next_if(|line| line.starts_with('$')) {
        let (key, raw) = line.split_once('\t').ok_or(EditConflict::InvalidView)?;
        if key != format!("${}", handles.len()) {
            return Err(EditConflict::InvalidView);
        }
        header_len += line.len() + 1;
        handles.push(raw);
    }
    let supplied = input.next().and_then(|s| s.strip_prefix('!'));
    if !edited_view.is_empty() && supplied.is_none() {
        return Err(EditConflict::InvalidView);
    }
    let mut expected = String::new();
    let mut seen = HashSet::new();
    let mut edits = BTreeMap::new();
    while let Some(line) = input.next() {
        let mut parts = line.splitn(3, '\t');
        let kind = parts.next().ok_or(EditConflict::InvalidView)?;
        let id = decode(
            parts.next().ok_or(EditConflict::InvalidView)?,
            &handles,
            &mut remaining,
        )?;
        let first = parts.next().ok_or(EditConflict::InvalidView)?;
        let &index = names.get(id.as_str()).ok_or(EditConflict::UnknownBlock)?;
        if !seen.insert(index) {
            return Err(EditConflict::Ambiguous { ids: vec![id] });
        }
        let leaf = &doc[index];
        let old = &id_map.blocks[&id].span;
        let text = &base_source[old.clone()];
        let layout = layout(&leaf.content, text);
        if kind != layout.kind {
            return Err(EditConflict::InvalidView);
        }
        expect(&mut expected, index, leaf, kind);
        let new = replace_fields(text, layout, first, &mut input, &handles, &mut remaining)?;
        if new != text {
            edits.insert(old.start, (old.clone(), new));
        }
    }
    if let Some(hash) = supplied {
        let current_sha256 = guard(&edited_view[..header_len], &expected);
        if hash != current_sha256 {
            return Err(EditConflict::HashMismatch { current_sha256 });
        }
    }
    let mut source = String::with_capacity(base_source.len());
    let mut cursor = 0;
    let mut changes = Vec::new();
    for (old_span, new) in edits.into_values() {
        source.push_str(&base_source[cursor..old_span.start]);
        let start = source.len();
        source.push_str(&new);
        cursor = old_span.end;
        changes.push(SpanChange {
            old_span,
            new_span: start..source.len(),
        });
    }
    source.push_str(&base_source[cursor..]);
    id_map.track_rewrite(Rewrite { source, changes })
}
