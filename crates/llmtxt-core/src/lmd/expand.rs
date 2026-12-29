use super::address::fragment_span;
use super::reference::references;
use super::scan::{reader, structure};
use super::{
    AkbPin, CitationStatus, CitationTarget, Diagnostic, DiagnosticCode, DigestTarget, LmdDoc,
    Reference, ReferenceKind, RevisionState, Span, scan,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The host checks permissions, interprets schemes and pins, and supplies the
/// entire document at the requested revision. LMD selects the fragment and view.
pub trait Resolver {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution;

    /// Supply the same canonical address as resolve for the same record.
    /// Return None for missing or forbidden revisions.
    fn resolve_citation(&self, _reference: &Reference<'_>) -> Option<CitationTarget> {
        None
    }

    /// For a section pin, supply the complete authorized section object.
    /// Existing whole-document resolvers keep their exact-byte contract.
    fn resolve_digest(&self, reference: &Reference<'_>) -> Option<DigestTarget> {
        self.resolve_citation(reference).map(DigestTarget::Document)
    }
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
    /// SHA-256 of the exact UTF-8 text delivered by this embed.
    pub hash: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Expanded {
    pub text: String,
    /// Editor-only. Source offsets, addresses and failures never go to readers.
    #[serde(skip)]
    pub diagnostics: Vec<Diagnostic>,
    /// A reader-safe limit code, without source positions or identifiers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<DiagnosticCode>,
    /// Unique (canonical address, delivered hash) pairs in order of first use.
    pub sources: Vec<Source>,
}

/// Expand authorized embeds and preserve only authorized navigation.
pub fn expand(source: &str, resolver: &dyn Resolver, options: ExpandOptions) -> Expanded {
    let mut state = Expansion::new(resolver, options, source.len());
    let plan = state.checked(source);
    let mut result = Expanded::default();
    plan.write(source, &state.revoked, &mut HashSet::new(), &mut result);
    result.incomplete = incomplete(&result.diagnostics);
    result
}

impl DiagnosticCode {
    fn is_limit(self) -> bool {
        matches!(
            self,
            Self::ResolutionLimit | Self::DepthLimit | Self::ByteLimit | Self::EmbedLimit
        )
    }

    fn marker(self) -> &'static str {
        if self.is_limit() {
            "⟨incomplete⟩"
        } else {
            "…"
        }
    }
}

pub(super) fn incomplete(issues: &[Diagnostic]) -> Option<DiagnosticCode> {
    issues.iter().map(|d| d.code).find(|code| code.is_limit())
}

const MAX_EMBEDS: usize = 256;
const MAX_RESOLUTIONS: usize = 1024;

// Host-only evidence. A verified document may still have a much smaller reader view.
#[derive(PartialEq, Eq)]
pub(super) struct Binding {
    address: String,
    supplied_hash: Option<String>,
    body_hash: String,
    pub status: CitationStatus,
}

pub(super) struct Lookup {
    pub binding: Binding,
    pub text: Option<Arc<str>>,
    body: String,
}

pub(super) struct Expansion<'a> {
    resolver: &'a dyn Resolver,
    options: ExpandOptions,
    projected: usize,
    remaining: usize,
    metadata_remaining: usize,
    attempts: usize,
    active: Vec<Arc<str>>,
    calls_left: usize,
    passage_remaining: usize,
    target_remaining: usize,
    denied_requests: HashSet<String>,
    pub revoked: HashSet<String>,
}

pub(super) struct Plan(Vec<Occurrence>);

struct Occurrence {
    span: super::Span,
    line: usize,
    result: Result<Box<Inclusion>, DiagnosticCode>,
}

struct Inclusion {
    binding: Binding,
    pin_checks: Plan,
    embed: Option<Embed>,
}

pub(super) struct Embed {
    pub text: String,
    card: Option<Span>,
    passage: Option<Span>,
    private_pin: bool,
    pub index: usize,
    pub plan: Plan,
}

impl Occurrence {
    // Reborrow exactly one original token, never its new neighbours.
    fn reference<'a>(&self, source: &'a str) -> Reference<'a> {
        let mut refs = Vec::new();
        references(
            source,
            self.span.clone(),
            self.span.start,
            self.line,
            &mut refs,
        );
        refs.pop().expect("planned reference in immutable source")
    }

    fn visible(&self, revoked: &HashSet<String>) -> Result<&Inclusion, DiagnosticCode> {
        let item = self.result.as_deref().map_err(|code| *code)?;
        if revoked.contains(&item.binding.address) {
            return Err(DiagnosticCode::Missing);
        }
        for check in &item.pin_checks.0 {
            check.visible(revoked)?;
        }
        // Do not expose even the outer pin or range of an unsafe excerpt.
        if let Some(embed) = &item.embed
            && let Some(range) = &embed.passage
        {
            for nested in &embed.plan.0 {
                if nested.span.start < range.start || nested.span.end > range.end {
                    nested.visible(revoked)?;
                }
            }
        }
        Ok(item)
    }
}

