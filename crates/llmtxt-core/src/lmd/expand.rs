use super::address::fragment_span;
use super::{
    AkbPin, CitationStatus, CitationTarget, Diagnostic, DiagnosticCode, DigestTarget, LmdDoc,
    Reference, ReferenceKind, RevisionState, scan,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// The host checks permissions, interprets schemes and pins, and supplies the
/// entire document at the requested revision. LMD selects the fragment and view.
pub trait Resolver {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution;

    /// Return the requested revision and its standing, or None for missing
    /// or forbidden. Existing resolvers fail closed for checked citations.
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
    let mut state = Expansion::new(resolver, options, source.len(), false);
    let mut result = Expanded::default();
    state.render(source, &mut HashSet::new(), &mut result);
    result
}

// Also bound attempts that return no bytes, fail, or produce a tiny view.
const MAX_EMBEDS: usize = 256;
const MAX_RESOLUTIONS: usize = 1024;

type Quote = Result<(String, Arc<str>), DiagnosticCode>;
type Cached = Result<(Rc<Resolution>, CitationStatus), DiagnosticCode>;

pub(super) struct Lookup {
    pub resolved: Rc<Resolution>,
    pub status: CitationStatus,
    pub text: Option<Arc<str>>,
}

pub(super) struct Expansion<'a> {
    resolver: &'a dyn Resolver,
    options: ExpandOptions,
    projected: usize,
    remaining: usize,
    scan_remaining: usize,
    attempts: usize,
    pub(super) active: Vec<Arc<str>>,
    cache_plain: bool,
    cache: HashMap<(bool, String), Cached>,
    planned: HashMap<String, Vec<super::Span>>,
    passages: HashMap<(String, super::Span), Quote>,
    lookups: usize,
    passage_remaining: usize,
    cache_remaining: usize,
    pub(super) resolution_limit_reported: bool,
}

pub(super) struct Embed {
    pub text: String,
    pub source: Source,
    pub full: bool,
    pub index: usize,
}

impl<'a> Expansion<'a> {
    pub(super) fn new(
        resolver: &'a dyn Resolver,
        options: ExpandOptions,
        projected: usize,
        cache: bool,
    ) -> Self {
        Self {
            resolver,
            options,
            projected,
            remaining: options.max_bytes,
            scan_remaining: options.max_bytes,
            attempts: 0,
            active: Vec::new(),
            cache_plain: cache,
            cache: HashMap::new(),
            planned: HashMap::new(),
            passages: HashMap::new(),
            lookups: 0,
            passage_remaining: options.max_bytes,
            cache_remaining: options.max_bytes,
            resolution_limit_reported: false,
        }
    }

    fn render(&mut self, text: &str, used: &mut HashSet<Source>, result: &mut Expanded) {
        let mut cursor = 0;
        let doc = scan(text);
        self.plan(&doc.references);
        for r in &doc.references {
            if r.kind != ReferenceKind::Embed {
                continue;
            }
            result.text.push_str(&text[cursor..r.span.start]);
            match self.embed(r) {
                Ok(embed) => {
                    if used.insert(embed.source.clone()) {
                        result.sources.push(embed.source.clone());
                    }
                    if embed.full {
                        self.active.push(embed.source.address.into());
                        self.render(&embed.text, used, result);
                        self.active.pop();
                    } else {
                        result.text.push_str(&embed.text);
                    }
                }
                Err(code) => {
                    result.text.push_str(&text[r.span.clone()]);
                    result.diagnostics.push(Diagnostic {
                        code,
                        address: self.active.last().cloned(),
                        span: r.span.clone(),
                        line: r.line,
                    });
                }
            }
            cursor = r.span.end;
        }
        result.text.push_str(&text[cursor..]);
    }

