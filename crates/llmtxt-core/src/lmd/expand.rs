use super::address::fragment_span;
use super::{Diagnostic, DiagnosticCode, LmdDoc, Reference, ReferenceKind, Span, scan};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

/// The host checks permissions, interprets schemes and pins, and supplies the
/// entire document at the requested revision. LMD selects the fragment and view.
pub trait Resolver {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution;
}

#[derive(Debug)]
pub enum Resolution {
    Found {
        text: String,
        address: String,
        hash: String,
    },
    /// Also used for access denied.
    Missing,
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    #[default]
    Full,
    Outline,
    Summary,
    Card,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExpandOptions {
    pub max_depth: u8,
    /// Cumulative view bytes and maximum projected output, in UTF-8 bytes.
    /// Original source is always preserved when a substitution cannot fit.
    pub max_bytes: usize,
    pub default_view: View,
}

impl Default for ExpandOptions {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_bytes: crate::DEFAULT_MAX_CONTENT_BYTES as usize,
            default_view: View::Full,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize)]
pub struct Source {
    pub address: String,
    pub hash: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Expanded {
    pub text: String,
    pub diagnostics: Vec<Diagnostic>,
    /// Unique resolved sources in order of first use.
    pub sources: Vec<Source>,
}

/// Expand embeds only. Links and relations remain navigational references.
pub fn expand(source: &str, resolver: &dyn Resolver, options: ExpandOptions) -> Expanded {
    expand_inner(source, &scan(source), resolver, options, false).0
}

pub(super) fn expand_inner(
    source: &str,
    doc: &LmdDoc<'_>,
    resolver: &dyn Resolver,
    options: ExpandOptions,
    for_html: bool,
) -> (Expanded, Vec<usize>) {
    let mut state = Expansion {
        resolver,
        options,
        for_html,
        missing: Vec::new(),
        projected: source.len(),
        remaining: options.max_bytes,
        active: Vec::new(),
        used: HashSet::new(),
        result: Expanded::default(),
    };
    state.render(source, doc, 0..source.len());
    (state.result, state.missing)
}

struct Expansion<'a> {
    resolver: &'a dyn Resolver,
    options: ExpandOptions,
    for_html: bool,
    // Offsets in expanded text let HTML distinguish missing embeds from cycles.
    missing: Vec<usize>,
    projected: usize,
    remaining: usize,
    active: Vec<Arc<str>>,
    used: HashSet<Source>,
    result: Expanded,
}

impl Expansion<'_> {
    fn render(&mut self, text: &str, doc: &LmdDoc<'_>, span: Span) {
        let mut cursor = span.start;
        for r in &doc.references {
            if r.kind != ReferenceKind::Embed || r.span.start < cursor || r.span.end > span.end {
                continue;
            }
            self.result.text.push_str(&text[cursor..r.span.start]);
            if let Err(code) = self.embed(r) {
                if self.for_html && code == DiagnosticCode::Missing {
                    self.missing.push(self.result.text.len());
                }
                self.result.text.push_str(&text[r.span.clone()]);
                self.result.diagnostics.push(Diagnostic {
                    code,
                    address: self.active.last().cloned(),
                    span: r.span.clone(),
                    line: r.line,
                });
            }
            cursor = r.span.end;
        }
        self.result.text.push_str(&text[cursor..span.end]);
    }

    fn embed(&mut self, reference: &Reference<'_>) -> Result<(), DiagnosticCode> {
        if self.active.len() >= usize::from(self.options.max_depth) {
            return Err(DiagnosticCode::DepthLimit);
        }
        let view = match reference.view {
            None | Some("") => self.options.default_view,
            Some("full") => View::Full,
            Some("outline") => View::Outline,
            Some("summary") => View::Summary,
            Some("card") => View::Card,
            _ => return Err(DiagnosticCode::UnknownView),
        };
        let Resolution::Found {
            text,
            address,
            hash,
        } = self.resolver.resolve(reference)
        else {
            return Err(DiagnosticCode::Missing);
        };
        if self.active.iter().any(|a| a.as_ref() == address) {
            return Err(DiagnosticCode::Cycle);
        }
        if view == View::Full && reference.fragment.is_none() && text.len() > self.remaining {
            return Err(DiagnosticCode::ByteLimit);
        }
        let doc = scan(&text);
        let mut span = if let Some(fragment) = reference.fragment.filter(|s| !s.is_empty()) {
            fragment_span(&doc.fragments(text.len()), fragment)
                .cloned()
                .ok_or(DiagnosticCode::Missing)?
        } else {
            0..text.len()
        };
        if self.for_html
            && view == View::Full
            && let Some(meta) = &doc.frontmatter
        {
            span.start = span.start.max(meta.end).min(span.end);
        }
        let selected = &text[span.clone()];
        let replacement = match view {
            View::Full => Cow::Borrowed(selected),
            View::Outline => Cow::Owned(
                doc.headings
                    .iter()
                    .filter(|h| span.contains(&h.span.start))
                    .map(|h| &text[h.span.clone()])
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            View::Summary => {
                if span == (0..text.len()) {
                    doc.field(&text, "summary")
                        .or_else(|| doc.field(&text, "description"))
                        .unwrap_or_else(|| Cow::Borrowed(paragraph(&text, &doc)))
                } else {
                    Cow::Borrowed(paragraph(selected, &scan(selected)))
                }
            }
            View::Card => {
                let title = doc.title(&text, &address);
                Cow::Owned(format!("{title} ({address}, {} bytes)", selected.len()))
            }
        };
        let base = self.projected.saturating_sub(reference.span.len());
        if replacement.len() > self.remaining || base > self.options.max_bytes - replacement.len() {
            return Err(DiagnosticCode::ByteLimit);
        }
        self.projected = base + replacement.len();
        self.remaining -= replacement.len();
        let source = Source {
            address: address.clone(),
            hash,
        };
        if self.used.insert(source.clone()) {
            self.result.sources.push(source);
        }
        if view == View::Full {
            self.active.push(address.into());
            self.render(&text, &doc, span);
            self.active.pop();
        } else {
            self.result.text.push_str(&replacement);
        }
        Ok(())
    }
}

fn paragraph<'a>(text: &'a str, doc: &LmdDoc<'_>) -> &'a str {
    doc.first_paragraph
        .clone()
        .map_or("", |span| text[span].trim())
}
