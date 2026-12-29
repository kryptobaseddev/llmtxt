//! A withheld inclusion must have the same effect as an absent one.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::json;
use std::cell::Cell;

struct Host {
    p: String,
    q: String,
    grants: usize,
    p_calls: Cell<usize>,
    split: bool,
    checks: Cell<usize>,
    public_checks: Cell<usize>,
    private_body: String,
}

impl Host {
    fn new(p: usize, q: usize, grants: usize) -> Self {
        Self {
            p: "[[private]] ".repeat(p),
            q: "[[public]] ".repeat(q),
            grants,
            p_calls: Cell::new(0),
            split: false,
            checks: Cell::new(0),
            public_checks: Cell::new(0),
            private_body: "ok".into(),
        }
    }

    fn body(&self, address: &str) -> &str {
        match address {
            "p" => &self.p,
            "q" => &self.q,
            "private" => &self.private_body,
            _ => "ok",
        }
    }

    fn allowed(&self, address: &str) -> bool {
        self.checks.set(self.checks.get() + 1);
        assert!(self.checks.get() <= 1024);
        if address == "public" {
            self.public_checks.set(self.public_checks.get() + 1);
        }
        if address == "p" {
            self.p_calls.set(self.p_calls.get() + 1);
            return self.p_calls.get() <= self.grants;
        }
        true
    }
}

impl Resolver for Host {
    fn immutable_source(&self, _: &Reference<'_>) -> Option<&dyn ImmutableSource> {
        self.split.then_some(self)
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        assert!(!self.split);
        self.allowed(r.target).then(|| CitationTarget {
            address: r.target.into(),
            revision: r.revision.unwrap().into(),
            text: self.body(r.target).into(),
            state: RevisionState::Current,
        })
    }

    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        assert!(!self.split);
        if !self.allowed(r.address) {
            return Resolution::Missing;
        }
        let body = self.body(r.address);
        Resolution::Found {
            address: r.address.into(),
            hash: hash_content(body),
            text: body.into(),
        }
    }
}

#[test]
fn second_admission_cannot_expose_the_size_of_a_withheld_document() {
    let run = |grants| {
        let host = Host::new(600, 100, grants);
        let out = expand("![[p]] ![[p]] ![[q]]", &host, Default::default());
        assert_eq!(host.p_calls.get(), 2 + grants);
        out
    };
    let missing = run(0);
    let refused = run(1);
    assert_eq!(missing.text.matches("[[public]]").count(), 100);
    let counts = |out: &Expanded| {
        (
            out.text.matches("[[public]]").count(),
            out.text.matches("⟨incomplete⟩").count(),
        )
    };
    assert_eq!(counts(&refused), counts(&missing));
    assert_eq!(
        json!([refused, refused.diagnostics]),
        json!([missing, missing.diagnostics])
    );
}

impl ImmutableSource for Host {
    fn authorize(&self, r: &Reference<'_>, _: Check) -> Option<SourceKey> {
        self.allowed(r.target).then(|| SourceKey {
            project: "port".into(),
            subject: "guest".into(),
            binding: r.target.into(),
            route: r.address.into(),
            version: "v1".into(),
            grant: "read".into(),
            range: r.passage.as_ref().map(|p| p.bytes.clone()),
            address: r.target.into(),
            revision: r.revision.map(str::to_owned),
        })
    }

    fn load(&self, key: &SourceKey) -> Option<String> {
        Some(self.body(&key.address).into())
    }
}

// Include editor diagnostics, which the public serializers deliberately omit.
fn outputs(source: &str, host: &Host) -> serde_json::Value {
    let docs = [("root", source)];
    let visible = Cell::new(None);
    let verify = || {
        let p_calls = host.p_calls.take();
        assert_eq!(p_calls, (2 + host.grants).min(4));
        let calls = host.public_checks.take();
        assert_eq!(calls % 2, 0);
        if let Some(expected) = visible.replace(Some(calls / 2)) {
            assert_eq!(calls / 2, expected);
        }
        host.checks.set(0);
    };
    let text = expand(source, host, Default::default());
    verify();
    assert_eq!(visible.get(), Some(text.text.matches("[[public]]").count()));
    let page = render_html(
        source,
        RenderOptions {
            resolver: Some(host),
            include_toc: true,
            embed_url_template: Some("/lazy/{ref}"),
            ..Default::default()
        },
    );
    verify();
    let graph = reader_graph(&docs, host);
    verify();
    let map = reader_map(&docs, usize::MAX, host);
    verify();
    json!([
        text,
        text.diagnostics,
        page,
        page.diagnostics,
        graph,
        map,
        map.diagnostics
    ])
}