impl Plan {
    pub(super) fn truncated(&self) -> bool {
        self.0.iter().any(|item| match &item.result {
            Err(code) => code.is_limit(),
            Ok(inclusion) => {
                inclusion.pin_checks.truncated()
                    || inclusion.embed.as_ref().is_some_and(|e| e.plan.truncated())
            }
        })
    }

    pub(super) fn reader_spans(
        &self,
        revoked: &HashSet<String>,
        inline: bool,
    ) -> impl Iterator<Item = Option<super::Span>> {
        let mut cursor = 0;
        let mut projected = 0;
        self.0.iter().map(move |item| {
            projected += item.span.start - cursor;
            cursor = item.span.end;
            let start = projected;
            match item.visible(revoked) {
                Err(code) => {
                    projected += code.marker().len();
                    return None;
                }
                Ok(i) if i.embed.as_ref().is_some_and(|e| e.private_pin) => {
                    projected += "…".len();
                    return inline.then_some(start..projected);
                }
                Ok(_) => projected += item.span.len(),
            }
            Some(start..projected)
        })
    }

    // Only original, authorized occurrences can supply navigation in a reader view.
    pub(super) fn project<'a>(
        &self,
        original: &'a str,
        clean: &'a str,
        revoked: &HashSet<String>,
        inline: bool,
    ) -> LmdDoc<'a> {
        let mut doc = structure(clean);
        for (item, span) in self.0.iter().zip(self.reader_spans(revoked, inline)) {
            if let Some(span) = span {
                let mut r = item.reference(original);
                r.span = span;
                doc.references.push(r);
            }
        }
        doc
    }

    fn write(
        &self,
        text: &str,
        revoked: &HashSet<String>,
        used: &mut HashSet<Source>,
        out: &mut Expanded,
    ) {
        let mut cursor = 0;
        for item in &self.0 {
            out.text.push_str(&text[cursor..item.span.start]);
            match item.visible(revoked) {
                Ok(inclusion) => {
                    if let Some(embed) = &inclusion.embed {
                        let address = embed.reader_address(&inclusion.binding.address);
                        let offset = out.text.len();
                        let position = out.sources.len();
                        let start = out.diagnostics.len();
                        if let Some(card) = embed.card(address, revoked, &mut out.diagnostics) {
                            out.text.push_str(&card);
                        } else {
                            embed.plan.write(&embed.text, revoked, used, out);
                        }
                        // Hash after redaction and expansion, keeping parents before children.
                        let source = Source {
                            address: address.into(),
                            hash: crate::hash_content(&out.text[offset..]),
                        };
                        if used.insert(source.clone()) {
                            out.sources.insert(position, source);
                        }
                        for issue in &mut out.diagnostics[start..] {
                            issue
                                .address
                                .get_or_insert_with(|| inclusion.binding.address.as_str().into());
                        }
                    } else {
                        out.text.push_str(&text[item.span.clone()]);
                    }
                }
                Err(code) => {
                    out.text.push_str(code.marker());
                    out.diagnostics.push(Diagnostic {
                        code,
                        address: None,
                        span: item.span.clone(),
                        line: item.line,
                    });
                }
            }
            cursor = item.span.end;
        }
        out.text.push_str(&text[cursor..]);
    }

    // Remove refusals before parsing Markdown, including heading slugs, the TOC
    // and link/image labels. Child documents still get independent parsers.
    pub(super) fn redact<'a>(
        &'a self,
        text: &'a str,
        revoked: &HashSet<String>,
        diagnostics: &mut Vec<Diagnostic>,
        offsets: &mut Vec<(usize, usize)>,
    ) -> (Cow<'a, str>, HashMap<usize, Child<'a>>) {
        let mut clean = String::new();
        let mut children = HashMap::new();
        let mut cursor = 0;
        let mut limit_reported = false;
        for item in &self.0 {
            match item.visible(revoked) {
                Ok(inclusion) => {
                    if let Some(embed) = &inclusion.embed {
                        let start = clean.len() + (item.span.start - cursor);
                        children.insert(
                            start,
                            Child {
                                embed,
                                address: embed.reader_address(&inclusion.binding.address),
                            },
                        );
                        // Inline the child, but keep its original pin out of titles and maps.
                        if embed.private_pin {
                            clean.push_str(&text[cursor..item.span.start]);
                            clean.push('…');
                            cursor = item.span.end;
                            offsets.push((clean.len(), cursor));
                        }
                    }
                }
                Err(code) => {
                    clean.push_str(&text[cursor..item.span.start]);
                    clean.push_str(code.marker());
                    cursor = item.span.end;
                    offsets.push((clean.len(), cursor));
                    if code != DiagnosticCode::ResolutionLimit || !limit_reported {
                        diagnostics.push(Diagnostic {
                            code,
                            address: None,
                            span: item.span.clone(),
                            line: item.line,
                        });
                        limit_reported |= code == DiagnosticCode::ResolutionLimit;
                    }
                }
            }
        }
        if cursor == 0 {
            return (Cow::Borrowed(text), children);
        }
        clean.push_str(&text[cursor..]);
        (Cow::Owned(clean), children)
    }
}

