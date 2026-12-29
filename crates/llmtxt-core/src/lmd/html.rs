//! Safe HTML rendering. Only renderer-owned markup may become an HTML event.
use super::expand::expand_inner;
use super::scan::{markdown_options, slug};
use super::{
    Component, Diagnostic, DiagnosticCode, ExpandOptions, LmdDoc, Reference, ReferenceKind,
    Resolution, Resolver, Span, lint, scan,
};
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use pulldown_cmark_escape::escape_html;
use serde::Serialize;
use std::collections::HashMap;
use url::{Url, form_urlencoded};

#[derive(Default)]
pub struct RenderOptions<'a> {
    pub resolver: Option<&'a dyn Resolver>,
    /// The host supplies the URL. `{ref}` is replaced with a percent-encoded address.
    pub embed_url_template: Option<&'a str>,
    pub base_url: Option<&'a str>,
    /// Populate the separate TOC for the host to display.
    pub include_toc: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TocEntry {
    pub level: u8,
    pub id: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Rendered {
    pub html: String,
    pub toc: Vec<TocEntry>,
    pub diagnostics: Vec<Diagnostic>,
    pub frontmatter: Option<Span>,
    pub title: Option<String>,
    pub summary: Option<String>,
}

/// Render an HTML fragment. The metadata and its byte range belong to the input
/// document, even when the resolver supplies documents with their own metadata.
pub fn render_html(source: &str, options: RenderOptions<'_>) -> Rendered {
    let original = scan(source);
    let mut result = Rendered {
        html: String::new(),
        toc: Vec::new(),
        diagnostics: lint(source),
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
    let expanded;
    let (text, doc, missing) = if let Some(resolver) = options.resolver
        && original
            .references
            .iter()
            .any(|r| r.kind == ReferenceKind::Embed)
    {
        let missing;
        (expanded, missing) =
            expand_inner(source, &original, resolver, ExpandOptions::default(), true);
        result.diagnostics.extend(expanded.diagnostics);
        (expanded.text.as_str(), scan(&expanded.text), missing)
    } else {
        (source, original, Vec::new())
    };
    let body = result.frontmatter.as_ref().map_or_else(
        || if source.starts_with('\u{feff}') { 3 } else { 0 },
        |s| s.end,
    );
    let slots = slots(text, &doc, &missing, &options, &mut result.diagnostics);
    render_events(text, body, &doc, slots, &options, &mut result);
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

fn reference_html(
    r: &Reference<'_>,
    missing_embed: bool,
    options: &RenderOptions<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> String {
    let mut address = r.address.to_owned();
    if let Some(fragment) = r.fragment {
        address.push('#');
        address.push_str(fragment);
    }
    if r.kind == ReferenceKind::Embed {
        let mut out = String::from(if missing_embed {
            "<section class=\"lmd-embed lmd-missing\""
        } else {
            "<section class=\"lmd-embed\""
        });
        attr(&mut out, "data-ref", &address);
        if let Some(view) = r.view {
            attr(&mut out, "data-view", view);
        }
        if let Some(template) = options.embed_url_template {
            let encoded: String = form_urlencoded::byte_serialize(address.as_bytes()).collect();
            let url = template.replace("{ref}", &encoded.replace('+', "%20"));
            if let Some(url) = safe_url(&url, options.base_url) {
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
    let mut out = format!("<a class=\"{class}");
    if let Some(resolver) = options.resolver
        && matches!(resolver.resolve(r), Resolution::Missing)
    {
        out.push_str(" lmd-missing");
        diagnostics.push(issue(DiagnosticCode::Missing, r.span.clone(), r.line));
    }
    out.push('"');
    attr(&mut out, "data-kind", kind);
    attr(&mut out, "data-scheme", r.scheme.unwrap_or_default());
    attr(&mut out, "data-target", r.target);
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

fn component_html(component: &Component<'_>) -> String {
    let mut out = String::from("<div class=\"lmd-block\"");
    attr(&mut out, "data-block", component.name);
    for (key, value) in &component.attributes {
        let key = key.to_ascii_lowercase();
        // HTMX also interprets data-hx-* as executable directives.
        if matches!(key.as_str(), "block" | "style")
            || key.starts_with("hx-")
            || key.starts_with("on")
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            continue;
        }
        attr(&mut out, &format!("data-{key}"), value);
    }
    out.push('>');
    out
}

struct Slot {
    span: Span,
    html: String,
    block: bool,
}

fn slots(
    source: &str,
    doc: &LmdDoc<'_>,
    missing: &[usize],
    options: &RenderOptions<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Slot> {
    let mut slots = Vec::new();
    for c in &doc.components {
        if source[c.span.clone()].starts_with(":::") {
            slots.push(Slot {
                span: c.span.start..c.body.start,
                html: component_html(c),
                block: true,
            });
            slots.push(Slot {
                span: c.body.end..c.span.end,
                html: "</div>\n".into(),
                block: true,
            });
        } else {
            let html = if c.name == "cleo-html" {
                format!(
                    "<pre class=\"lmd-page\" data-block=\"cleo-html\">{}</pre>\n",
                    escaped(&source[c.body.clone()])
                )
            } else {
                format!("{}</div>\n", component_html(c))
            };
            slots.push(Slot {
                span: c.span.clone(),
                html,
                block: true,
            });
        }
    }
    for id in &doc.block_ids {
        slots.push(Slot {
            span: id.span.clone(),
            html: format!("<span id=\"{}\"></span>", escaped(id.id)),
            block: false,
        });
    }
    for r in &doc.references {
        let before = source[..r.span.start].trim_end_matches([' ', '\t']);
        let block =
            r.kind == ReferenceKind::Embed && (before.is_empty() || before.ends_with(['\n', '\r']));
        let rest = source[r.span.end..].trim_start_matches([' ', '\t']);
        slots.push(Slot {
            span: r.span.clone(),
            html: reference_html(
                r,
                missing.binary_search(&r.span.start).is_ok(),
                options,
                diagnostics,
            ),
            block: block && (rest.is_empty() || rest.starts_with(['\n', '\r'])),
        });
    }
    slots.sort_by_key(|slot| slot.span.start);
    slots
}

// Mask extension syntax without moving a single byte offset. This makes a
// wikilink one text run even if its label contains Markdown punctuation.
fn render_events(
    source: &str,
    body: usize,
    doc: &LmdDoc<'_>,
    slots: Vec<Slot>,
    options: &RenderOptions<'_>,
    result: &mut Rendered,
) {
    let mut masked = source.as_bytes().to_vec();
    for slot in &slots {
        for b in &mut masked[slot.span.clone()] {
            if !matches!(*b, b'\r' | b'\n') {
                *b = if slot.block { b' ' } else { b'x' };
            }
        }
    }
    let masked = std::str::from_utf8(&masked).unwrap_or(source);
    let (blocks, inline): (Vec<_>, Vec<_>) = slots.into_iter().partition(|s| s.block);
    let mut blocks = blocks.into_iter().peekable();
    let mut inline = inline.into_iter().peekable();
    let mut headings = HashMap::new();
    let mut attached_marker = None;
    let mut links = Vec::new();
    let mut events = Vec::new();
    let mut lines = source.match_indices('\n').peekable();
    let mut line = 1;
    let parser = Parser::new_ext(&masked[body..], markdown_options());
    for (mut event, range) in parser.into_offset_iter() {
        let span = body + range.start..body + range.end;
        while let Some(slot) = blocks.next_if(|s| s.span.start <= span.start) {
            events.push(Event::Html(slot.html.into()));
        }
        match &mut event {
            Event::Start(Tag::Paragraph) => {
                let index = doc
                    .block_ids
                    .partition_point(|id| id.span.start < span.start);
                if let Some(id) = doc.block_ids.get(index)
                    && id.block.start == span.start
                    && id.span.end <= span.end
                {
                    event = Event::Html(format!("<p id=\"{}\">", escaped(id.id)).into());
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
                    let anchor = if level == 2 {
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
                    if options.include_toc {
                        result.toc.push(TocEntry {
                            level,
                            id: anchor.clone(),
                            title: h.title.into(),
                        });
                    }
                    *id = Some(anchor.into());
                }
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
                *dest_url = url.into();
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
    events.extend(blocks.map(|slot| Event::Html(slot.html.into())));
    pulldown_cmark::html::push_html(&mut result.html, events.into_iter());
}
