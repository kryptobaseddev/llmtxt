use super::{BlockId, Component, Heading, LmdDoc, Reference, ReferenceKind, Section, Span};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use pulldown_cmark::{Event, Options, Parser, Tag};
use std::collections::{BTreeMap, HashMap};

/// Scan without normalizing or copying the original Markdown.
pub fn scan(source: &str) -> LmdDoc<'_> {
    let start = source
        .strip_prefix('\u{feff}')
        .map_or(0, |_| '\u{feff}'.len_utf8());
    let frontmatter = frontmatter(&source[start..]).map(|len| start..start + len);
    let body = frontmatter.as_ref().map_or(start, |span| span.end);
    let mut doc = LmdDoc {
        frontmatter,
        sections: sections(source),
        ..LmdDoc::default()
    };
    let markdown = Markdown::parse(source, body);
    let mut headings = markdown.headings.into_iter().peekable();
    let mut stack = Vec::new();
    let mut fences = Vec::new();
    let mut offset = 0;
    for (index, raw) in source.split_inclusive('\n').enumerate() {
        let line = index + 1;
        let from = offset.max(body);
        offset += raw.len();
        if from >= offset {
            continue;
        }
        let text = source[from..offset].trim_end_matches(['\r', '\n']);
        while let Some((span, level)) = headings.next_if(|(span, _)| span.start < offset) {
            let section = doc.sections.partition_point(|s| s.span.end <= span.start);
            if let Some(section) = doc.sections.get(section) {
                let heading = source[span.clone()].trim_end_matches(['\r', '\n']);
                doc.headings.push(Heading {
                    title: heading_title(heading),
                    level,
                    section_id: section.id.clone(),
                    span: span.start..span.start + heading.len(),
                    line,
                });
            }
        }

        let skip = markdown.opaque.partition_point(|s| s.end <= from);
        let opaque = &markdown.opaque[skip..];
        if !opaque.first().is_some_and(|s| s.start <= from)
            && component(text, from, offset, line, &mut doc.components, &mut stack)
        {
            fences.push(from..offset);
            continue;
        }
        let end = from + text.len();
        let mut cursor = from;
        for span in opaque.iter().take_while(|s| s.start < end) {
            if cursor < span.start {
                references(source, cursor..span.start, from, line, &mut doc.references);
            }
            cursor = span.end;
        }
        if cursor < end {
            references(source, cursor..end, from, line, &mut doc.references);
            if let Some(block) = block_id(source, from..end, cursor, line) {
                doc.block_ids.push(block);
            }
        }
    }
    // A component without a closing fence extends to EOF.
    for (_, index) in stack {
        doc.components[index].span.end = source.len();
        doc.components[index].body.end = source.len();
    }
    let paragraphs = split_paragraphs(markdown.paragraphs, fences);
    doc.first_paragraph = paragraphs.first().cloned();
    doc.block_ids
        .retain_mut(|id| address_block(source, id, &paragraphs));
    doc
}

// CommonMark treats LMD fences as paragraph text. Split only at recognized
// fences so summaries and block addresses stay inside the component body.
fn split_paragraphs(paragraphs: Vec<Span>, fences: Vec<Span>) -> Vec<Span> {
    if fences.is_empty() {
        return paragraphs;
    }
    let mut fences = fences.into_iter().peekable();
    let mut result = Vec::new();
    for mut span in paragraphs {
        while let Some(fence) = fences.next_if(|f| f.start < span.end) {
            if span.start < fence.start {
                result.push(span.start..fence.start);
            }
            span.start = span.start.max(fence.end);
        }
        if !span.is_empty() {
            result.push(span);
        }
    }
    result
}

fn frontmatter(text: &str) -> Option<usize> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut len = first.len();
    for line in lines {
        len += line.len();
        if line.trim_end() == "---" {
            return Some(len);
        }
    }
    None
}