pub(super) struct Child<'a> {
    pub embed: &'a Embed,
    pub address: &'a str,
}

impl Embed {
    fn reader_address<'a>(&self, address: &'a str) -> &'a str {
        if self.private_pin
            && let Some((base, pin)) = address.rsplit_once('@')
            && super::citations::digest(pin)
        {
            return base;
        }
        address
    }

    // A card is derived from the checked document. Its generated address and
    // byte count are never themselves parsed as references.
    pub(super) fn card(
        &self,
        address: &str,
        revoked: &HashSet<String>,
        issues: &mut Vec<Diagnostic>,
    ) -> Option<String> {
        let span = self.card.as_ref()?;
        let (clean, _) = self
            .plan
            .redact(&self.text, revoked, issues, &mut Vec::new());
        let mut bytes = span.len();
        for item in &self.plan.0 {
            if span.contains(&item.span.start)
                && let Err(code) = item.visible(revoked)
            {
                bytes = bytes.saturating_sub(item.span.len()) + code.marker().len();
            }
        }
        let title = structure(&clean).title(&clean, address);
        Some(format!("{title} ({address}, {bytes} bytes)"))
    }
}

impl<'a> Expansion<'a> {
    pub(super) fn new(
        resolver: &'a dyn Resolver,
        options: ExpandOptions,
        projected: usize,
    ) -> Self {
        Self {
            resolver,
            options,
            projected,
            remaining: options.max_bytes,
            metadata_remaining: crate::DEFAULT_MAX_CONTENT_BYTES as usize,
            attempts: 0,
            active: Vec::new(),
            calls_left: MAX_RESOLUTIONS,
            passage_remaining: options.max_bytes,
            target_remaining: options.max_bytes,
            denied_requests: HashSet::new(),
            revoked: HashSet::new(),
        }
    }

    pub(super) fn checked(&mut self, source: &str) -> Plan {
        let refs = reader(source).references;
        let mut plan = self.prepare(&refs, true);
        self.start_delivery();
        self.recheck(source, &mut plan);
        plan
    }

