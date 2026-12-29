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

    /// Select a separate byte store for current, immutable documents only.
    /// Route selection must be stable. Deny in authorize, never by falling back
    /// to a combined resolver. Keep section objects on resolve_digest.
    fn immutable_source(&self, _reference: &Reference<'_>) -> Option<&dyn ImmutableSource> {
        None
    }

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

/// Host-only identifiers, never bearer credentials. All fields participate in
/// byte reuse and must match again at delivery.
#[derive(PartialEq, Eq, Hash)]
pub struct SourceKey {
    pub project: String,
    pub subject: String,
    pub binding: String,
    pub route: String,
    pub version: String,
    pub grant: String,
    /// Exact UTF-8 passage range, or None for the whole document.
    pub range: Option<Span>,
    /// Reader-safe canonical address shared by all routes to the same record.
    pub address: String,
    /// Revision actually served for a pinned request, independent of version ID.
    pub revision: Option<String>,
}

/// A fresh access check is mandatory even when the bytes are already available.
pub trait ImmutableSource {
    /// Return the exact authorized identity, or None for missing or denied.
    fn authorize(&self, reference: &Reference<'_>, check: Check) -> Option<SourceKey>;
    /// Load the complete immutable UTF-8 document identified by this key.
    fn load(&self, key: &SourceKey) -> Option<String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Admission,
    Delivery,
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
    plan.write(source, &mut HashSet::new(), &mut result);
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
/// A render that loses access to a document midway starts over without it.
const MAX_TRIES: usize = 4;

// Host-only evidence. A verified document may still have a much smaller reader view.
#[derive(PartialEq, Eq)]
pub(super) struct Binding {
    key: Option<Arc<SourceKey>>,
    address: String,
    supplied_hash: Option<String>,
    body_hash: String,
    pub status: CitationStatus,
}

pub(super) struct Lookup {
    pub binding: Binding,
    pub text: Option<Arc<str>>,
    body: Arc<String>,
}

pub(super) struct Expansion<'a> {
    resolver: &'a dyn Resolver,
    options: ExpandOptions,
    projected: usize,
    remaining: usize,
    metadata_remaining: usize,
    attempts: usize,
    embed_index: usize,
    active: Vec<Arc<str>>,
    calls_left: usize,
    passage_remaining: usize,
    target_remaining: usize,
    pin_remaining: usize,
    cache_remaining: usize,
    cached_bytes: HashMap<Arc<SourceKey>, Arc<String>>,
    denied_requests: HashSet<String>,
    // Refused in an earlier try. The host is not asked about these again.
    refused: HashSet<String>,
    // Canonical addresses supplied for each request in this try.
    granted: HashMap<String, HashSet<String>>,
    // The address granted by the latest host call, even if that target then failed.
    last_grant: Option<String>,
    // Granted and then refused. Later tries treat these as missing from the start.
    withdrawn: HashSet<String>,
    // This try used a document that it later lost, so its output is discarded.
    tainted: bool,
    halted: bool,
}

pub(super) struct Plan(Vec<Occurrence>);

struct Occurrence {
    span: Span,
    source_offset: usize,
    line: usize,
    attempted_embed: bool,
    result: Result<Box<Inclusion>, DiagnosticCode>,
    unshown: Option<Unshown>,
}

/// Granted but not shown. It spent budget, so its access is checked again too.
enum Unshown {
    Loaded(Box<Binding>),
    /// The canonical address of a target that failed after the host granted it.
    Failed(String),
}

struct Inclusion {
    binding: Binding,
    pin_checks: Plan,
    pin_text: String,
    embed: Option<Embed>,
}

pub(super) struct Embed {
    pub text: String,
    card: Option<Span>,
    passage: Option<Span>,
    private_pin: bool,
    allow_embeds: bool,
    pub index: usize,
    pub plan: Plan,
}

impl Occurrence {
    // Until admission, an unchecked token must project as incomplete.
    fn pending(r: &Reference<'_>, start: usize) -> Self {
        Self {
            span: start..start + r.span.len(),
            source_offset: r.span.start - start,
            line: r.line,
            attempted_embed: false,
            result: Err(DiagnosticCode::ResolutionLimit),
            unshown: None,
        }
    }

