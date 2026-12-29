//! Safe HTML rendering. Only renderer-owned markup may become an HTML event.
use super::expand::{Child, Expansion, Plan, incomplete};
use super::scan::{markdown_options, slug};
use super::{
    Component, Diagnostic, DiagnosticCode, ExpandOptions, LmdDoc, Reference, ReferenceKind,
    Resolver, Span, lint, scan,
};
use pulldown_cmark::{CodeBlockKind, Event, LinkType, Parser, Tag, TagEnd};
use pulldown_cmark_escape::escape_html;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use url::{Url, form_urlencoded};

pub struct RenderOptions<'a> {
    pub resolver: Option<&'a dyn Resolver>,
    /// The host supplies the URL. `{ref}` is replaced with a percent-encoded address.
    pub embed_url_template: Option<&'a str>,
    pub base_url: Option<&'a str>,
    /// Populate the separate TOC for the host to display.
    pub include_toc: bool,
    /// Reject oversized UTF-8 input before scanning or resolving anything.
    pub max_source_bytes: usize,
}

impl Default for RenderOptions<'_> {
    fn default() -> Self {
        Self {
            resolver: None,
            embed_url_template: None,
            base_url: None,
            include_toc: false,
            max_source_bytes: crate::DEFAULT_MAX_CONTENT_BYTES as usize,
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TocEntry {
    pub level: u8,
    pub id: String,
    pub title: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Rendered {
    pub html: String,
    pub toc: Vec<TocEntry>,
    /// Editor-only, including source offsets and the reason for each refusal.
    #[serde(skip)]
    pub diagnostics: Vec<Diagnostic>,
    /// A reader-safe limit code. Detailed diagnostics remain editor-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<DiagnosticCode>,
    pub frontmatter: Option<Span>,
    pub title: Option<String>,
    pub summary: Option<String>,
}

/// Render an HTML fragment. The metadata and its byte range belong to the input
/// document, even when the resolver supplies documents with their own metadata.
pub fn render_html(source: &str, options: RenderOptions<'_>) -> Rendered {
    if source.len() > options.max_source_bytes {
        return Rendered {
            incomplete: Some(DiagnosticCode::ByteLimit),
            diagnostics: vec![issue(DiagnosticCode::ByteLimit, 0..source.len(), 1)],
            ..Default::default()
        };
    }
    let Some(resolver) = options.resolver else {
        return document(source, &options, None, "lmd-");
    };
    let mut state = Expansion::new(
        resolver,
        ExpandOptions {
            max_bytes: options.max_source_bytes,
            ..Default::default()
        },
        source.len(),
    );
    let plan = state.checked(source);
    document(source, &options, Some((&plan, &state.revoked)), "lmd-")
}

fn document(
    source: &str,
    options: &RenderOptions<'_>,
    checked: Option<(&Plan, &HashSet<String>)>,
    prefix: &str,
) -> Rendered {
    let mut diagnostics = lint(source);
    let mut offsets = Vec::new();
    let (clean, children) = match checked {
        Some((plan, revoked)) => plan.redact(source, revoked, &mut diagnostics, &mut offsets),
        None => (Cow::Borrowed(source), HashMap::new()),
    };
    let original = match checked {
        Some((plan, revoked)) => plan.project(source, &clean, revoked, true),
        None => scan(source),
    };
    let source = clean.as_ref();
    let mut result = Rendered {
        html: String::new(),
        toc: Vec::new(),
        diagnostics,
        incomplete: None,
        frontmatter: original.frontmatter.clone(),
        title: original
            .field(source, "title")
            .map(|s| s.into_owned())
            .or_else(|| original.headings.first().map(|h| h.title.to_owned())),
        summary: original
            .field(source, "summary")
            .or_else(|| original.field(source, "description"))
            .map(|s| s.into_owned()),
    };
    let body = result.frontmatter.as_ref().map_or_else(
        || if source.starts_with('\u{feff}') { 3 } else { 0 },
        |s| s.end,
    );
    let before_render = result.diagnostics.len();
    let slots = slots(
        source,
        &original,
        &children,
        checked.map(|(_, revoked)| revoked),
        options,
        &mut result.diagnostics,
    );
    render_events(source, body, &original, slots, options, prefix, &mut result);
    // Editor diagnostics still address the authored document after redaction.
    let original_offset = |at| {
        let n = offsets.partition_point(|&(end, _)| end <= at);
        if n == 0 {
            return at;
        }
        let (end, original_end) = offsets[n - 1];
        original_end + (at - end)
    };
    for d in &mut result.diagnostics[before_render..] {
        if d.address.is_none() {
            d.span = original_offset(d.span.start)..original_offset(d.span.end);
        }
    }
    result.incomplete = incomplete(&result.diagnostics);
    result
}

fn escaped(value: &str) -> String {
    let mut out = String::new();
    // Writing to String is infallible.
    let _ = escape_html(&mut out, value);
    out
}

fn attr(html: &mut String, name: &str, value: &str) {
    html.push(' ');
    html.push_str(name);
    html.push_str("=\"");
    let _ = escape_html(&mut *html, value);
    html.push('"');
}

// Markdown entities have already been decoded by the parser. Never let a
// malformed absolute scheme fall through to the relative path case.
fn safe_url(raw: &str, base: Option<&str>) -> Option<String> {
    if raw.contains(char::is_control) || raw.contains('\\') {
        return None;
    }
    let value = raw.trim();
    if value.starts_with("//") {
        return None;
    }
    if let Ok(url) = Url::parse(value) {
        return matches!(url.scheme(), "http" | "https" | "mailto").then(|| value.to_owned());
    }
    let head = value.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    if head.contains(':')
        || head.contains("%3a")
        || head.contains("&colon;")
        || (head.ends_with('&') && value[head.len()..].starts_with('#'))
    {
        return None;
    }
    if value.starts_with('#') || base.is_none() {
        return Some(value.to_owned());
    }
    let base = Url::parse(base?).ok()?;
    let joined = base.join(value).ok()?;
    matches!(joined.scheme(), "http" | "https").then(|| joined.into())
}

fn issue(code: DiagnosticCode, span: Span, line: usize) -> Diagnostic {
    Diagnostic {
        code,
        address: None,
        span,
        line,
    }
}

// Check before template encoding. Hosts may decode path separators before
// interpreting dot segments, including separators supplied as escapes.
fn dot_segment(address: &str) -> bool {
    address
        .to_ascii_lowercase()
        .replace("%2f", "/")
        .replace("%5c", "/")
        .replace("%2e", ".")
        .split(['/', '\\', '#'])
        .any(|part| matches!(part, "." | ".."))
}

fn reference_html(
    r: &Reference<'_>,
    options: &RenderOptions<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> String {
    let mut address = r.address.to_owned();
    if let Some(fragment) = r.fragment {
        address.push('#');
        address.push_str(fragment);
    }
    if r.kind == ReferenceKind::Embed {
        let mut out = String::from("<section class=\"lmd-embed\"");
        attr(&mut out, "data-ref", &address);
        if let Some(view) = r.view {
            attr(&mut out, "data-view", view);
        }
        if let Some(passage) = &r.passage {
            attr(&mut out, "data-passage", &passage.to_string());
        } else if !matches!(r.akb_pin(), Some(super::AkbPin::Digest(_)))
            && let Some(template) = options.embed_url_template
        {
            let encoded: String = form_urlencoded::byte_serialize(address.as_bytes()).collect();
            let url = template.replace("{ref}", &encoded.replace('+', "%20"));
            if !dot_segment(&address)
                && let Some(url) = safe_url(&url, options.base_url)
            {
                attr(&mut out, "hx-get", &url);
                out.push_str(" hx-trigger=\"revealed\" hx-swap=\"outerHTML\"");
            } else {
                diagnostics.push(issue(DiagnosticCode::UnsafeUrl, r.span.clone(), r.line));
            }
        }
        out.push('>');
        out.push_str(&escaped(&address));
        out.push_str("</section>");
        return out;
    }

    let (kind, class) = match r.kind {
        ReferenceKind::Mention => ("mention", "lmd-mention"),
        ReferenceKind::Tag => ("tag", "lmd-tag"),
        ReferenceKind::Relation => ("relation", "lmd-ref"),
        _ => ("link", "lmd-ref"),
    };
    let mut out = format!("<a class=\"{class}\"");
    attr(&mut out, "data-kind", kind);
    attr(&mut out, "data-scheme", r.scheme.unwrap_or_default());
    attr(&mut out, "data-target", r.target);
    if let Some(passage) = &r.passage {
        attr(&mut out, "data-passage", &passage.to_string());
    }
    for (key, value) in [
        ("data-revision", r.revision),
        ("data-fragment", r.fragment),
        ("data-relation", r.relation),
    ] {
        if let Some(value) = value {
            attr(&mut out, key, value);
        }
    }
    out.push('>');
    if let Some(relation) = r.relation {
        out.push_str(&escaped(relation));
        out.push_str(":: ");
    }
    out.push_str(&escaped(r.label.unwrap_or(&address)));
    out.push_str("</a>");
    out
}

fn component_html(component: &Component<'_>, query: bool) -> String {
    let mut out = String::from("<div class=\"lmd-block\"");
    attr(&mut out, "data-block", component.name);
    for (key, value) in &component.attributes {
        // Attribute names are scanner-validated. Only the dedicated query
        // syntax owns data-q. Document keys never enter a library namespace.
        if query && *key == "q" {
            attr(&mut out, "data-q", value);
        } else {
            attr(
                &mut out,
                &format!("data-attr-{}", key.to_ascii_lowercase()),
                value,
            );
        }
    }
    out.push('>');
    out
}

enum Placement {
    Inline,
    Embed,
    Block,
    Open(usize),
    Close(usize),
}

struct Slot {
    span: Span,
    html: String,
    placement: Placement,
}

fn slots(
    source: &str,
    doc: &LmdDoc<'_>,
    children: &HashMap<usize, Child<'_>>,
    revoked: Option<&HashSet<String>>,
    options: &RenderOptions<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Slot> {
    let mut slots = Vec::new();
    for (idx, c) in doc.components.iter().enumerate() {
        if source[c.span.clone()].starts_with(":::") {
            slots.push(Slot {
                span: c.span.start..c.body.start,
                html: component_html(c, false),
                placement: Placement::Open(idx),
            });
            slots.push(Slot {
                span: c.body.end..c.span.end,
                html: String::new(),
                placement: Placement::Close(idx),
            });
        } else {
            let html = if c.name == "cleo-html" {
                format!(
                    "<pre class=\"lmd-page\" data-block=\"cleo-html\">{}</pre>\n",
                    escaped(&source[c.body.clone()])
                )
            } else {
                format!("{}</div>\n", component_html(c, true))
            };
            slots.push(Slot {
                span: c.span.clone(),
                html,
                placement: Placement::Block,
            });
        }
    }
    let mut openings = doc.components.iter().peekable();
    for r in &doc.references {
        while openings
            .next_if(|c| c.opening.end <= r.span.start)
            .is_some()
        {}
        if doc
            .frontmatter
            .as_ref()
            .is_some_and(|s| s.contains(&r.span.start))
            || openings
                .peek()
                .is_some_and(|c| c.opening.contains(&r.span.start))
        {
            continue;
        }
        let html = if let (Some(child), Some(revoked)) = (children.get(&r.span.start), revoked) {
            let embed = child.embed;
            let start = diagnostics.len();
            let html = if let Some(card) = embed.card(child.address, revoked, diagnostics) {
                format!("<p>{}</p>\n", escaped(&card))
            } else {
                let page = document(
                    &embed.text,
                    options,
                    Some((&embed.plan, revoked)),
                    &format!("lmd-e{}-", embed.index),
                );
                diagnostics.extend(page.diagnostics);
                page.html
            };
            for d in &mut diagnostics[start..] {
                d.address.get_or_insert_with(|| child.address.into());
            }
            html
        } else {
            reference_html(r, options, diagnostics)
        };
        slots.push(Slot {
            span: r.span.clone(),
            html,
            placement: if r.kind == ReferenceKind::Embed {
                Placement::Embed
            } else {
                Placement::Inline
            },
        });
    }
    slots
}

fn block_anchors(
    doc: &LmdDoc<'_>,
    prefix: &str,
    slots: &mut Vec<Slot>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let mut counts = HashMap::new();
    let mut anchors = Vec::with_capacity(doc.block_ids.len());
    for id in &doc.block_ids {
        let mut anchor = format!("{prefix}b-{}", escaped(id.id));
        let count = counts.entry(id.id).or_insert(0usize);
        *count += 1;
        if *count > 1 {
            anchor.push_str(&format!("~{count}"));
            diagnostics.push(issue(
                DiagnosticCode::DuplicateBlockId,
                id.span.clone(),
                id.line,
            ));
        }
        slots.push(Slot {
            span: id.span.clone(),
            html: format!("<span id=\"{anchor}\"></span>"),
            placement: Placement::Inline,
        });
        anchors.push(anchor);
    }
    anchors
}

// Mask extension syntax without moving a single byte offset. This makes a
// wikilink one text run even if its label contains Markdown punctuation.
fn render_events(
    source: &str,
    body: usize,
    doc: &LmdDoc<'_>,
    mut slots: Vec<Slot>,
    options: &RenderOptions<'_>,
    prefix: &str,
    result: &mut Rendered,
) {
    let anchors = block_anchors(doc, prefix, &mut slots, &mut result.diagnostics);
    slots.sort_by_key(|slot| slot.span.start);
    let mut masked = source.as_bytes().to_vec();
    for slot in &slots {
        let bytes = &mut masked[slot.span.clone()];
        // Both a placeholder section and a rendered child are block content.
        // Keep them outside paragraphs even for an inline ![[...]].
        if matches!(slot.placement, Placement::Embed) {
            bytes.fill(b' ');
            let end = bytes.len();
            bytes[..2].fill(b'\n');
            bytes[end - 2..].fill(b'\n');
            continue;
        }
        for b in bytes {
            if !matches!(*b, b'\r' | b'\n') {
                *b = if matches!(slot.placement, Placement::Inline) {
                    b'x'
                } else {
                    b' '
                };
            }
        }
    }
    let masked = std::str::from_utf8(&masked).unwrap_or(source);
    let (blocks, inline): (Vec<_>, Vec<_>) = slots
        .into_iter()
        .partition(|s| !matches!(s.placement, Placement::Inline));
    let mut blocks = blocks.into_iter().peekable();
    let mut inline = inline.into_iter().peekable();
    let mut headings = HashMap::new();
    let mut footnotes = HashMap::new();
    let mut attached_marker = None;
    let mut links = Vec::new();
    let mut events = Vec::new();
    let mut depth = 0usize;
    let mut components = Vec::new();
    let mut lines = source.match_indices('\n').peekable();
    let mut line = 1;
    let parser = Parser::new_ext(&masked[body..], markdown_options());
    for (mut event, range) in parser.into_offset_iter() {
        let span = body + range.start..body + range.end;
        while let Some(slot) = blocks.next_if(|s| {
            if let Placement::Close(id) = s.placement
                && components
                    .last()
                    .is_some_and(|&(open, at)| open == id && at < depth)
            {
                // A closer inside a deeper Markdown container must wait for it to end.
                return false;
            }
            s.span.start <= span.start
        }) {
            block_event(slot, depth, &mut components, &mut events);
        }
        // End ranges start at the matching opener. Close any inner components
        // before the Markdown container ends, even if their fence comes later.
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                while components
                    .last()
                    .is_some_and(|&(_, opened)| opened == depth)
                {
                    components.pop();
                    events.push(Event::Html("</div>\n".into()));
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        match &mut event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                *info = info
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
                    .into();
            }
            Event::Start(Tag::Paragraph) => {
                let index = doc
                    .block_ids
                    .partition_point(|id| id.span.start < span.start);
                if let Some(id) = doc.block_ids.get(index)
                    && id.block.start == span.start
                    && id.span.end <= span.end
                    && let Some(anchor) = anchors.get(index)
                {
                    event = Event::Html(format!("<p id=\"{anchor}\">").into());
                    attached_marker = Some(id.span.start);
                }
            }
            Event::Start(Tag::Heading { level, id, .. }) => {
                let index = doc.headings.partition_point(|h| h.span.start < span.start);
                if let Some(h) = doc
                    .headings
                    .get(index)
                    .filter(|h| h.span.start == span.start)
                {
                    let level = *level as u8;
                    // Only the literal section opener owns its section ID.
                    let anchor = if level == 2
                        && h.section_id.as_ref() != "s0"
                        && doc
                            .sections
                            .binary_search_by_key(&span.start, |s| s.span.start)
                            .is_ok()
                    {
                        h.section_id.to_string()
                    } else {
                        let base = format!("h{level}-{}", slug(h.title));
                        let count = headings.entry(base.clone()).or_insert(0usize);
                        *count += 1;
                        if *count == 1 {
                            base
                        } else {
                            format!("{base}~{count}")
                        }
                    };
                    let anchor = format!("{prefix}{anchor}");
                    if options.include_toc && prefix == "lmd-" {
                        result.toc.push(TocEntry {
                            level,
                            id: anchor.clone(),
                            title: h.title.into(),
                        });
                    }
                    *id = Some(anchor.into());
                }
            }
            Event::Start(Tag::FootnoteDefinition(id)) => {
                let count = footnotes.entry(id.to_string()).or_insert(0usize);
                *count += 1;
                // Labels can contain "~2". Keep repeated definitions in a
                // separate namespace so references always reach the first.
                *id = if *count == 1 {
                    format!("{prefix}fn-{id}")
                } else {
                    format!("{prefix}fn{count}-{id}")
                }
                .into();
            }
            Event::FootnoteReference(id) => {
                *id = format!("{prefix}fn-{id}").into();
            }
            Event::Start(Tag::Table(alignments)) => alignments.clear(),
            Event::Start(
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                }
                | Tag::Image {
                    link_type,
                    dest_url,
                    ..
                },
            ) => {
                if *link_type == LinkType::Email {
                    *dest_url = format!("mailto:{dest_url}").into();
                    *link_type = LinkType::Autolink;
                }
                let url = safe_url(dest_url, options.base_url);
                links.push(url.is_some());
                let Some(url) = url else {
                    while lines.next_if(|(i, _)| *i < span.start).is_some() {
                        line += 1;
                    }
                    result
                        .diagnostics
                        .push(issue(DiagnosticCode::UnsafeUrl, span, line));
                    continue;
                };
                *dest_url = if let Some(block) = url.strip_prefix("#^") {
                    format!("#{prefix}b-{block}").into()
                } else if let Some(anchor) = url.strip_prefix('#')
                    && (anchor.starts_with("h-")
                        || anchor == "s0"
                        || matches!(anchor.as_bytes(), [b'h', b'1'..=b'6', b'-', ..]))
                {
                    format!("#{prefix}{anchor}").into()
                } else {
                    url.into()
                };
            }
            Event::End(TagEnd::Link | TagEnd::Image) if links.pop() == Some(false) => continue,
            Event::Html(_) | Event::InlineHtml(_) | Event::Text(_) => {
                while inline.next_if(|s| s.span.start < span.start).is_some() {}
                let mut from = span.start;
                while let Some(slot) = inline.next_if(|s| s.span.end <= span.end) {
                    let text = &masked[from..slot.span.start];
                    from = slot.span.end;
                    if attached_marker == Some(slot.span.start) {
                        events.push(Event::Text(text.trim_end().into()));
                        continue;
                    }
                    if !text.is_empty() {
                        events.push(Event::Text(text.into()));
                    }
                    // Link labels cannot contain anchors. Image alt text is an attribute.
                    events.push(if links.is_empty() {
                        Event::Html(slot.html.into())
                    } else {
                        Event::Text(source[slot.span.clone()].into())
                    });
                }
                if from != span.start {
                    if from < span.end {
                        events.push(Event::Text(masked[from..span.end].into()));
                    }
                    continue;
                }
                if let Event::Html(raw) | Event::InlineHtml(raw) = event {
                    event = Event::Text(raw);
                }
            }
            _ => {}
        }
        events.push(event);
    }
    for slot in blocks {
        block_event(slot, 0, &mut components, &mut events);
    }
    for _ in components {
        events.push(Event::Html("</div>\n".into()));
    }
    pulldown_cmark::html::push_html(&mut result.html, events.into_iter());
}

fn block_event(
    slot: Slot,
    depth: usize,
    components: &mut Vec<(usize, usize)>,
    events: &mut Vec<Event<'_>>,
) {
    match slot.placement {
        Placement::Open(id) => components.push((id, depth)),
        Placement::Close(id) => {
            if components.last() == Some(&(id, depth)) {
                components.pop();
                events.push(Event::Html("</div>\n".into()));
            }
            return;
        }
        _ => {}
    }
    events.push(Event::Html(slot.html.into()));
}