    pub(super) fn prepare(&mut self, refs: &[Reference<'_>], allow_embeds: bool) -> Plan {
        let mut items = Vec::with_capacity(refs.len());
        for r in refs {
            items.push(Occurrence {
                span: r.span.clone(),
                line: r.line,
                result: self.include(r, allow_embeds).map(Box::new),
            });
        }
        Plan(items)
    }

    fn include(
        &mut self,
        r: &Reference<'_>,
        allow_embeds: bool,
    ) -> Result<Inclusion, DiagnosticCode> {
        let view = if allow_embeds && r.kind == ReferenceKind::Embed {
            Some(self.view(r)?)
        } else {
            None
        };
        let found = self.lookup(r)?;
        // Reserve a delivery call before any nested work can spend it.
        self.calls_left = self
            .calls_left
            .checked_sub(1)
            .ok_or(DiagnosticCode::ResolutionLimit)?;
        let mut pin_checks = Plan(Vec::new());
        let embed = if let Some(view) = view {
            Some(self.select_view(r, &found, view)?)
        } else {
            // A link exposes its pin verbatim. The start offset also measures the prefix.
            let end = match r.akb_pin() {
                Some(AkbPin::Digest(_)) => found.body.len(),
                _ => r.passage.as_ref().map_or(0, |p| p.bytes.end),
            };
            if found.body[..end].contains(['[', '#', '@']) {
                let mut refs = reader(&found.body).references;
                refs.retain(|nested| nested.span.start < end);
                if !refs.is_empty() {
                    if self.active.len() >= usize::from(self.options.max_depth) {
                        return Err(DiagnosticCode::DepthLimit);
                    }
                    self.active.push(found.binding.address.as_str().into());
                    pin_checks = self.prepare(&refs, false);
                    self.active.pop();
                }
            }
            None
        };
        Ok(Inclusion {
            binding: found.binding,
            pin_checks,
            embed,
        })
    }

    pub(super) fn start_delivery(&mut self) {
        self.target_remaining = self.options.max_bytes;
        self.passage_remaining = self.options.max_bytes;
        self.metadata_remaining = crate::DEFAULT_MAX_CONTENT_BYTES as usize;
    }

    // No output is committed until all occurrences, including nested ones,
    // have had their delivery check. A late denial invalidates earlier copies.
    pub(super) fn recheck(&mut self, source: &str, plan: &mut Plan) {
        for item in &mut plan.0 {
            let Ok(inclusion) = &item.result else {
                continue;
            };
            let r = item.reference(source);
            let code = match self.resolve_target(&r) {
                Ok(fresh)
                    if !self.denied_requests.contains(r.address)
                        && fresh.binding == inclusion.binding =>
                {
                    if let Ok(inclusion) = &mut item.result {
                        if let Some(embed) = &mut inclusion.embed {
                            self.recheck(&embed.text, &mut embed.plan);
                        } else {
                            self.recheck(&fresh.body, &mut inclusion.pin_checks);
                        }
                    }
                    continue;
                }
                Ok(_) => DiagnosticCode::Missing,
                Err(code) => code,
            };
            self.revoked.insert(inclusion.binding.address.clone());
            item.result = Err(code);
        }
    }

    pub(super) fn lookup(&mut self, r: &Reference<'_>) -> Result<Lookup, DiagnosticCode> {
        self.calls_left = self
            .calls_left
            .checked_sub(1)
            .ok_or(DiagnosticCode::ResolutionLimit)?;
        let result = self.resolve_target(r);
        if matches!(result, Err(DiagnosticCode::Missing)) {
            self.denied_requests.insert(r.address.into());
        }
        result
    }

    fn resolve_target(&mut self, r: &Reference<'_>) -> Result<Lookup, DiagnosticCode> {
        if self.target_remaining == 0 && r.passage.is_none() {
            return Err(DiagnosticCode::ByteLimit);
        }
        let (body, address, supplied_hash, status) =
            if r.passage.is_some() || matches!(r.akb_pin(), Some(AkbPin::Digest(_))) {
                let doc = if let Some(AkbPin::Digest(pin)) = r.akb_pin() {
                    self.resolver
                        .resolve_digest(r)
                        .ok_or(DiagnosticCode::Missing)?
                        .verify(r, pin)?
                } else {
                    self.resolver
                        .resolve_citation(r)
                        .ok_or(DiagnosticCode::Missing)?
                };
                if Some(doc.revision.as_str()) != r.revision {
                    return Err(DiagnosticCode::Missing);
                }
                let status = match doc.state {
                    RevisionState::Current => CitationStatus::Current,
                    RevisionState::Changed => CitationStatus::Changed,
                    RevisionState::Replaced { successor } => CitationStatus::Replaced {
                        successor: successor.into(),
                    },
                };
                (doc.text, doc.address, None, status)
            } else {
                let Resolution::Found {
                    text,
                    address,
                    hash,
                } = self.resolver.resolve(r)
                else {
                    return Err(DiagnosticCode::Missing);
                };
                (text, address, Some(hash), CitationStatus::Current)
            };
        let successor = match &status {
            CitationStatus::Replaced { successor } => successor.len(),
            _ => 0,
        };
        self.metadata_remaining = self
            .metadata_remaining
            .checked_sub(
                address
                    .len()
                    .saturating_add(supplied_hash.as_ref().map_or(64, String::len))
                    .saturating_add(successor),
            )
            .ok_or(DiagnosticCode::ByteLimit)?;
        let text = if let Some(passage) = &r.passage {
            let bytes = body
                .get(passage.bytes.clone())
                .ok_or(DiagnosticCode::PassageNotFound)?;
            self.passage_remaining = self
                .passage_remaining
                .checked_sub(bytes.len())
                .ok_or(DiagnosticCode::ByteLimit)?;
            if crate::hash_content(bytes) != passage.sha256 {
                return Err(DiagnosticCode::PassageNotFound);
            }
            Some(Arc::from(bytes))
        } else {
            if body.len() > self.target_remaining {
                self.target_remaining = 0;
                return Err(DiagnosticCode::ByteLimit);
            }
            self.target_remaining -= body.len();
            None
        };
        // A host-provided provenance hash alone cannot prove the body stayed put.
        let body_hash = crate::hash_content(&body);
        Ok(Lookup {
            binding: Binding {
                address,
                supplied_hash,
                body_hash,
                status,
            },
            body,
            text,
        })
    }

    fn view(&mut self, r: &Reference<'_>) -> Result<View, DiagnosticCode> {
        if self.active.len() >= usize::from(self.options.max_depth) {
            return Err(DiagnosticCode::DepthLimit);
        }
        if self.attempts >= MAX_EMBEDS {
            return Err(DiagnosticCode::EmbedLimit);
        }
        self.attempts += 1;
        let view = match r.view {
            None | Some("" | "full") if r.passage.is_some() => View::Full,
            _ if r.passage.is_some() => return Err(DiagnosticCode::UnknownView),
            None | Some("") => self.options.default_view,
            Some("full") => View::Full,
            Some("outline") => View::Outline,
            Some("summary") => View::Summary,
            Some("card") => View::Card,
            _ => return Err(DiagnosticCode::UnknownView),
        };
        Ok(view)
    }

    fn select_view(
        &mut self,
        r: &Reference<'_>,
        found: &Lookup,
        view: View,
    ) -> Result<Embed, DiagnosticCode> {
        let address = &found.binding.address;
        let text = &found.body;
        if self.active.iter().any(|a| a.as_ref() == address) {
            return Err(DiagnosticCode::Cycle);
        }
        let mut card = None;
        let mut nested = None;
        let mut private_pin = false;
        let replacement = if let Some(passage) = &r.passage {
            // The fingerprint authenticates the requested bytes. Project whole
            // nested tokens so neither end of the excerpt can bypass a check.
            let mut span = passage.bytes.clone();
            let mut refs = reader(text).references;
            private_pin = refs.iter().any(|nested| nested.span.start < span.end);
            refs.retain(|r| r.span.start < span.end && r.span.end > span.start);
            if let (Some(first), Some(last)) = (refs.first(), refs.last()) {
                span.start = span.start.min(first.span.start);
                span.end = span.end.max(last.span.end);
            }
            nested = Some((span.start, refs));
            Cow::Borrowed(&text[span])
        } else {
            select(text, r.fragment, view, &mut card)?
        };
        let base = self.projected.saturating_sub(r.span.len());
        if replacement.len() > self.remaining || base > self.options.max_bytes - replacement.len() {
            return Err(DiagnosticCode::ByteLimit);
        }
        self.projected = base + replacement.len();
        self.remaining -= replacement.len();
        let index = self.attempts;
        self.active.push(address.as_str().into());
        let passage = nested
            .as_ref()
            .zip(r.passage.as_ref())
            .map(|((start, _), p)| p.bytes.start - start..p.bytes.end - start);
        let plan = if let Some((start, refs)) = nested {
            let mut plan = self.prepare(&refs, false);
            for item in &mut plan.0 {
                item.span = item.span.start - start..item.span.end - start;
            }
            plan
        } else {
            self.prepare(&reader(&replacement).references, view == View::Full)
        };
        self.active.pop();
        if matches!(r.akb_pin(), Some(AkbPin::Digest(_)))
            || address
                .rsplit_once('@')
                .is_some_and(|(_, pin)| super::citations::digest(pin))
        {
            private_pin |= card.is_some() || replacement != text.as_str() || !plan.0.is_empty();
        }
        Ok(Embed {
            text: replacement.into_owned(),
            card,
            passage,
            private_pin,
            index,
            plan,
        })
    }
}

fn select<'a>(
    text: &'a str,
    fragment: Option<&str>,
    view: View,
    card: &mut Option<Span>,
) -> Result<Cow<'a, str>, DiagnosticCode> {
    let fragment = fragment.filter(|s| !s.is_empty());
    if view == View::Full && fragment.is_none() {
        return Ok(Cow::Borrowed(text));
    }
    let doc = scan(text);
    let span = if let Some(fragment) = fragment {
        fragment_span(&doc.fragments(text.len()), fragment)
            .cloned()
            .ok_or(DiagnosticCode::Missing)?
    } else {
        0..text.len()
    };
    let selected = &text[span.clone()];
    Ok(match view {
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
                doc.field(text, "summary")
                    .or_else(|| doc.field(text, "description"))
                    .unwrap_or_else(|| Cow::Borrowed(paragraph(text, &doc)))
            } else {
                Cow::Borrowed(paragraph(selected, &scan(selected)))
            }
        }
        View::Card => {
            *card = Some(span);
            Cow::Borrowed(text)
        }
    })
}

fn paragraph<'a>(text: &'a str, doc: &LmdDoc<'_>) -> &'a str {
    doc.first_paragraph
        .clone()
        .map_or("", |span| text[span].trim())
}