    // Collect ranges before resolving so a large pinned document can be
    // dropped immediately after extracting its requested passages.
    pub(super) fn plan(&mut self, refs: &[Reference<'_>]) {
        for r in refs {
            if let Some(p) = &r.passage
                && (self.cache_plain || r.kind == ReferenceKind::Embed)
                && !self
                    .passages
                    .contains_key(&(r.address.into(), p.bytes.clone()))
            {
                self.planned
                    .entry(r.address.into())
                    .or_default()
                    .push(p.bytes.clone());
            }
        }
    }

    fn extract(&mut self, address: &str, body: &str) {
        let Some(spans) = self.planned.remove(address) else {
            return;
        };
        for span in spans {
            self.passages
                .entry((address.into(), span.clone()))
                .or_insert_with(|| {
                    let bytes = body.get(span).ok_or(DiagnosticCode::PassageNotFound)?;
                    self.passage_remaining = self
                        .passage_remaining
                        .checked_sub(bytes.len())
                        .ok_or(DiagnosticCode::ByteLimit)?;
                    Ok((crate::hash_content(bytes), Arc::from(bytes)))
                });
        }
    }

    pub(super) fn lookup(&mut self, r: &Reference<'_>) -> Result<Lookup, DiagnosticCode> {
        let (resolved, status) = self.fetch(r)?;
        let mut text = None;
        if matches!(resolved.as_ref(), Resolution::Found { .. })
            && let Some(p) = &r.passage
        {
            let (hash, quoted) = self
                .passages
                .get(&(r.address.into(), p.bytes.clone()))
                .ok_or(DiagnosticCode::PassageNotFound)?
                .as_ref()
                .map_err(|code| *code)?;
            if hash != p.sha256 {
                return Err(DiagnosticCode::PassageNotFound);
            }
            text = Some(quoted.clone());
        }
        Ok(Lookup {
            resolved,
            status,
            text,
        })
    }

    fn fetch(&mut self, r: &Reference<'_>) -> Cached {
        if !self.cache_plain
            && r.passage.is_none()
            && !matches!(r.akb_pin(), Some(AkbPin::Digest(_)))
        {
            return Ok((Rc::new(self.resolver.resolve(r)), CitationStatus::Current));
        }
        // A normal link must never satisfy a checked lookup of the same pin.
        let key = (r.passage.is_some(), r.address.to_owned());
        if let Some(found) = self.cache.get(&key) {
            // A nested document may request a range unseen in its parent.
            if !key.0
                || !self.planned.contains_key(r.address)
                || !matches!(found, Ok((value, _)) if matches!(value.as_ref(), Resolution::Found { .. }))
            {
                return found.clone();
            }
        }
        if self.lookups >= MAX_RESOLUTIONS {
            return Err(DiagnosticCode::ResolutionLimit);
        }
        if self.cache_remaining == 0 && r.passage.is_none() {
            return Err(DiagnosticCode::ByteLimit);
        }
        self.lookups += 1;
        let result = self.resolve_target(r);
        self.cache.insert(key, result.clone());
        result
    }

    fn resolve_target(&mut self, r: &Reference<'_>) -> Cached {
        let missing = || Ok((Rc::new(Resolution::Missing), CitationStatus::Missing));
        let digest = matches!(r.akb_pin(), Some(AkbPin::Digest(_)));
        let (mut text, address, mut hash, status) = if r.passage.is_some() || digest {
            let (doc, address) = if let Some(AkbPin::Digest(pin)) = r.akb_pin() {
                let Some(target) = self.resolver.resolve_digest(r) else {
                    return missing();
                };
                target.verify(r, pin)?
            } else {
                let Some(doc) = self.resolver.resolve_citation(r) else {
                    return missing();
                };
                (doc, r.address.to_owned())
            };
            if Some(doc.revision.as_str()) != r.revision {
                return missing();
            }
            let status = match doc.state {
                RevisionState::Current => CitationStatus::Current,
                RevisionState::Changed => CitationStatus::Changed,
                RevisionState::Replaced { successor } => CitationStatus::Replaced {
                    successor: successor.into(),
                },
            };
            (doc.text, address, String::new(), status)
        } else {
            let Resolution::Found {
                text,
                address,
                hash,
            } = self.resolver.resolve(r)
            else {
                return missing();
            };
            (text, address, hash, CitationStatus::Current)
        };
        let metadata = match &status {
            CitationStatus::Replaced { successor } => successor.len(),
            _ if r.passage.is_some() => 0,
            _ => address.len().saturating_add(hash.len()),
        };
        let cost = if r.passage.is_some() {
            metadata
        } else {
            text.len().saturating_add(metadata)
        };
        if cost > self.cache_remaining {
            self.cache_remaining = 0;
            return Err(DiagnosticCode::ByteLimit);
        }
        self.cache_remaining -= cost;
        if digest || r.passage.is_some() {
            hash = crate::hash_content(&text);
        }
        if r.passage.is_some() {
            self.extract(r.address, &text);
            text = String::new();
        }
        Ok((
            Rc::new(Resolution::Found {
                text,
                address,
                hash,
            }),
            status,
        ))
    }

    pub(super) fn embed(&mut self, r: &Reference<'_>) -> Result<Embed, DiagnosticCode> {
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
        if self.scan_remaining == 0 && r.passage.is_none() {
            return Err(DiagnosticCode::ByteLimit);
        }
        let resolution = self.lookup(r)?;
        let Resolution::Found {
            text,
            address,
            hash,
        } = resolution.resolved.as_ref()
        else {
            return Err(DiagnosticCode::Missing);
        };
        if self.active.iter().any(|a| a.as_ref() == address) {
            return Err(DiagnosticCode::Cycle);
        }
        let replacement = if let Some(passage) = resolution.text.as_deref() {
            Cow::Borrowed(passage)
        } else {
            // A fresh Markdown view still incurs a scan on every embed.
            if text.len() > self.scan_remaining {
                self.scan_remaining = 0;
                return Err(DiagnosticCode::ByteLimit);
            }
            self.scan_remaining -= text.len();
            select(text, address, r.fragment, view)?
        };
        let base = self.projected.saturating_sub(r.span.len());
        if replacement.len() > self.remaining || base > self.options.max_bytes - replacement.len() {
            return Err(DiagnosticCode::ByteLimit);
        }
        self.projected = base + replacement.len();
        self.remaining -= replacement.len();
        Ok(Embed {
            text: replacement.into_owned(),
            source: Source {
                address: address.clone(),
                hash: hash.clone(),
            },
            full: view == View::Full && r.passage.is_none(),
            index: self.attempts,
        })
    }
}

fn select<'a>(
    text: &'a str,
    address: &str,
    fragment: Option<&str>,
    view: View,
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
            let title = doc.title(text, address);
            Cow::Owned(format!("{title} ({address}, {} bytes)", selected.len()))
        }
    })
}

fn paragraph<'a>(text: &'a str, doc: &LmdDoc<'_>) -> &'a str {
    doc.first_paragraph
        .clone()
        .map_or("", |span| text[span].trim())
}