#[test]
fn generated_budget_stops_match_the_complete_missing_projection() {
    for split in [false, true] {
        for (p, q) in [(600, 100), (513, 169), (510, 170), (257, 511), (100, 600)] {
            for (nested, token) in [(false, "![[p]]"), (true, "![[p]]"), (false, "pin")] {
                let mut host = Host::new(p, q, 0);
                host.split = split;
                if nested {
                    host.p = "![[private]] ".repeat(p);
                    host.q.insert_str(0, "## Public\n\n");
                }
                let pin = format!("[[ref:p@{}]]", hash_content(&host.p));
                let token = if token == "pin" { &pin } else { token };
                for position in 0..3 {
                    let mut roots = vec![token, token];
                    roots.insert(position, "![[q]]");
                    let source = roots.join("\n\n");
                    host.grants = 0;
                    let missing = outputs(&source, &host);
                    for grants in [1, 3] {
                        host.grants = grants;
                        let actual = outputs(&source, &host);
                        assert_eq!(
                            actual, missing,
                            "p={p} q={q} position={position} nested={nested} split={split} grants={grants}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn root_refusals_never_free_slots_for_later_occurrences() {
    for split in [false, true] {
        let mut host = Host::new(600, 100, 0);
        host.split = split;
        for padding in [0, 1, 2, 5, 253, 509, 510] {
            let source = format!("![[p]] ![[p]] {}![[q]]", "[[pad]] ".repeat(padding));
            host.grants = 0;
            let missing = outputs(&source, &host);
            let expected = (512usize / (3 + padding)).saturating_sub(1).min(100);
            let text = missing[0]["text"].as_str().unwrap();
            assert_eq!(text.matches("[[public]]").count(), expected);
            let markers = if padding == 510 { 1 } else { 100 - expected };
            assert_eq!(text.matches("⟨incomplete⟩").count(), markers);
            for grants in [1, 3] {
                host.grants = grants;
                assert_eq!(outputs(&source, &host), missing);
            }
        }
    }
}

#[test]
fn corpus_truncation_and_later_documents_ignore_withheld_subtrees() {
    let docs = [("a", "![[p]] ![[p]]"), ("b", "## Public\n![[q]]")];
    for split in [false, true] {
        let run = |grants| {
            let host = || Host {
                split,
                ..Host::new(600, 100, grants)
            };
            let graph = reader_graph(&docs, &host());
            let map = reader_map(&docs, usize::MAX, &host());
            assert!(!graph.truncated);
            assert!(matches!(graph.edges.as_slice(), [e] if e.from == "b" && e.to == "q"));
            json!([graph, map, map.diagnostics])
        };
        let missing = run(0);
        assert_eq!(run(1), missing);
        assert_eq!(run(3), missing);
    }
}

#[test]
fn withheld_children_cannot_spend_the_next_documents_bytes() {
    let source = "![[p]] ![[p]] ![[q]]";
    for split in [false, true] {
        let run = |grants| {
            let host = || Host {
                split,
                private_body: "x".repeat(1024),
                ..Host::new(100, 100, grants)
            };
            let text = expand(
                source,
                &host(),
                ExpandOptions {
                    max_bytes: 6000,
                    ..Default::default()
                },
            );
            let page = render_html(
                source,
                RenderOptions {
                    max_source_bytes: 6000,
                    resolver: Some(&host()),
                    ..Default::default()
                },
            );
            assert_eq!(text.text.matches("[[public]]").count(), 100);
            assert_eq!(page.html.matches("data-target=\"public\"").count(), 100);
            json!([text, text.diagnostics, page, page.diagnostics])
        };
        let missing = run(0);
        assert_eq!(run(1), missing);
        assert_eq!(run(3), missing);
    }
}
