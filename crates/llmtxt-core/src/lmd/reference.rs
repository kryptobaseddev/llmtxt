use super::scan::{letter_or_number, name};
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
        if escaped(before) {
            continue;
        }
        let marker = source.as_bytes()[open];
        if marker != b'[' {
            let tail = &source[pos..span.end];
            if before.ends_with(|c| word(c) || matches!(c, '.' | '+' | '/' | '-'))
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
                fragment: None,
                relation: None,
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
        let raw = &tail[..end];
        let (path, suffix) = raw
            .split_once('|')
            .map_or((raw, None), |(p, l)| (p, Some(l)));
        let (address, fragment) = path
            .split_once('#')
            .map_or((path, None), |(a, f)| (a, Some(f.trim())));
        let address = address.trim();
        if address.is_empty() {
            // Recover a nested valid link after a malformed opener.
            pos = inner + raw.find("[[").unwrap_or(end + 2);
            continue;
        }
        pos = inner + end + 2;
        let (base, revision) = address
            .rsplit_once('@')
            .filter(|(t, r)| !t.is_empty() && name(r))
            .map_or((address, None), |(t, r)| (t, Some(r)));
        let (scheme, target) = base
            .split_once(':')
            .filter(|(s, t)| name(s) && !t.is_empty())
            .map_or((None, base), |(s, t)| (Some(s), t));
        let embed = open > span.start && before.strip_suffix('!').is_some_and(|s| !escaped(s));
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
