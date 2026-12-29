use super::reference::references;
use super::{BlockId, BlockKind, Component, Fence, Heading, LmdDoc, Section, Span, blocks};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

pub(super) fn markdown_options() -> Options {
    Options::ENABLE_GFM
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
}

/// Original line slices, including each LF, CRLF or lone CR terminator.
pub(super) fn lines(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = text.find(['\r', '\n']).map_or(text.len(), |i| {
            i + if text[i..].starts_with("\r\n") { 2 } else { 1 }
        });
        let (line, rest) = text.split_at(end);
        text = rest;
        Some(line)
    })
}

// Some CommonMark scans look only for LF. Give those scans a byte-aligned
// view for lone CRs. All returned text and hashes come from the original.
pub(super) fn markdown_input(source: &str) -> Cow<'_, str> {
    let mut output = String::new();
    let mut start = 0;
    for (at, _) in source.match_indices('\r') {
        if source.as_bytes().get(at + 1) != Some(&b'\n') {
            output.push_str(&source[start..at]);
            output.push('\n');
            start = at + 1;
        }
    }
    if start == 0 {
        Cow::Borrowed(source)
    } else {
        output.push_str(&source[start..]);
        Cow::Owned(output)
    }
}

/// Scan the original Markdown in UTF-8 byte offsets.
pub fn scan(source: &str) -> LmdDoc<'_> {
    scan_with(source, References::Prose)
}

#[derive(PartialEq)]
enum References {
    Prose,
    Reader,
    None,
}

pub(super) fn reader(source: &str) -> LmdDoc<'_> {
    scan_with(source, References::Reader)
}

// Redaction can change word boundaries. Only parse the Markdown structure again.
pub(super) fn structure(source: &str) -> LmdDoc<'_> {
    scan_with(source, References::None)
}

fn scan_with(source: &str, mode: References) -> LmdDoc<'_> {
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
    let mut components = markdown.components.into_iter().peekable();
    let mut stack = Vec::new();
    let mut fences = Vec::new();
    let mut offset = 0;
    for (index, raw) in lines(source).enumerate() {
        let line = index + 1;
        let line_start = offset;
        let from = offset.max(body);
        offset += raw.len();
        if from >= offset {
            if mode == References::Reader && doc.frontmatter.is_some() {
                let end = line_start + raw.trim_end_matches(['\r', '\n']).len();
                references(
                    source,
                    line_start..end,
                    line_start,
                    line,
                    &mut doc.references,
                );
            }
            continue;
        }
        let text = source[from..offset].trim_end_matches(['\r', '\n']);
        while let Some(mut block) = components.next_if(|b| b.span.start < offset) {
            block.line = line;
            block.parent = stack.last().map(|&(_, i)| i);
            doc.components.push(block);
        }
        while let Some((span, level)) = headings.next_if(|(span, _)| span.start < offset) {
            let section = doc.sections.partition_point(|s| s.span.end <= span.start);
            if let Some(section) = doc.sections.get(section) {
                let heading = source[span.clone()].trim_end_matches(['\r', '\n']);
                let (marker_span, text_span) = heading_parts(heading, span.start);
                doc.headings.push(Heading {
                    title: &source[text_span.clone()],
                    marker_span,
                    text_span,
                    level,
                    section_id: section.id.clone(),
                    span: span.start..span.start + heading.len(),
                    line,
                });
            }
        }

        let skip = markdown.opaque.partition_point(|s| s.end <= from);
        let opaque = &markdown.opaque[skip..];
        let fence = !opaque.first().is_some_and(|s| s.start <= from)
            && component(text, from, offset, line, &mut doc.components, &mut stack);
        let end = from + text.len();
        if mode == References::Reader
            && (fence
                || doc
                    .components
                    .last()
                    .is_some_and(|c| c.name == "CleoQuery" && c.line == line))
            && let Some(start) = text.find('=')
        {
            references(source, from + start..end, from, line, &mut doc.references);
        }
        if fence {
            fences.push(from..offset);
            continue;
        }
        let mut cursor = from;
        for span in opaque.iter().take_while(|s| s.start < end) {
            if mode != References::None && cursor < span.start {
                references(source, cursor..span.start, from, line, &mut doc.references);
            }
            cursor = span.end;
        }
        if cursor < end {
            if mode != References::None {
                references(source, cursor..end, from, line, &mut doc.references);
            }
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
    doc.blocks = blocks::partition(source, &doc, &markdown.roots);
    doc.fences = markdown.fences;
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
    let mut lines = lines(text);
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
pub(super) fn sections(source: &str) -> Vec<Section<'_>> {
    let mut counts = HashMap::new();
    let mut sections = Vec::new();
    if !source.starts_with("## ") {
        sections.push(Section {
            id: "s0".into(),
            sha256: String::new(),
            title: "",
            span: 0..source.len(),
        });
    }
    let mut offset = 0;
    // CLEO splits on LF alone. A lone CR remains in the heading for slugging.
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
                sha256: String::new(),
                title: heading.trim(),
                span: offset..source.len(),
            });
        }
        offset += line.len();
    }
    for section in &mut sections {
        section.sha256 = crate::hash_content(&source[section.span.clone()]);
    }
    sections
}

