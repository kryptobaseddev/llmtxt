//! Editable, budgeted projections of the same leaves used by the human view.
use super::handles::{Handles, decode};
use super::leaf::{RECORD_CLOSE, RECORD_OPEN};
use super::scan::{heading_parts, lines, sections};
use super::{
    BlockIdMap, EditConflict, Leaf, LeafContent, Rewrite, Span, SpanChange, TrackedEdit,
    human_view, leaves,
};
use crate::hash_content;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
pub struct AgentViewOptions<'a> {
    pub leaf_ids: Option<&'a [&'a str]>,
    pub section: Option<&'a str>,
    /// Next ordinal in the same selected outline and body, starting at zero.
    pub cursor: usize,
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

// Strings are bare. An initial '=' introduces JSON, doubled for a literal '='.
fn record_cell(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(s) if s.starts_with('=') => format!("={s}").into(),
        Value::String(s) => s.into(),
        other => format!("={other}").into(),
    }
}

fn write_leaf(leaf: &Leaf, handles: &mut Handles, rows: &mut String) -> &'static str {
    let text = leaf.markdown();
    let layout = layout(&leaf.content, &text);
    rows.push_str(layout.kind);
    rows.push('\t');
    handles.encode(&leaf.id, rows);
    for row in layout.rows {
        for field in row {
            rows.push('\t');
            handles.encode(&text[field], rows);
        }
        rows.push('\n');
    }
    layout.kind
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
    outline.extend(body);
    let total = outline.len();
    let outline = outline
        .get(options.cursor..)
        .ok_or(EditConflict::InvalidView)?;
    let mut next = options.cursor;
    let mut fits_with_marker: Option<(usize, usize, usize, String)> = None;
    let mut after_records = false;
    'runs: for run in outline.chunk_by(|&a, &b| {
        matches!((&source[a].content, &source[b].content),
            (LeafContent::Record(x), LeafContent::Record(y)) if !x.is_empty() && x.keys().eq(y.keys()))
    }) {
        let mut counts = HashMap::new();
        if run.len() > 1 {
            for &i in run {
                if let LeafContent::Record(fields) = &source[i].content {
                    for value in fields.values() {
                        *counts.entry(record_cell(value)).or_default() += 1;
                    }
                }
            }
        }
        for (n, &i) in run.iter().enumerate() {
            let leaf = &source[i];
            if n == 0 && after_records {
                rows.push('\n');
            }
            let kind = if run.len() > 1 && let LeafContent::Record(fields) = &leaf.content {
                if n == 0 {
                    rows.push_str("record.id");
                    for key in fields.keys() {
                        rows.push('\t');
                        handles.encode(key, &mut rows);
                    }
                    rows.push('\n');
                }
                handles.encode(&leaf.id, &mut rows);
                for value in fields.values() {
                    rows.push('\t');
                    let cell = record_cell(value);
                    let copies = counts.get(&cell).copied().unwrap_or_default();
                    handles.cell(&cell, copies, &mut rows);
                }
                rows.push('\n');
                "records"
            } else {
                write_leaf(leaf, &mut handles, &mut rows)
            };
            // Don't reserve the marker when the complete response fits.
            let size = rows.len() + handles.header.len() + 66;
            if size > allowed {
                let Some((header, body, hashes, marker)) = fits_with_marker else {
                    return Err(EditConflict::BudgetTooSmall);
                };
                handles.header.truncate(header);
                rows.truncate(body);
                expected.truncate(hashes);
                rows.push_str(&marker);
                expected.push_str(&marker);
                break 'runs;
            }
            expect(&mut expected, i, leaf, kind);
            next += 1;
            if next < total {
                let marker = format!("!cut remaining={} cursor={next}\n", total - next);
                if size + marker.len() <= allowed {
                    fits_with_marker = Some((handles.header.len(), rows.len(), expected.len(), marker));
                }
            }
        }
        after_records = run.len() > 1;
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

fn replace_record(
    leaf: &Leaf,
    columns: &[String],
    row: &str,
    handles: &[&str],
    remaining: &mut usize,
) -> Result<String, EditConflict> {
    let LeafContent::Record(original) = &leaf.content else {
        return Err(EditConflict::InvalidView);
    };
    if original.keys().ne(columns) {
        return Err(EditConflict::InvalidView);
    }
    let mut fields = Map::new();
    let mut cells = row.split('\t');
    for key in columns {
        let raw = cells.next().ok_or(EditConflict::InvalidView)?;
        let cell = decode(raw, handles, remaining)?;
        let value = match cell.strip_prefix('=') {
            None => Value::String(cell),
            Some(s) if s.starts_with('=') => Value::String(s.into()),
            Some(json) => serde_json::from_str(json).map_err(|_| EditConflict::InvalidView)?,
        };
        fields.insert(key.clone(), value);
    }
    if cells.next().is_some() {
        return Err(EditConflict::InvalidView);
    }
    Ok(super::leaf::record_text(&fields))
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
    let mut columns = None;
    while let Some(mut line) = input.next() {
        if line.starts_with("!cut ") && !line.contains('\t') && input.peek().is_none() {
            expected.push_str(line);
            expected.push('\n');
            break;
        }
        if line.is_empty() && columns.take().is_some() {
            continue;
        }
        if columns.is_none()
            && let Some(header) = line.strip_prefix("record.id\t")
        {
            columns = Some(
                header
                    .split('\t')
                    .map(|key| decode(key, &handles, &mut remaining))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            line = input.next().ok_or(EditConflict::InvalidView)?;
        }
        let (kind, row) = if columns.is_some() {
            ("records", line)
        } else {
            line.split_once('\t').ok_or(EditConflict::InvalidView)?
        };
        let (name, first) = row.split_once('\t').ok_or(EditConflict::InvalidView)?;
        let id = decode(name, &handles, &mut remaining)?;
        let &index = names.get(id.as_str()).ok_or(EditConflict::UnknownBlock)?;
        if !seen.insert(index) {
            return Err(EditConflict::Ambiguous { ids: vec![id] });
        }
        let leaf = &doc[index];
        let old = &id_map.blocks[&id].span;
        let text = &base_source[old.clone()];
        let new = if let Some(keys) = &columns {
            replace_record(leaf, keys, first, &handles, &mut remaining)?
        } else {
            let layout = layout(&leaf.content, text);
            if kind != layout.kind {
                return Err(EditConflict::InvalidView);
            }
            replace_fields(text, layout, first, &mut input, &handles, &mut remaining)?
        };
        expect(&mut expected, index, leaf, kind);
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
