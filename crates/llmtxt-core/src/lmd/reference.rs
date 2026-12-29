use super::scan::{letter_or_number, name};
use super::{Passage, citations::valid_revision};
use super::{Reference, ReferenceKind, Span};

fn escaped(before: &str) -> bool {
    before.bytes().rev().take_while(|&c| c == b'\\').count() % 2 == 1
}

fn word(c: char) -> bool {
    c == '_' || letter_or_number(c)
}

pub(super) fn references<'a>(
    source: &'a str,
    span: Span,
    line_start: usize,
    line: usize,
    refs: &mut Vec<Reference<'a>>,
) {
    let mut pos = span.start;
    while let Some(next) = source[pos..span.end].find(['[', '@', '#']) {
        let open = pos + next;
        pos = open + 1;
        let before = &source[line_start..open];
        let literal = escaped(before);
        let marker = source.as_bytes()[open];
        if marker != b'[' {
            let tail = &source[pos..span.end];
            if literal
                || before.ends_with(|c| word(c) || matches!(c, '.' | '+' | '/' | '-'))
                || !tail.starts_with(word)
            {
                continue;
            }
            // Studio's /u quantifier counts Unicode scalars, not bytes.
            let len: usize = tail
                .chars()
                .take(96)
                .take_while(|&c| word(c) || matches!(c, '/' | '-'))
                .map(char::len_utf8)
                .sum();
            pos += len;
            refs.push(Reference {
                kind: if marker == b'@' {
                    ReferenceKind::Mention
                } else {
                    ReferenceKind::Tag
                },
                address: &source[open..pos],
                target: &source[open + 1..pos],
                scheme: None,
                revision: None,
                passage: None,
                fragment: None,
                relation: None,
                target_span: open + 1..pos,
                fragment_span: None,
                revision_span: None,
                label_span: None,
                view_span: None,
                label: None,
                view: None,
                span: open..pos,
                line,
            });
            continue;
        }
        if !source[pos..span.end].starts_with('[') {
            continue;
        }
        let inner = pos + 1;
        let tail = &source[inner..span.end];
        let Some((end, _)) = tail.char_indices().take(257).find(|&(_, c)| c == ']') else {
            continue;
        };
        if end == 0 || !tail[end..].starts_with("]]") {
            continue;
        }
        // An escaped example also protects any tag or mention in its label.
        if literal || before.strip_suffix('!').is_some_and(escaped) {
            pos = inner + end + 2;
            continue;
        }
        let raw = &tail[..end];
        let (path, suffix) = raw
            .split_once('|')
            .map_or((raw, None), |(p, l)| (p, Some(l)));
        let (address, fragment) = path
            .split_once('#')
            .map_or((path, None), |(a, f)| (a, Some(f)));
        let address_start = inner + (address.len() - address.trim_start().len());
        let address = address.trim();
        if address.is_empty() {
            // Recover a nested valid link after a malformed opener.
            pos = inner + raw.find("[[").unwrap_or(end + 2);
            continue;
        }
        pos = inner + end + 2;
        let (address, passage) = match address.split_once('~') {
            Some((pin, raw)) if pin.contains('@') => {
                let Some(passage) = Passage::parse(raw, address_start + pin.len() + 1) else {
                    continue;
                };
                (pin, Some(passage))
            }
            Some((_, raw)) if raw.matches(':').count() >= 2 => continue,
            _ => (address, None),
        };
        let (base, revision) = match address.rsplit_once('@') {
            Some((base, rev)) if valid_revision(base, rev) => (base, Some(rev)),
            Some((base, rev)) if passage.is_none() && super::citations::ordinary_at(base, rev) => {
                (address, None)
            }
            Some(_) => continue,
            None => (address, None),
        };
        let (scheme, target) = base
            .split_once(':')
            .filter(|(s, t)| name(s) && !t.is_empty())
            .map_or((None, base), |(s, t)| (Some(s), t));
        let embed = open > span.start && before.ends_with('!');
        // An earlier reference already disqualifies the line as a relation.
        let relation = if refs.last().is_some_and(|r| r.line == line) {
            None
        } else {
            before.trim_end().strip_suffix("::").filter(|s| name(s))
        };
        let (kind, start) = if embed {
            (ReferenceKind::Embed, open - 1)
        } else if relation.is_some() {
            (ReferenceKind::Relation, line_start)
        } else {
            (ReferenceKind::Link, open)
        };
        let target_start = address_start + scheme.map_or(0, |s| s.len() + 1);
        let trimmed_span = |part: &str, end: usize| {
            let start = end - part.trim_start().len();
            start..start + part.trim().len()
        };
        let label = if embed { None } else { suffix };
        let view = if embed { suffix } else { None };
        let reference = Reference {
            kind,
            address,
            scheme,
            target,
            revision,
            passage,
            fragment: fragment.map(str::trim),
            relation,
            label,
            view: view.map(str::trim),
            target_span: target_start..target_start + target.len(),
            fragment_span: fragment.map(|f| trimmed_span(f, inner + path.len())),
            revision_span: revision
                .map(|_| address_start + base.len() + 1..address_start + address.len()),
            label_span: label.map(|_| inner + path.len() + 1..inner + raw.len()),
            view_span: view.map(|v| trimmed_span(v, inner + raw.len())),
            span: start..pos,
            line,
        };
        if reference.passage.is_some() && (reference.akb_pin().is_none() || fragment.is_some()) {
            continue;
        }
        refs.push(reference);
    }
}