pub(super) fn letter_or_number(c: char) -> bool {
    // is_alphanumeric also accepts certain combining marks outside \p{L}\p{N}.
    let categories = CodePointMapData::<GeneralCategory>::new();
    let allowed = GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    allowed.contains(categories.get(c))
}

pub(super) fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for c in title.to_lowercase().chars() {
        if letter_or_number(c) {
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
    roots: Vec<(BlockKind, Span)>,
    fences: Vec<Fence>,
    opaque: Vec<Span>,
    headings: Vec<(Span, u8)>,
    paragraphs: Vec<Span>,
    components: Vec<Component<'static>>,
}

impl Markdown {
    fn parse(source: &str, body: usize) -> Self {
        let mut md = Self::default();
        let input = markdown_input(&source[body..]);
        let parser = Parser::new_ext(&input, markdown_options());
        for (_, def) in parser.reference_definitions().iter() {
            md.opaque.push(body + def.span.start..body + def.span.end);
        }
        let mut previous_end = body;
        let mut html = HashMap::new();
        let mut depth = 0usize;
        let mut fence = None;
        for (event, range) in parser.into_offset_iter() {
            let span = body + range.start..body + range.end;
            let raw = &source[span.clone()];
            if depth == 0
                && let Some(kind) = blocks::root_kind(&event)
            {
                md.roots.push((kind, span.clone()));
            }
            match event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
            let end = if matches!(event, Event::Start(_)) {
                span.start
            } else {
                span.end
            };
            match event {
                Event::Code(_) => md.opaque.push(span),
                Event::Start(Tag::CodeBlock(kind)) => {
                    if let CodeBlockKind::Fenced(info) = kind {
                        fence = Some(info.as_ref() == "cleo-html");
                    }
                    md.opaque.push(span);
                }
                Event::End(TagEnd::CodeBlock) => {
                    if let Some(sandbox) = fence.take() {
                        let parts = Fence::new(source, span, previous_end);
                        if sandbox {
                            md.components.push(Component {
                                name: "cleo-html",
                                attributes: BTreeMap::new(),
                                opening: parts.opening.clone(),
                                body: parts.body.clone(),
                                closing: parts.closing.clone(),
                                span: parts.span.clone(),
                                line: 0,
                                parent: None,
                            });
                        }
                        md.fences.push(parts);
                    }
                }
                // The final child ends just before the link destination. Keep
                // the visible label, but suppress both URL and title.
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    if raw.starts_with('<') {
                        md.opaque.push(span);
                    } else if span.contains(&previous_end) {
                        md.opaque.push(previous_end..span.end);
                    }
                }
                Event::InlineHtml(_) if !raw.starts_with("<!--") => {
                    let mut start = span.start;
                    if let Some(tag) = raw.strip_prefix('<') {
                        let name = tag
                            .trim_start_matches('/')
                            .split([' ', '\t', '\n', '\r', '/', '>'])
                            .next()
                            .unwrap_or_default();
                        let starts: &mut Vec<usize> =
                            html.entry(name.to_ascii_lowercase()).or_default();
                        if tag.starts_with('/') {
                            start = starts.pop().unwrap_or(start);
                        } else if !tag.ends_with("/>") {
                            starts.push(start);
                        }
                    }
                    md.opaque.push(start..span.end);
                }
                Event::Start(Tag::Heading { level, .. }) => md.headings.push((span, level as u8)),
                Event::Start(tag @ (Tag::Paragraph | Tag::HtmlBlock)) => {
                    if let Some(q) = query(raw) {
                        md.components.push(Component {
                            name: "CleoQuery",
                            attributes: BTreeMap::from([("q", q.to_owned())]),
                            opening: span.clone(),
                            body: span.end..span.end,
                            closing: None,
                            span: span.clone(),
                            line: 0,
                            parent: None,
                        });
                        md.opaque.push(span);
                    } else if tag == Tag::Paragraph {
                        md.paragraphs.push(span);
                    } else {
                        md.opaque.push(span);
                    }
                }
                _ => {}
            }
            previous_end = end;
        }
        outer_spans(&mut md.opaque);
        // Inline comments can be unterminated. Block HTML is already opaque.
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
        if !comments.is_empty() {
            md.opaque.extend(comments);
            outer_spans(&mut md.opaque);
        }
        md.headings
            .retain(|(span, _)| !contains(&md.opaque, span.start));
        // A surrounding HTML region or comment takes precedence over a
        // component that Markdown recognized inside it.
        md.components.retain(|block| {
            md.opaque
                .binary_search_by_key(&block.span.start, |span| span.start)
                .is_ok()
        });
        md
    }
}

