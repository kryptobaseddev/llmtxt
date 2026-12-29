use super::{Component, LmdDoc, Reference, Span, scan};

/// Changes to the difference between UTF-8 and UTF-16 offsets. Empty for ASCII
/// text and for hosts that keep UTF-8 offsets.
#[derive(Default)]
pub(super) struct Offsets(Vec<(usize, usize)>);

impl Offsets {
    pub(super) fn utf16(source: &str) -> Self {
        let mut delta = 0;
        let changes = source
            .char_indices()
            .filter(|(_, c)| !c.is_ascii())
            .map(|(at, c)| {
                delta += c.len_utf8() - c.len_utf16();
                (at, delta)
            });
        Self(changes.collect())
    }

    pub(super) fn span(&self, r: &mut Span) {
        for at in [&mut r.start, &mut r.end] {
            let i = self.0.partition_point(|&(start, _)| start < *at);
            if i > 0 {
                *at -= self.0[i - 1].1;
            }
        }
    }

    fn optional(&self, r: &mut Option<Span>) {
        if let Some(r) = r {
            self.span(r);
        }
    }

    pub(super) fn reference(&self, r: &mut Reference<'_>) {
        r.map_source_spans(|span| self.span(span));
    }

    pub(super) fn component(&self, c: &mut Component<'_>) {
        self.span(&mut c.span);
        self.span(&mut c.opening);
        self.span(&mut c.body);
        self.optional(&mut c.closing);
    }
}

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
    let offsets = Offsets::utf16(source);
    offsets.optional(&mut doc.frontmatter);
    offsets.optional(&mut doc.first_paragraph);
    for s in &mut doc.sections {
        offsets.span(&mut s.span);
    }
    for b in &mut doc.blocks {
        offsets.span(&mut b.span);
    }
    for h in &mut doc.headings {
        offsets.span(&mut h.span);
        offsets.span(&mut h.marker_span);
        offsets.span(&mut h.text_span);
    }
    for r in &mut doc.references {
        offsets.reference(r);
    }
    for b in &mut doc.block_ids {
        offsets.span(&mut b.span);
        offsets.span(&mut b.block);
    }
    for c in &mut doc.components {
        offsets.component(c);
    }
    for f in &mut doc.fences {
        offsets.span(&mut f.span);
        offsets.span(&mut f.opening);
        offsets.span(&mut f.body);
        offsets.optional(&mut f.closing);
    }
    doc
}