// CLEO splits the raw text, even inside Markdown literals. Keep the separating
// newline on the preceding span so concatenation needs no synthesized bytes.
fn sections(source: &str) -> Vec<Section<'_>> {
    let mut counts = HashMap::new();
    let mut sections = Vec::new();
    if !source.starts_with("## ") {
        sections.push(Section {
            id: "s0".into(),
            title: "",
            span: 0..source.len(),
        });
    }
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        if let Some(heading) = line.strip_prefix("## ") {
            if let Some(prev) = sections.last_mut() {
                prev.span.end = offset;
            }
            let base = format!("h-{}", slug(heading));
            let count = counts.entry(base.clone()).or_insert(0usize);
            *count += 1;
            let id = if *count == 1 {
                base
            } else {
                format!("{base}~{count}")
            };
            sections.push(Section {
                id: id.into(),
                title: heading.trim(),
                span: offset..source.len(),
            });
        }
        offset += line.len();
    }
    sections
}

pub(super) fn slug(title: &str) -> String {
    // is_alphanumeric also accepts certain combining marks outside \p{L}\p{N}.
    let categories = CodePointMapData::<GeneralCategory>::new();
    let allowed = GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    let mut out = String::new();
    let mut separator = false;
    for c in title.to_lowercase().chars() {
        if allowed.contains(categories.get(c)) {
            if separator {
                out.push('-');
            }
            out.push(c);
            separator = false;
        } else {
            separator = !out.is_empty();
        }
    }
    out
}

#[derive(Default)]
struct Markdown {
    opaque: Vec<Span>,
    headings: Vec<(Span, u8)>,
    paragraphs: Vec<Span>,
}

impl Markdown {
    fn parse(source: &str, body: usize) -> Self {
        let mut md = Self::default();
        let options = Options::ENABLE_GFM
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_STRIKETHROUGH;
        for (event, range) in Parser::new_ext(&source[body..], options).into_offset_iter() {
            let span = body + range.start..body + range.end;
            match event {
                Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => md.opaque.push(span),
                Event::Start(Tag::Heading { level, .. }) => md.headings.push((span, level as u8)),
                Event::Start(Tag::Paragraph) => md.paragraphs.push(span),
                _ => {}
            }
        }
        // Include unclosed comments, and resume immediately after '-->' even
        // when CommonMark classifies the rest of that line as raw HTML.
        let mut end = body;
        let mut comments = Vec::new();
        for (pos, _) in source[body..].match_indices("<!--") {
            let start = body + pos;
            if start < end || contains(&md.opaque, start) {
                continue;
            }
            end = source[start + 4..]
                .find("-->")
                .map_or(source.len(), |n| start + 4 + n + 3);
            comments.push(start..end);
        }
        md.opaque.extend(comments);
        md.opaque.sort_unstable_by_key(|s| s.start);
        let mut last_end = 0;
        md.opaque.retain(|span| {
            if span.start < last_end {
                return false;
            }
            last_end = span.end;
            true
        });
        md.headings
            .retain(|(span, _)| !contains(&md.opaque, span.start));
        md
    }
}

fn contains(spans: &[Span], at: usize) -> bool {
    spans
        .get(spans.partition_point(|s| s.end <= at))
        .is_some_and(|s| s.start <= at)
}

fn heading_title(heading: &str) -> &str {
    if let Some((title, _)) = heading.rsplit_once('\n') {
        return title.trim(); // Setext
    }
    let title = heading.trim_start().trim_start_matches('#').trim_end();
    let stripped = title.trim_end_matches('#');
    if stripped.ends_with([' ', '\t']) {
        stripped.trim()
    } else {
        title.trim()
    }
}

fn name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
}

fn block_id<'a>(source: &'a str, span: Span, visible: usize, line: usize) -> Option<BlockId<'a>> {
    let text = source[span.clone()].trim_end();
    let (prefix, id) = text.rsplit_once('^')?;
    let start = span.start + prefix.len();
    if start < visible
        || (!prefix.is_empty() && !prefix.ends_with(char::is_whitespace))
        || !name(id)
    {
        return None;
    }
    Some(BlockId {
        id,
        span: start..span.start + text.len(),
        block: span.start..start,
        line,
    })
}

fn address_block(source: &str, id: &mut BlockId<'_>, paragraphs: &[Span]) -> bool {
    let p = paragraphs.partition_point(|s| s.end <= id.span.start);
    if let Some(para) = paragraphs.get(p).filter(|s| s.contains(&id.span.start)) {
        if para.end > id.span.end && !source[id.span.end..para.end].trim().is_empty() {
            return false;
        }
        id.block.start = para.start;
    }
    if id.block.is_empty()
        && let Some(prev) = paragraphs[..p].last()
    {
        id.block = prev.clone();
    }
    id.block.end = id.block.start + source[id.block.clone()].trim_end().len();
    !id.block.is_empty()
}

