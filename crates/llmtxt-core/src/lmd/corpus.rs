use super::address::fragment_span;
use super::expand::{Expansion, Plan, incomplete};
use super::{Expanded, LmdDoc, ReferenceKind, Resolver, Span, scan};
use crate::hash_content;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Serialize)]
pub struct Edge<'a> {
    pub from: &'a str,
    /// Includes scheme and revision when present.
    pub to: &'a str,
    pub kind: ReferenceKind,
    pub relation: Option<&'a str>,
    pub fragment: Option<&'a str>,
    pub span: Span,
}

#[derive(Debug, Default, Serialize)]
pub struct LinkGraph<'a> {
    pub edges: Vec<Edge<'a>>,
    pub backlinks: BTreeMap<&'a str, BTreeSet<&'a str>>,
    pub dangling: Vec<String>,
    /// Some references could not be checked within the operation limits.
    pub truncated: bool,
}

struct Document<'a> {
    text: &'a str,
    doc: LmdDoc<'a>,
    fragments: BTreeMap<String, Span>,
}

fn index<'a>(docs: &[(&'a str, &'a str)], reader: bool) -> BTreeMap<&'a str, Document<'a>> {
    docs.iter()
        .map(|&(address, text)| {
            let doc = if reader {
                super::scan::reader(text)
            } else {
                scan(text)
            };
            let fragments = doc.fragments(text.len());
            (
                address,
                Document {
                    text,
                    doc,
                    fragments,
                },
            )
        })
        .collect()
}

/// Unfiltered authoring graph. Use `reader_graph` when access is restricted.
pub fn graph<'a>(docs: &[(&'a str, &'a str)]) -> LinkGraph<'a> {
    build_graph(docs, None)
}

/// Build from authorized source documents, rechecking their outgoing references.
/// Edge offsets count the neutral marker instead of a withheld token.
pub fn reader_graph<'a>(docs: &[(&'a str, &'a str)], resolver: &dyn Resolver) -> LinkGraph<'a> {
    build_graph(docs, Some(resolver))
}

fn check_corpus<'a>(
    corpus: &BTreeMap<&'a str, Document<'a>>,
    resolver: &dyn Resolver,
) -> (BTreeMap<&'a str, Plan>, HashSet<String>) {
    let mut state = Expansion::new(resolver, Default::default(), 0);
    let mut plans: BTreeMap<_, _> = corpus
        .iter()
        .map(|(&from, input)| (from, Plan::pending(&input.doc.references, 0)))
        .collect();
    let mut roots: Vec<_> = plans
        .iter_mut()
        .map(|(from, plan)| (corpus[from].text, plan))
        .collect();
    state.check(&mut roots);
    (plans, state.revoked)
}

fn build_graph<'a>(docs: &[(&'a str, &'a str)], resolver: Option<&dyn Resolver>) -> LinkGraph<'a> {
    let corpus = index(docs, resolver.is_some());
    let (plans, revoked) = resolver
        .map(|r| check_corpus(&corpus, r))
        .unwrap_or_default();
    let mut graph = LinkGraph {
        truncated: plans.values().any(|plan| plan.truncated(&revoked)),
        ..Default::default()
    };
    let mut dangling = BTreeSet::new();
    for (&from, input) in &corpus {
        let mut visible = plans.get(from).map(|p| p.reader_spans(&revoked, false));
        for r in &input.doc.references {
            let span = match &mut visible {
                Some(spans) => match spans.next() {
                    Some(Some(span)) => span,
                    _ => continue,
                },
                None => r.span.clone(),
            };
            let to = r.address;
            graph.edges.push(Edge {
                from,
                to,
                kind: r.kind,
                relation: r.relation,
                fragment: r.fragment,
                span,
            });
            graph.backlinks.entry(to).or_default().insert(from);
            match corpus.get(to) {
                None => {
                    dangling.insert(to.to_owned());
                }
                Some(dest) => {
                    if let Some(f) = r.fragment.filter(|f| !f.is_empty())
                        && fragment_span(&dest.fragments, f).is_none()
                    {
                        dangling.insert(format!("{to}#{f}"));
                    }
                }
            }
        }
    }
    graph.dangling = dangling.into_iter().collect();
    graph
}

