//! Shared interpretation of addresses and metadata for maps and expansion.
use super::{LmdDoc, Span, scan::slug};
use std::borrow::Cow;
use std::collections::BTreeMap;

impl<'a> LmdDoc<'a> {
    /// Exact section ids take precedence over heading slugs.
    pub(super) fn fragments(&self, len: usize) -> BTreeMap<String, Span> {
        let mut spans = BTreeMap::new();
        for section in &self.sections {
            spans.insert(section.id.to_string(), section.span.clone());
        }
        for block in &self.block_ids {
            spans
                .entry(format!("^{}", block.id))
                .or_insert_with(|| block.block.clone());
        }
        for (i, heading) in self.headings.iter().enumerate() {
            let end = self.headings[i + 1..]
                .iter()
                .find(|next| next.level <= heading.level)
                .map_or(len, |next| next.span.start);
            let span = heading.span.start..end;
            spans
                .entry(slug(heading.title))
                .or_insert_with(|| span.clone());
            spans.entry(heading.title.to_owned()).or_insert(span);
        }
        spans
    }

    pub(super) fn title(&self, text: &'a str, fallback: &'a str) -> Cow<'a, str> {
        self.field(text, "title")
            .unwrap_or_else(|| Cow::Borrowed(self.headings.first().map_or(fallback, |h| h.title)))
    }

    // Read only top-level text fields. Keep the original YAML intact in its span.
    pub(super) fn field(&self, text: &'a str, key: &str) -> Option<Cow<'a, str>> {
        let mut lines = super::scan::lines(text.get(self.frontmatter.clone()?)?)
            .map(|line| line.trim_end_matches(['\r', '\n']));
        let value = lines
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
            .trim();
        if value.starts_with('"') {
            return serde_json::Deserializer::from_str(value)
                .into_iter::<String>()
                .next()?
                .ok()
                .map(Cow::Owned);
        }
        if let Some(quoted) = value.strip_prefix('\'') {
            return Some(Cow::Owned(quoted.rsplit_once('\'')?.0.replace("''", "'")));
        }
        if value.starts_with(['|', '>']) {
            let sep = if value.starts_with('|') { "\n" } else { " " };
            let block = lines
                .take_while(|line| line.is_empty() || line.starts_with(' '))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(sep);
            return Some(Cow::Owned(block));
        }
        let plain = value.split_once(" #").map_or(value, |(s, _)| s.trim_end());
        (!plain.is_empty()).then_some(Cow::Borrowed(plain))
    }
}

pub(super) fn fragment_span<'a>(
    index: &'a BTreeMap<String, Span>,
    fragment: &str,
) -> Option<&'a Span> {
    index.get(fragment).or_else(|| {
        if fragment.starts_with('^') {
            None
        } else {
            index.get(&slug(fragment))
        }
    })
}

/// Resolve an LMD fragment address against `source` using `lmd`'s own section, block, and heading
/// rules (never a second implementation).
///
/// Precedence:
/// 1. Exact section ID (`s0`, `h-<slug>`, `h-<slug>~n`) or one-based `sN` for the Nth `## ` section.
/// 2. Top-level block ID (`b-<hash>`) or numeric top-level block index (`b<idx>`).
/// 3. Exact `^<block_id>`, heading slug, or heading title via [`LmdDoc::fragments`] and
///    [`fragment_span`], plus `#h-<slug>` alias for non-`##` headings when no `~n` suffix is present.
#[cfg(feature = "pack")]
pub(crate) fn resolve_fragment(source: &str, frag: &str) -> Option<Span> {
    if frag.is_empty() {
        return None;
    }
    let sections = super::scan::section_spans(source);
    if let Some(n) = frag.strip_prefix('s').and_then(|s| s.parse::<usize>().ok())
        && n > 0
        && let Some((_, _, span)) = sections.iter().filter(|(id, _, _)| id != "s0").nth(n - 1)
    {
        return Some(span.clone());
    }
    if let Some((_, _, span)) = sections.into_iter().find(|(id, _, _)| id == frag) {
        return Some(span);
    }
    let mut doc = super::scan::scan(source);
    if let Some(blk) = doc.blocks.iter().find(|b| b.id == frag) {
        return Some(blk.span.clone());
    }
    if let Some(rest) = frag.strip_prefix('b')
        && !rest.contains("..")
        && let Ok(idx) = rest.parse::<usize>()
        && let Some(blk) = doc.blocks.get(idx)
    {
        return Some(blk.span.clone());
    }
    let frags = doc.fragments(source.len());
    if let Some(span) = fragment_span(&frags, frag) {
        return Some(span.clone());
    }
    if let Some(rest) = frag.strip_prefix("h-")
        && !rest.is_empty()
        && !rest.contains('~')
    {
        // Search headings only: a section id such as `s0` must not shadow a heading's title.
        doc.sections.clear();
        return fragment_span(&doc.fragments(source.len()), rest).cloned();
    }
    None
}
