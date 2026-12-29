use super::{LmdDoc, Reference, Span, scan};

impl Reference<'_> {
    // The passage byte range belongs to the target, never to the citing source.
    pub(super) fn map_source_spans(&mut self, convert: impl Fn(&mut Span)) {
        convert(&mut self.span);
        convert(&mut self.target_span);
        for span in [
            &mut self.fragment_span,
            &mut self.revision_span,
            &mut self.label_span,
            &mut self.view_span,
        ]
        .into_iter()
        .flatten()
        {
            convert(span);
        }
        if let Some(p) = &mut self.passage {
            convert(&mut p.span);
            convert(&mut p.start_span);
            convert(&mut p.end_span);
            convert(&mut p.sha256_span);
        }
    }
}

/// Browser view of `scan`. All spans are half-open UTF-16 code-unit offsets.
/// Titles and targets still borrow the original source. Hashes cover UTF-8.
pub fn scan_utf16(source: &str) -> LmdDoc<'_> {
    let mut doc = scan(source);
    if source.is_ascii() {
        return doc;
    }
    // Only record changes to the difference between the two offset spaces.
    let mut delta = 0;
    let mut changes = Vec::new();
    for (at, c) in source.char_indices().filter(|(_, c)| !c.is_ascii()) {
        delta += c.len_utf8() - c.len_utf16();
        changes.push((at, delta));
    }
    let offset = |at: usize| {
        let i = changes.partition_point(|&(start, _)| start < at);
        if i == 0 { at } else { at - changes[i - 1].1 }
    };
    let convert = |r: &mut Span| *r = offset(r.start)..offset(r.end);
    let optional = |r: &mut Option<Span>| {
        if let Some(r) = r {
            convert(r);
        }
    };
    optional(&mut doc.frontmatter);
    optional(&mut doc.first_paragraph);
    for s in &mut doc.sections {
        convert(&mut s.span);
    }
    for b in &mut doc.blocks {
        convert(&mut b.span);
    }
    for h in &mut doc.headings {
        convert(&mut h.span);
        convert(&mut h.marker_span);
        convert(&mut h.text_span);
    }
    for r in &mut doc.references {
        r.map_source_spans(convert);
    }
    for b in &mut doc.block_ids {
        convert(&mut b.span);
        convert(&mut b.block);
    }
    for c in &mut doc.components {
        convert(&mut c.span);
        convert(&mut c.opening);
        convert(&mut c.body);
        optional(&mut c.closing);
    }
    for f in &mut doc.fences {
        convert(&mut f.span);
        convert(&mut f.opening);
        convert(&mut f.body);
        optional(&mut f.closing);
    }
    doc
}