/// Read a map address verbatim, without recursively expanding its embeds.
pub fn read<'a>(docs: &[(&str, &'a str)], address: &str) -> Option<&'a str> {
    let (target, fragment) = address.split_once('#').unwrap_or((address, ""));
    let &(_, text) = docs.iter().find(|(key, _)| *key == target)?;
    if fragment.is_empty() {
        return Some(text);
    }
    let index = scan(text).fragments(text.len());
    text.get(fragment_span(&index, fragment)?.clone())
}

/// Documents by address, then sections in source order. The budget estimates
/// tokens as ceil(UTF-8 bytes / 4), including newlines. Never emit partial rows.
pub fn map(docs: &[(&str, &str)], token_budget: usize) -> String {
    if token_budget == 0 {
        return String::new();
    }
    write_map(index(docs, false), token_budget)
}

/// Map authorized documents without deriving titles, section IDs, lengths,
/// digests or link counts from withheld references.
pub fn reader_map(docs: &[(&str, &str)], token_budget: usize, resolver: &dyn Resolver) -> Expanded {
    let mut result = Expanded::default();
    if token_budget == 0 {
        return result;
    }
    let corpus = index(docs, true);
    let (plans, revoked) = check_corpus(&corpus, resolver);
    let mut clean = BTreeMap::new();
    for (&address, input) in &corpus {
        let (text, _) = plans[address].redact(
            input.text,
            &revoked,
            &mut result.diagnostics,
            &mut Vec::new(),
        );
        clean.insert(address, text);
    }
    let mut projected = BTreeMap::new();
    for (address, input) in corpus {
        let text = &clean[address];
        let doc = plans[address].project(input.text, text, &revoked, false);
        let fragments = doc.fragments(text.len());
        projected.insert(
            address,
            Document {
                text,
                doc,
                fragments,
            },
        );
    }
    result.text = write_map(projected, token_budget);
    result.incomplete = incomplete(&result.diagnostics);
    result
}

fn write_map(corpus: BTreeMap<&str, Document<'_>>, token_budget: usize) -> String {
    let mut remaining = token_budget.saturating_mul(4);
    let mut incoming = BTreeMap::new();
    for input in corpus.values() {
        for r in &input.doc.references {
            *incoming.entry((r.address, None)).or_insert(0usize) += 1;
            if let (Some(dest), Some(f)) = (corpus.get(r.address), r.fragment)
                && let Some(span) = fragment_span(&dest.fragments, f)
            {
                let i = dest
                    .doc
                    .sections
                    .partition_point(|s| s.span.end <= span.start);
                *incoming.entry((r.address, Some(i))).or_default() += 1;
            }
        }
    }
    let mut out = String::new();
    let mut row = |address: &str, title: &str, text: &str, links_in: usize, links_out: usize| {
        let hash = hash_content(text);
        let title = title.replace(['\r', '\n', '\t'], " ");
        let address = address.replace(['\r', '\n', '\t'], " ");
        let line = format!(
            "{address}\t{title}\t{} B\t{}\tin={links_in} out={links_out}\n",
            text.len(),
            &hash[..8]
        );
        if line.len() > remaining {
            return false;
        }
        remaining -= line.len();
        out.push_str(&line);
        true
    };
    for (&address, input) in &corpus {
        let title = input.doc.title(input.text, address);
        let count = incoming.get(&(address, None)).copied().unwrap_or_default();
        if !row(
            address,
            &title,
            input.text,
            count,
            input.doc.references.len(),
        ) {
            return out;
        }
    }
    for (&address, input) in &corpus {
        let mut refs = input.doc.references.iter().peekable();
        for (i, section) in input.doc.sections.iter().enumerate() {
            let target = format!("{address}#{}", section.id);
            let title = if section.id.as_ref() == "s0" {
                "Preamble"
            } else if section.title.is_empty() {
                &section.id
            } else {
                section.title
            };
            let text = &input.text[section.span.clone()];
            let count = incoming
                .get(&(address, Some(i)))
                .copied()
                .unwrap_or_default();
            let mut outgoing = 0;
            while refs.next_if(|r| r.span.start < section.span.end).is_some() {
                outgoing += 1;
            }
            if !row(&target, title, text, count, outgoing) {
                return out;
            }
        }
    }
    out
}