    fn reset(&mut self) {
        self.attempted_embed = false;
        self.result = Err(DiagnosticCode::ResolutionLimit);
        self.unshown = None;
    }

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
        let mut r = refs.pop().expect("planned reference in immutable source");
        if self.source_offset != 0 {
            r.map_source_spans(|span| {
                span.start += self.source_offset;
                span.end += self.source_offset;
            });
        }
        r
    }

    fn visible(&self) -> Result<&Inclusion, DiagnosticCode> {
        let item = self.result.as_deref().map_err(|code| *code)?;
        for check in &item.pin_checks.0 {
            check.visible()?;
        }
        // Do not expose even the outer pin or range of an unsafe excerpt.
        if let Some(embed) = &item.embed
            && let Some(range) = &embed.passage
        {
            for nested in &embed.plan.0 {
                if nested.span.start < range.start || nested.span.end > range.end {
                    nested.visible()?;
                }
            }
        }
        Ok(item)
    }
}

impl Plan {
    pub(super) fn pending(refs: &[Reference<'_>], offset: usize) -> Self {
        Self(
            refs.iter()
                .map(|r| Occurrence::pending(r, r.span.start - offset))
                .collect(),
        )
    }

    pub(super) fn truncated(&self) -> bool {
        self.0.iter().any(|item| match &item.result {
            Err(code) => code.is_limit(),
            Ok(inclusion) => {
                inclusion.pin_checks.truncated()
                    || inclusion.embed.as_ref().is_some_and(|e| e.plan.truncated())
            }
        })
    }

    pub(super) fn reader_spans(&self, inline: bool) -> impl Iterator<Item = Option<super::Span>> {
        let mut cursor = 0;
        let mut projected = 0;
        self.0.iter().map(move |item| {
            projected += item.span.start - cursor;
            cursor = item.span.end;
            let start = projected;
            match item.visible() {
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
        inline: bool,
    ) -> LmdDoc<'a> {
        let mut doc = structure(clean);
        for (item, span) in self.0.iter().zip(self.reader_spans(inline)) {
            if let Some(span) = span {
                let mut r = item.reference(original);
                r.span = span;
                doc.references.push(r);
            }
        }
        doc
    }

    fn write(&self, text: &str, used: &mut HashSet<Source>, out: &mut Expanded) {
        let mut cursor = 0;
        for item in &self.0 {
            out.text.push_str(&text[cursor..item.span.start]);
            match item.visible() {
                Ok(inclusion) => {
                    if let Some(embed) = &inclusion.embed {
                        let address = embed.reader_address(&inclusion.binding.address);
                        let offset = out.text.len();
                        let position = out.sources.len();
                        let start = out.diagnostics.len();
                        if let Some(card) = embed.card(address, &mut out.diagnostics) {
                            out.text.push_str(&card);
                        } else {
                            embed.plan.write(&embed.text, used, out);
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
        diagnostics: &mut Vec<Diagnostic>,
        offsets: &mut Vec<(usize, usize)>,
    ) -> (Cow<'a, str>, HashMap<usize, Child<'a>>) {
        let mut clean = String::new();
        let mut children = HashMap::new();
        let mut cursor = 0;
        let mut limit_reported = false;
        for item in &self.0 {
            match item.visible() {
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
    pub(super) fn card(&self, address: &str, issues: &mut Vec<Diagnostic>) -> Option<String> {
        let span = self.card.as_ref()?;
        let (clean, _) = self.plan.redact(&self.text, issues, &mut Vec::new());
        let mut bytes = span.len();
        for item in &self.plan.0 {
            if span.contains(&item.span.start)
                && let Err(code) = item.visible()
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
            embed_index: 0,
            active: Vec::new(),
            calls_left: MAX_RESOLUTIONS,
            passage_remaining: options.max_bytes,
            target_remaining: options.max_bytes,
            pin_remaining: options.max_bytes,
            cache_remaining: options.max_bytes,
            cached_bytes: HashMap::new(),
            denied_requests: HashSet::new(),
            refused: HashSet::new(),
            granted: HashMap::new(),
            last_grant: None,
            withdrawn: HashSet::new(),
            tainted: false,
            halted: false,
        }
    }

    pub(super) fn checked(&mut self, source: &str) -> Plan {
        let mut plan = Plan::pending(&reader(source).references, 0);
        self.check(&mut [(source, &mut plan)]);
        plan
    }

    /// Fill the plans from one consistent view of the reader's access. If a document
    /// is granted and then refused, its size could show in what its neighbours get.
    /// Discard that try and start over as if the document had never been granted.
    /// After the last try nothing is shown.
    pub(super) fn check(&mut self, roots: &mut [(&str, &mut Plan)]) {
        let projected = self.projected;
        for _ in 0..MAX_TRIES {
            self.attempt(roots);
            if !self.tainted {
                return;
            }
            for (_, plan) in roots.iter_mut() {
                plan.0.iter_mut().for_each(Occurrence::reset);
            }
            let mut refused = std::mem::take(&mut self.refused);
            refused.extend(self.denied_requests.drain());
            // Every request that supplied a withdrawn document, under any alias.
            let withdrawn = &self.withdrawn;
            refused.extend(
                self.granted
                    .drain()
                    .filter(|(_, addresses)| !addresses.is_disjoint(withdrawn))
                    .map(|(request, _)| request),
            );
            *self = Self {
                refused,
                withdrawn: std::mem::take(&mut self.withdrawn),
                ..Self::new(self.resolver, self.options, projected)
            };
        }
    }

    // One budget spans the whole corpus. Finish each root pass before any
    // child can spend calls or bytes needed by a later independent sibling.
    fn attempt(&mut self, roots: &mut [(&str, &mut Plan)]) {
        for (source, plan) in roots.iter_mut() {
            self.admit(source, plan, true);
        }
        for (_, plan) in roots.iter_mut() {
            self.descend(plan, Check::Admission);
        }
        self.target_remaining = self.options.max_bytes;
        self.passage_remaining = self.options.max_bytes;
        self.metadata_remaining = crate::DEFAULT_MAX_CONTENT_BYTES as usize;
        for (source, plan) in roots.iter_mut() {
            self.recheck(source, plan);
        }
        for (_, plan) in roots {
            self.descend(plan, Check::Delivery);
        }
    }

    fn admit(&mut self, source: &str, plan: &mut Plan, allow_embeds: bool) {
        for item in &mut plan.0 {
            if self.calls_left == 0 {
                break;
            }
            let before = self.attempts;
            let r = item.reference(source);
            item.result = self
                .include(&r, allow_embeds, &mut item.unshown)
                .map(Box::new);
            item.attempted_embed = self.attempts != before;
        }
    }

    fn descend(&mut self, plan: &mut Plan, check: Check) {
        for item in &mut plan.0 {
            // HTML scopes follow depth-first attempt order, including failed embeds.
            if check == Check::Admission && item.attempted_embed {
                self.embed_index += 1;
                if let Ok(inclusion) = &mut item.result
                    && let Some(embed) = &mut inclusion.embed
                {
                    embed.index = self.embed_index;
                }
            }
            let Ok(inclusion) = &mut item.result else {
                continue;
            };
            let (source, children, allow_embeds) = match &mut inclusion.embed {
                Some(embed) => (&embed.text, &mut embed.plan, embed.allow_embeds),
                None => (&inclusion.pin_text, &mut inclusion.pin_checks, false),
            };
            if !children.0.is_empty() {
                self.active.push(inclusion.binding.address.as_str().into());
                match check {
                    Check::Admission => self.admit(source, children, allow_embeds),
                    Check::Delivery => self.recheck(source, children),
                }
                self.descend(children, check);
                self.active.pop();
            }
        }
    }

    fn include(
        &mut self,
        r: &Reference<'_>,
        allow_embeds: bool,
        unshown: &mut Option<Unshown>,
    ) -> Result<Inclusion, DiagnosticCode> {
        let view = if allow_embeds && r.kind == ReferenceKind::Embed {
            Some(self.view(r)?)
        } else {
            None
        };
        let found = self.lookup(r);
        let mut granted = self.last_grant.take();
        if matches!(found, Err(DiagnosticCode::Missing)) {
            self.denied_requests.insert(r.address.into());
            granted = None;
        }
        // The same request was both granted and refused, in either order.
        if self.denied_requests.contains(r.address)
            && let Some(addresses) = self.granted.remove(r.address)
        {
            self.withdrawn.extend(addresses);
            self.tainted = true;
        }
        // Reserve a delivery call before any nested work can spend it.
        if granted.is_some() {
            self.calls_left = self
                .calls_left
                .checked_sub(1)
                .ok_or(DiagnosticCode::ResolutionLimit)?;
        }
        if found.is_err() {
            *unshown = granted.map(Unshown::Failed);
        }
        let found = found?;
        match self.prepare(r, &found, view) {
            Ok((pin_checks, pin_text, embed)) => Ok(Inclusion {
                binding: found.binding,
                pin_checks,
                pin_text,
                embed,
            }),
            Err(code) => {
                *unshown = Some(Unshown::Loaded(Box::new(found.binding)));
                Err(code)
            }
        }
    }

    fn prepare(
        &mut self,
        r: &Reference<'_>,
        found: &Lookup,
        view: Option<View>,
    ) -> Result<(Plan, String, Option<Embed>), DiagnosticCode> {
        let mut pin_checks = Plan(Vec::new());
        let mut pin_text = String::new();
        let embed = if let Some(view) = view {
            Some(self.select_view(r, found, view)?)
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
                    // One extra unchecked token suffices to withhold an oversized pin.
                    refs.truncate(self.calls_left + 1);
                    for nested in &refs {
                        let token = &found.body[nested.span.clone()];
                        self.pin_remaining = self
                            .pin_remaining
                            .checked_sub(token.len())
                            .ok_or(DiagnosticCode::ByteLimit)?;
                        let start = pin_text.len();
                        pin_text.push_str(token);
                        pin_checks.0.push(Occurrence::pending(nested, start));
                    }
                }
            }
            None
        };
        Ok((pin_checks, pin_text, embed))
    }

    fn recheck(&mut self, source: &str, plan: &Plan) {
        for item in &plan.0 {
            if self.halted {
                return;
            }
            let admitted = match (&item.result, &item.unshown) {
                (Ok(inclusion), _) => Ok(&inclusion.binding),
                (_, Some(Unshown::Loaded(binding))) => Ok(&**binding),
                (_, Some(Unshown::Failed(address))) => Err(address),
                _ => continue,
            };
            let fresh =
                self.resolve_target(&item.reference(source), Check::Delivery, admitted.ok());
            let granted = self.last_grant.take();
            match (fresh, admitted) {
                (Ok(fresh), Ok(binding)) if fresh.binding == *binding => continue,
                // Nothing of it is shown, so only its access matters.
                (_, Err(address)) if granted.as_ref() == Some(address) => continue,
                // Only a changed document can overrun the budget that admission
                // stayed within. After an earlier change, this one may be innocent.
                (Err(code), _) if code.is_limit() => {
                    self.halted = true;
                    if self.tainted {
                        return;
                    }
                }
                _ => {}
            }
            let address = admitted.map_or_else(|address| address, |b| &b.address);
            self.withdrawn.insert(address.clone());
            self.tainted = true;
        }
    }

    pub(super) fn lookup(&mut self, r: &Reference<'_>) -> Result<Lookup, DiagnosticCode> {
        self.calls_left = self
            .calls_left
            .checked_sub(1)
            .ok_or(DiagnosticCode::ResolutionLimit)?;
        if self.refused.contains(r.address) {
            return Err(DiagnosticCode::Missing);
        }
        self.resolve_target(r, Check::Admission, None)
    }

    // A withdrawn document has to fail before it spends anything but the call.
    fn grant(&mut self, r: &Reference<'_>, address: &str) -> Result<(), DiagnosticCode> {
        if self.withdrawn.contains(address) {
            return Err(DiagnosticCode::Missing);
        }
        self.granted
            .entry(r.address.into())
            .or_default()
            .insert(address.into());
        self.last_grant = Some(address.into());
        Ok(())
    }

    fn authorize(
        &mut self,
        store: &dyn ImmutableSource,
        r: &Reference<'_>,
        check: Check,
        admitted: Option<&Binding>,
    ) -> Result<SourceKey, DiagnosticCode> {
        let identity = store.authorize(r, check).ok_or(DiagnosticCode::Missing)?;
        if identity.range.as_ref() != r.passage.as_ref().map(|p| &p.bytes)
            || identity.revision.as_deref() != r.revision
            || admitted.is_some_and(|old| old.key.as_deref() != Some(&identity))
        {
            return Err(DiagnosticCode::Missing);
        }
        self.grant(r, &identity.address)?;
        self.metadata_remaining = self
            .metadata_remaining
            .checked_sub(identity.revision.as_ref().map_or(0, String::len))
            .ok_or(DiagnosticCode::ByteLimit)?;
        for field in [
            &identity.project,
            &identity.subject,
            &identity.binding,
            &identity.route,
            &identity.version,
            &identity.grant,
            &identity.address,
        ] {
            if field.is_empty() {
                return Err(DiagnosticCode::Missing);
            }
            self.metadata_remaining = self
                .metadata_remaining
                .checked_sub(field.len())
                .ok_or(DiagnosticCode::ByteLimit)?;
        }
        Ok(identity)
    }

    fn resolve_target(
        &mut self,
        r: &Reference<'_>,
        check: Check,
        admitted: Option<&Binding>,
    ) -> Result<Lookup, DiagnosticCode> {
        if check == Check::Admission && self.target_remaining == 0 && r.passage.is_none() {
            return Err(DiagnosticCode::ByteLimit);
        }
        let mut key = None;
        let (body, address, supplied_hash, status) =
            if let Some(store) = self.resolver.immutable_source(r) {
                let identity = self.authorize(store, r, check, admitted)?;
                // Access is all that matters for a target that already failed.
                if check == Check::Delivery && admitted.is_none() {
                    return Err(DiagnosticCode::Missing);
                }
                let text = self
                    .cached_bytes
                    .get(&identity)
                    .cloned()
                    .or_else(|| store.load(&identity).map(Arc::new))
                    .ok_or(DiagnosticCode::Missing)?;
                let address = identity.address.clone();
                key = Some(Arc::new(identity));
                (text, address, None, CitationStatus::Current)
            } else if admitted.is_some_and(|old| old.key.is_some()) {
                return Err(DiagnosticCode::Missing);
            } else if r.passage.is_some() || matches!(r.akb_pin(), Some(AkbPin::Digest(_))) {
                let doc = if let Some(AkbPin::Digest(pin)) = r.akb_pin() {
                    let target = self
                        .resolver
                        .resolve_digest(r)
                        .ok_or(DiagnosticCode::Missing)?;
                    let address = target.address().to_owned();
                    let doc = target.verify(r, pin);
                    // Another revision than the pinned one was never granted.
                    if !matches!(doc, Err(DiagnosticCode::Missing)) {
                        self.grant(r, &address)?;
                    }
                    doc?
                } else {
                    let doc = self
                        .resolver
                        .resolve_citation(r)
                        .ok_or(DiagnosticCode::Missing)?;
                    if Some(doc.revision.as_str()) != r.revision {
                        return Err(DiagnosticCode::Missing);
                    }
                    self.grant(r, &doc.address)?;
                    doc
                };
                let status = match doc.state {
                    RevisionState::Current => CitationStatus::Current,
                    RevisionState::Changed => CitationStatus::Changed,
                    RevisionState::Replaced { successor } => CitationStatus::Replaced {
                        successor: successor.into(),
                    },
                };
                (doc.text.into(), doc.address, None, status)
            } else {
                let Resolution::Found {
                    text,
                    address,
                    hash,
                } = self.resolver.resolve(r)
                else {
                    return Err(DiagnosticCode::Missing);
                };
                self.grant(r, &address)?;
                (text.into(), address, Some(hash), CitationStatus::Current)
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
        if let Some(identity) = &key {
            if let Some(AkbPin::Digest(pin)) = r.akb_pin()
                && body_hash != pin
            {
                return Err(DiagnosticCode::DigestMismatch);
            }
            if check == Check::Admission
                && body.capacity() <= self.cache_remaining
                && let std::collections::hash_map::Entry::Vacant(slot) =
                    self.cached_bytes.entry(identity.clone())
            {
                self.cache_remaining -= body.capacity();
                slot.insert(body.clone());
            }
        }
        Ok(Lookup {
            binding: Binding {
                key,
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
        let text = found.body.as_str();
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
        let passage = nested
            .as_ref()
            .zip(r.passage.as_ref())
            .map(|((start, _), p)| p.bytes.start - start..p.bytes.end - start);
        let plan = if let Some((start, refs)) = nested {
            Plan::pending(&refs, start)
        } else {
            Plan::pending(&reader(&replacement).references, 0)
        };
        if matches!(r.akb_pin(), Some(AkbPin::Digest(_)))
            || address
                .rsplit_once('@')
                .is_some_and(|(_, pin)| super::citations::digest(pin))
        {
            private_pin |= card.is_some() || replacement != text || !plan.0.is_empty();
        }
        Ok(Embed {
            text: replacement.into_owned(),
            card,
            allow_embeds: passage.is_none() && view == View::Full,
            passage,
            private_pin,
            index: 0,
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