fn query(raw: &str) -> Option<&str> {
    // JavaScript's non-u query regex counts UTF-16 code units.
    let space = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
    let attrs = raw.trim_matches(space).strip_prefix("<CleoQuery q=\"")?;
    let (value, rest) = attrs.split_once('"')?;
    (!value.contains('\n')
        && (1..=180).contains(&value.encode_utf16().count())
        && rest.trim_start_matches(space) == "/>")
        .then_some(value)
}

fn outer_spans(spans: &mut Vec<Span>) {
    spans.sort_unstable_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let mut last_end = 0;
    spans.retain(|span| {
        if span.start < last_end {
            return false;
        }
        last_end = span.end;
        true
    });
}

fn contains(spans: &[Span], at: usize) -> bool {
    spans
        .get(spans.partition_point(|s| s.end <= at))
        .is_some_and(|s| s.start <= at)
}

pub(super) fn heading_parts(heading: &str, start: usize) -> (Span, Span) {
    let trimmed_range = |text: &str, end: usize| {
        let at = end - text.trim_start().len();
        at..at + text.trim().len()
    };
    let end = start + heading.len();
    if let Some((text, underline)) = heading.rsplit_once(['\n', '\r']) {
        return (
            trimmed_range(underline, end),
            trimmed_range(text, start + text.len()),
        );
    }
    let row = heading.trim_start();
    let title = row.trim_start_matches('#');
    let marker = end - row.len()..end - title.len();
    let plain = title.trim_end().trim_end_matches('#');
    let content = if plain.ends_with([' ', '\t']) {
        plain
    } else {
        title
    };
    (
        marker,
        trimmed_range(content, end - title.len() + content.len()),
    )
}

pub(super) fn name(s: &str) -> bool {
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
            components[index].closing = Some(from..next);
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
        opening: from..next,
        body: next..next,
        closing: None,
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
        // Adjacent quoted attributes need not have whitespace between them.
        if !rest.starts_with(['#', '.']) {
            let (key, value) = rest.split_once('=')?;
            if !name(key) {
                return None;
            }
            let (value, tail) = if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                value[1..].split_once(quote)?
            } else {
                value.split_once(char::is_whitespace).unwrap_or((value, ""))
            };
            result.insert(key, value.to_owned());
            rest = tail.trim_start();
            continue;
        }
        let (token, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if let Some(id) = token.strip_prefix('#') {
            result.insert("id", id.to_owned());
        } else if let Some(class) = token.strip_prefix('.') {
            let entry = result.entry("class").or_default();
            if !entry.is_empty() {
                entry.push(' ');
            }
            entry.push_str(class);
        }
        rest = tail.trim_start();
    }
    Some(result)
}