fn references<'a>(
    source: &'a str,
    span: Span,
    line_start: usize,
    line: usize,
    refs: &mut Vec<Reference<'a>>,
) {
    // CLEO's WIKILINK_PATTERN allows spaces, empty fragments and pipes in labels.
    let mut pos = span.start;
    while let Some(next) = source[pos..span.end].find("[[") {
        let open = pos + next;
        let inner = open + 2;
        if source[inner..span.end].starts_with(['#', '|']) {
            pos = inner;
            continue;
        }
        let Some(close) = source[inner..span.end].find(']').map(|n| inner + n) else {
            break;
        };
        pos = close + 1;
        if !source[pos..span.end].starts_with(']') {
            continue;
        }
        pos += 1;
        let raw = &source[inner..close];
        let (path, suffix) = raw
            .split_once('|')
            .map_or((raw, None), |(p, l)| (p, Some(l)));
        let (address, fragment) = path
            .split_once('#')
            .map_or((path, None), |(a, f)| (a, Some(f.trim())));
        let address = address.trim();
        if address.is_empty() {
            continue;
        }
        let (base, revision) = address
            .rsplit_once('@')
            .filter(|(t, r)| !t.is_empty() && name(r))
            .map_or((address, None), |(t, r)| (t, Some(r)));
        let (scheme, target) = base
            .split_once(':')
            .filter(|(s, t)| name(s) && !t.is_empty())
            .map_or((None, base), |(s, t)| (Some(s), t));
        let before = &source[line_start..open];
        let embed = open > span.start && before.ends_with('!');
        let relation = before.trim_end().strip_suffix("::").filter(|s| name(s));
        let (kind, start) = if embed {
            (ReferenceKind::Embed, open - 1)
        } else if relation.is_some() {
            (ReferenceKind::Relation, line_start)
        } else {
            (ReferenceKind::Link, open)
        };
        refs.push(Reference {
            kind,
            address,
            scheme,
            target,
            revision,
            fragment,
            relation,
            label: if embed { None } else { suffix },
            view: if embed { suffix.map(str::trim) } else { None },
            span: start..pos,
            line,
        });
    }
}

fn component<'a>(
    text: &'a str,
    from: usize,
    next: usize,
    line: usize,
    components: &mut Vec<Component<'a>>,
    stack: &mut Vec<(usize, usize)>,
) -> bool {
    let rest = text.trim_start_matches(':');
    let width = text.len() - rest.len();
    if width < 3 {
        return false;
    }
    let rest = rest.trim_end();
    if rest.is_empty() {
        if let Some(&(fence, index)) = stack.last()
            && width == fence
        {
            stack.pop();
            components[index].body.end = from;
            components[index].span.end = next;
            return true;
        }
        return false;
    }
    if stack.last().is_some_and(|(fence, _)| width <= *fence) {
        return false;
    }
    let (tag, attrs) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if !name(tag) {
        return false;
    }
    let Some(attributes) = attributes(attrs.trim()) else {
        return false;
    };
    let index = components.len();
    components.push(Component {
        name: tag,
        attributes,
        parent: stack.last().map(|&(_, i)| i),
        span: from..next,
        body: next..next,
        line,
    });
    stack.push((width, index));
    true
}

fn attributes(attrs: &str) -> Option<BTreeMap<&str, String>> {
    let mut result = BTreeMap::new();
    if attrs.is_empty() {
        return Some(result);
    }
    let mut rest = attrs.strip_prefix('{')?.strip_suffix('}')?.trim();
    while !rest.is_empty() {
        let (token, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if let Some(id) = token.strip_prefix('#') {
            result.insert("id", id.to_owned());
        } else if let Some(class) = token.strip_prefix('.') {
            let entry = result.entry("class").or_default();
            if !entry.is_empty() {
                entry.push(' ');
            }
            entry.push_str(class);
        } else {
            let (key, value) = rest.split_once('=')?;
            if !name(key) {
                return None;
            }
            if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                let (value, after) = value[1..].split_once(quote)?;
                result.insert(key, value.to_owned());
                rest = after.trim_start();
                continue;
            }
            result.insert(key, token.split_once('=')?.1.to_owned());
        }
        rest = tail.trim_start();
    }
    Some(result)
}
