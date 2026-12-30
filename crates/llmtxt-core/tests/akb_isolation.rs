//! A withheld inclusion must have the same effect as an absent one.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::json;
use std::cell::{Cell, RefCell};

const BEACON: &str = "# Lighthouse\n\nHarbour open. ⚓";

fn canonical(target: &str) -> &str {
    match target {
        "alias" | "part" | "space/p" => "p",
        "bay" | "dock" | "space/port" => "port",
        _ => target,
    }
}

struct Host {
    p: String,
    q: String,
    port: String,
    grants: usize,
    refuse_once: bool,
    p_calls: Cell<usize>,
    split: bool,
    checks: Cell<usize>,
    layout: String,
    private_body: String,
}

impl Host {
    fn new(p: usize, q: usize, grants: usize) -> Self {
        Self {
            p: "[[private]] ".repeat(p),
            q: "[[public]] ".repeat(q),
            port: String::new(),
            grants,
            refuse_once: false,
            p_calls: Cell::new(0),
            split: false,
            checks: Cell::new(0),
            layout: String::new(),
            private_body: "ok".into(),
        }
    }

    fn body(&self, address: &str) -> &str {
        match address {
            "p" => &self.p,
            "q" => &self.q,
            "port" => &self.port,
            "beacon" => BEACON,
            "wrapper" => "[[p]] [[alias]]",
            "inner" => &self.layout,
            "outer" => "![[inner]]",
            "private" => &self.private_body,
            _ => "ok",
        }
    }

    fn allowed(&self, address: &str) -> bool {
        self.checks.set(self.checks.get() + 1);
        // One refusal costs at most one more try.
        assert!(self.checks.get() <= 2 * 1024);
        if address == "p" {
            self.p_calls.set(self.p_calls.get() + 1);
            if self.refuse_once {
                return self.p_calls.get() != self.grants + 1;
            }
            return self.p_calls.get() <= self.grants;
        }
        true
    }
}

impl Resolver for Host {
    fn immutable_source(&self, r: &Reference<'_>) -> Option<&dyn ImmutableSource> {
        // Section objects use the combined method even on split hosts.
        (self.split && !matches!(r.target, "part" | "dock")).then_some(self)
    }

    fn resolve_digest(&self, r: &Reference<'_>) -> Option<DigestTarget> {
        if !matches!(r.target, "part" | "dock") {
            return self.resolve_citation(r).map(DigestTarget::Document);
        }
        let address = canonical(r.target);
        self.allowed(address).then(|| DigestTarget::Section {
            address: address.into(),
            id: r.target.into(),
            title: Some("Bay".into()),
            text: self.body(address).into(),
            state: RevisionState::Current,
        })
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        assert!(!self.split);
        let address = canonical(r.target);
        self.allowed(address).then(|| CitationTarget {
            address: address.into(),
            revision: r.revision.unwrap().into(),
            text: self.body(address).into(),
            state: RevisionState::Current,
        })
    }

    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        assert!(!self.split);
        let address = canonical(r.target);
        if !self.allowed(address) {
            return Resolution::Missing;
        }
        let body = self.body(address);
        Resolution::Found {
            address: address.into(),
            hash: hash_content(body),
            text: body.into(),
        }
    }
}

#[test]
fn second_admission_cannot_expose_the_size_of_a_withheld_document() {
    let run = |grants| {
        let host = Host::new(600, 100, grants);
        expand("![[p]] ![[p]] ![[q]]", &host, Default::default())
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
    fn authorize(&self, r: &Reference<'_>, _check: Check) -> Option<SourceKey> {
        let address = canonical(r.target);
        self.allowed(address).then(|| SourceKey {
            project: "port".into(),
            subject: "guest".into(),
            binding: address.into(),
            route: r.address.into(),
            version: "v1".into(),
            grant: "read".into(),
            range: r.passage.as_ref().map(|p| p.bytes.clone()),
            address: address.into(),
            revision: r.revision.map(str::to_owned),
        })
    }

    fn load(&self, key: &SourceKey) -> Option<String> {
        Some(self.body(&key.address).into())
    }
}

// Include editor diagnostics, which the public serializers deliberately omit.
fn outputs(source: &str, host: &Host) -> serde_json::Value {
    let docs = [("root", source), ("beacon", BEACON)];
    let verify = || {
        host.p_calls.set(0);
        host.checks.set(0);
    };
    let text = expand(source, host, Default::default());
    verify();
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
    json!({
        "expansion": text, "textDiagnostics": text.diagnostics,
        "page": page, "pageDiagnostics": page.diagnostics,
        "graph": graph,
        "map": map, "mapDiagnostics": map.diagnostics
    })
}

#[test]
fn generated_budget_stops_match_the_complete_missing_projection() {
    for split in [false, true] {
        for (p, q) in [(600, 100), (513, 169), (510, 170), (257, 511), (100, 600)] {
            for (nested, token) in [
                (false, "![[p]]"),
                (true, "![[p]]"),
                (false, "pin"),
                (false, "![[alias]]"),
            ] {
                let mut host = Host::new(p, q, 0);
                host.split = split;
                if nested {
                    host.p = "![[private]] ".repeat(p);
                    host.q.insert_str(0, "## Public\n\n");
                }
                let pin = format!("[[ref:p@{}]]", hash_content(&host.p));
                let pair = match token {
                    "pin" => [pin.as_str(); 2],
                    "![[alias]]" => [token, "![[p]]"],
                    _ => [token; 2],
                };
                for position in 0..3 {
                    let mut roots = pair.to_vec();
                    roots.insert(position, "![[q]]");
                    let source = roots.join("\n\n");
                    host.grants = 0;
                    let missing = outputs(&source, &host);
                    for grants in 1..=3 {
                        host.grants = grants;
                        let actual = outputs(&source, &host);
                        assert_eq!(
                            actual, missing,
                            "p={p} q={q} position={position} nested={nested} split={split} grants={grants} {source}"
                        );
                    }
                }
            }
        }
    }
}

fn styles(name: &str, alias: &str, section: &str, body: &str) -> Vec<String> {
    let digest = hash_content(body);
    let section_digest =
        hash_content(&json!({"id": section, "text": body, "title": "Bay"}).to_string());
    let passage = |address: String| cite(&address, body, 0..body.len()).unwrap();
    vec![
        format!("![[{name}]]"),
        format!("![[{alias}|full]]"),
        format!("![[{alias}|outline]]"),
        format!("![[{alias}|card]]"),
        format!("![[{alias}|summary]]"),
        format!("![[{alias}#Bay]]"),
        format!("![[{alias}#^dock]]"),
        format!("[[{alias}]]"),
        format!("[[{name}#Bay|Chart]]"),
        format!("[[memory:{alias}@rev]]"),
        format!("supersedes:: [[{alias}]]"),
        format!("@{alias}"),
        format!("#{alias}"),
        format!("[[{name}@3]]"),
        format!("![[project:space/{name}@3]]"),
        passage(format!("{alias}@3")),
        format!("!{}", passage(format!("project:space/{name}@3"))),
        format!("[[ref:{alias}@{digest}]]"),
        format!("![[ref:{alias}@{digest}]]"),
        passage(format!("ref:{alias}@{digest}")),
        format!("[[ref:{section}@{section_digest}]]"),
        format!("!{}", passage(format!("ref:{section}@{section_digest}"))),
    ]
}

fn check_neighbours(missing: &serde_json::Value) {
    let text = missing["expansion"]["text"].as_str().unwrap();
    assert!(text.contains(BEACON));
    let sources = missing["expansion"]["sources"].as_array().unwrap();
    assert!(sources.contains(&json!({"address": "beacon", "hash": hash_content(BEACON)})));
    assert_eq!(missing["expansion"]["incomplete"], "resolutionLimit");
    let page = &missing["page"];
    assert!(page["html"].as_str().unwrap().contains("Harbour open."));
    assert_eq!(page["title"], "Charts");
    assert_eq!(page["summary"], "Local tides");
    assert_eq!(page["toc"][0]["title"], "Coast");
    assert_eq!(page["incomplete"], "resolutionLimit");
    assert_eq!(missing["graph"]["truncated"], true);
    assert_eq!(missing["graph"]["backlinks"]["beacon"], json!(["root"]));
    assert!(missing["map"]["text"].as_str().unwrap().contains(&format!(
        "beacon\tLighthouse\t{} B\t{}\tin=1 out=0",
        BEACON.len(),
        &hash_content(BEACON)[..8]
    )));
}

#[test]
fn every_reference_style_matches_missing_in_both_orders() {
    let header = "---\ntitle: Charts\nsummary: Local tides\n---\n## Coast";
    for n in [512, 600] {
        let mut host = Host::new(n, n, 0);
        host.p.insert_str(0, "## Bay\n\nSecret ^dock\n\n");
        host.port = format!("## Bay\n\nReadable ^dock\n\n{}", "[[safe]] ".repeat(n));
        let protected = styles("p", "alias", "part", &host.p);
        let neighbours = styles("port", "bay", "dock", &host.port);
        for (token, neighbour) in protected.into_iter().zip(neighbours) {
            for split in [false, true] {
                host.split = split;
                for first in [true, false] {
                    let mut roots = [token.as_str(), &token, "![[q]]", &neighbour, "![[beacon]]"];
                    if !first {
                        roots.reverse();
                    }
                    let source = format!("{header}\n\n{}", roots.join("\n\n"));
                    host.grants = 0;
                    host.refuse_once = false;
                    let missing = outputs(&source, &host);
                    check_neighbours(&missing);
                    // The host will grant the very next request after each refusal.
                    host.refuse_once = true;
                    for grants in 0..=3 {
                        host.grants = grants;
                        let actual = outputs(&source, &host);
                        assert!(
                            actual == missing,
                            "n={n} split={split} grants={grants} {source}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn last_callback_can_revoke_an_already_checked_alias() {
    for source in [
        "![[q]] ![[beacon]] ![[wrapper]]",
        "![[wrapper]] ![[beacon]] ![[q]]",
    ] {
        for split in [false, true] {
            let mut host = Host::new(600, 600, 0);
            host.split = split;
            let missing = outputs(source, &host);
            for grants in 1..=3 {
                host.grants = grants;
                // A refused admission has no canonical binding. Once both are
                // bound, a single delivery refusal must retract both aliases.
                host.refuse_once = grants >= 2;
                assert_eq!(outputs(source, &host), missing);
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
            // Two misses, then two checks for every other root and every link.
            let expected = ((1024 - 2 - 2 * (padding + 1)) / 2).min(100);
            let text = missing["expansion"]["text"].as_str().unwrap();
            assert_eq!(text.matches("[[public]]").count(), expected);
            assert_eq!(text.matches("⟨incomplete⟩").count(), 100 - expected);
            for grants in 1..=3 {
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

#[test]
fn withheld_documents_leave_no_trace_inside_embeds() {
    let layouts = [
        "![[p]] ![[p]]\n\n![[q]]",
        "![[p]]\n\n![[q]]\n\n![[p]]",
        "![[q]]\n\n![[p]] ![[p]]",
        "![[p]]\n\n![[q]]",
        "[[p]] ![[p]]\n\n![[q]]",
        "![[wrapper]] ![[p]]\n\n![[q]]",
        "![[p|card]] ![[p|outline]]\n\n![[q]]",
        // Loaded, but never shown: the size must not leak through these either.
        "![[p#nowhere]] ![[alias]]\n\n![[q]]",
        "![[p|unknown]] ![[p#nowhere]] ![[p]]\n\n![[q]]",
    ];
    for split in [false, true] {
        for layout in layouts {
            for source in [layout, "![[inner]]", "![[outer]]", "![[inner]] ![[q]]"] {
                let mut host = Host::new(600, 100, 0);
                host.split = split;
                host.layout = layout.into();
                let missing = outputs(source, &host);
                host.grants = usize::MAX;
                let visible = outputs(source, &host);
                // Alternate between a lasting and a single refusal. A refused alias has
                // no canonical address, so a single one cannot withdraw the document.
                let aliased = layout.contains("alias") || layout.contains("wrapper");
                for grants in 1..=6 {
                    host.grants = grants;
                    host.refuse_once = grants % 2 == 0 && !aliased;
                    let actual = outputs(source, &host);
                    // Each output runs its own checks. Late refusals may come after them.
                    for (key, value) in actual.as_object().unwrap() {
                        assert!(
                            *value == missing[key] || *value == visible[key],
                            "split={split} grants={grants} {key} {source} {layout}"
                        );
                    }
                }
            }
        }
    }
}

/// Serves any page. The first `grants` checks of the names in `withdrawn` succeed.
struct Pages {
    pages: Vec<(String, String)>,
    withdrawn: Vec<String>,
    grants: usize,
    calls: Cell<usize>,
    // Body of a page from its second load on.
    changed: Option<(String, String)>,
    loads: Cell<usize>,
}

impl Pages {
    fn new(pages: &[(&str, String)]) -> Self {
        Self {
            pages: pages
                .iter()
                .map(|(a, b)| (a.to_string(), b.clone()))
                .collect(),
            withdrawn: Vec::new(),
            grants: 0,
            calls: Cell::new(0),
            changed: None,
            loads: Cell::new(0),
        }
    }
}

impl Resolver for Pages {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if n >= self.grants && self.withdrawn.iter().any(|w| w == r.target) {
            return Resolution::Missing;
        }
        let page = self.pages.iter().find(|(a, _)| a == r.target);
        let mut text = page.map_or("ok".to_string(), |(_, b)| b.clone());
        if let Some((name, body)) = &self.changed
            && name == r.target
        {
            self.loads.set(self.loads.get() + 1);
            if self.loads.get() > 1 {
                text = body.clone();
            }
        }
        Resolution::Found {
            hash: hash_content(&text),
            address: r.target.into(),
            text,
        }
    }
}

#[test]
fn ordinary_pages_keep_the_whole_budget() {
    let large = "x".repeat(300_000);
    for (source, pages, links) in [
        (
            "[[a]] ".repeat(40) + "![[q]]",
            vec![("q", "[[b]] ".repeat(20))],
            60,
        ),
        (
            "[[a]] ".repeat(100) + "![[q]]",
            vec![("q", "[[b]] ".repeat(8))],
            108,
        ),
        ("[[a]] ".repeat(19) + "[[big]]", vec![("big", large)], 20),
        (
            "![[a]] ![[q]]".into(),
            vec![("q", "[[b]] ".repeat(300))],
            300,
        ),
    ] {
        let host = Pages::new(&pages);
        let out = expand(&source, &host, Default::default());
        assert_eq!(out.text.matches("[[").count(), links);
        assert_eq!((out.incomplete, out.diagnostics.len()), (None, 0));
        // Nothing changed, so there was one try.
        assert!(host.calls.get() <= 1024);
    }
}

#[test]
fn many_documents_withdrawn_together_need_one_more_try() {
    let names: Vec<String> = (0..20).map(|i| format!("w{i}")).collect();
    let body = "[[private]] ".repeat(20);
    let mut pages: Vec<_> = names.iter().map(|n| (n.as_str(), body.clone())).collect();
    pages.push(("q", "[[public]] ".repeat(100)));
    let source: String = names
        .iter()
        .map(|n| format!("![[{n}]] "))
        .collect::<String>()
        + "![[q]]";
    let run = |grants| {
        let mut host = Pages::new(&pages);
        host.withdrawn = names.clone();
        host.grants = grants;
        let out = expand(&source, &host, Default::default());
        assert!(host.calls.get() <= 2 * 1024);
        json!([out, out.diagnostics])
    };
    let missing = run(0);
    assert_eq!(
        missing[0]["text"]
            .as_str()
            .unwrap()
            .matches("[[public]]")
            .count(),
        100
    );
    for grants in [1, 10, 21, 22, 300, 530] {
        assert_eq!(run(grants), missing, "grants={grants}");
    }
}

#[test]
fn a_document_that_grows_does_not_withhold_its_neighbours() {
    let run = |withdrawn: bool| {
        let mut host = Pages::new(&[("p", "small".into()), ("q", "[[public]] ".repeat(10))]);
        host.changed = Some(("p".into(), "x".repeat(2_000)));
        if withdrawn {
            host.withdrawn = vec!["p".into()];
        }
        let options = ExpandOptions {
            max_bytes: 1_000,
            ..Default::default()
        };
        let out = expand("[[p]] ![[q]]", &host, options);
        json!([out, out.diagnostics])
    };
    let missing = run(true);
    assert_eq!(
        missing[0]["text"]
            .as_str()
            .unwrap()
            .matches("[[public]]")
            .count(),
        10
    );
    assert_eq!(run(false), missing);
}

/// Refuses each document at its second check, so every try loses another one.
#[derive(Default)]
struct Unsettled {
    seen: RefCell<Vec<String>>,
    calls: Cell<usize>,
}

impl Resolver for Unsettled {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        self.calls.set(self.calls.get() + 1);
        let mut seen = self.seen.borrow_mut();
        if seen.iter().any(|s| s == r.target) {
            seen.clear();
            return Resolution::Missing;
        }
        seen.push(r.target.into());
        Resolution::Found {
            text: "ok".into(),
            address: format!("secret-{}", r.target),
            hash: hash_content("ok"),
        }
    }
}

#[test]
fn a_host_that_never_settles_gets_nothing_shown() {
    let source: String = (0..12).map(|i| format!("[[d{i}]] ")).collect();
    let host = Unsettled::default();
    let out = expand(&source, &host, Default::default());
    assert_eq!(out.text, "⟨incomplete⟩ ".repeat(12));
    assert_eq!(out.incomplete, Some(DiagnosticCode::ResolutionLimit));
    assert!(out.sources.is_empty());
    assert!(out.diagnostics.iter().all(|d| d.address.is_none()));
    assert!(host.calls.get() <= 4 * 24);
    let graph = reader_graph(&[("root", &source)], &Unsettled::default());
    assert!(graph.truncated && graph.edges.is_empty());
}

#[test]
fn a_target_that_fails_after_loading_is_checked_again() {
    let options = ExpandOptions {
        max_bytes: 1000,
        ..Default::default()
    };
    for split in [false, true] {
        let host = |p, grants| {
            let mut host = Host::new(p, 0, grants);
            host.q = "q".repeat(600);
            host.split = split;
            host
        };
        let body = |p| host(p, 0).p;
        let passage = format!("!{}", cite("q@1", &"q".repeat(600), 0..600).unwrap());
        let failed = format!("!{}", cite("p@7", &"z".repeat(600), 0..600).unwrap());
        let digest = format!("[[ref:p@{}]]", hash_content("other"));
        let alias = format!("!{}", cite("alias@7", &body(200), 0..11).unwrap());
        for (p, source) in [
            (50, format!("{failed} [[alias]] {passage}")),
            (50, format!("{failed} {passage}")),
            (50, format!("{digest} {passage}")),
            (200, "![[p]] [[alias]] [[q]]".into()),
            (200, "![[p]] [[q]]".into()),
            (200, format!("![[p]] {alias} [[q]]")),
        ] {
            let missing = expand(&source, &host(p, 0), options);
            assert!(missing.incomplete.is_none());
            let refused = expand(&source, &host(p, 1), options);
            assert_eq!(
                json!([refused, refused.diagnostics]),
                json!([missing, missing.diagnostics]),
                "split={split} {source}"
            );
        }
    }
}

#[test]
fn a_wrong_revision_does_not_withhold_the_document_elsewhere() {
    struct Stale(Cell<usize>);
    impl Resolver for Stale {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            self.0.set(self.0.get() + 1);
            Resolution::Found {
                text: "ok".into(),
                address: "doc".into(),
                hash: hash_content("ok"),
            }
        }
        fn resolve_citation(&self, _: &Reference<'_>) -> Option<CitationTarget> {
            self.0.set(self.0.get() + 1);
            Some(CitationTarget {
                address: "doc".into(),
                revision: "9".into(),
                text: "ok".into(),
                state: RevisionState::Current,
            })
        }
    }
    for pin in [
        cite("doc@2", "ok", 0..2).unwrap(),
        format!("[[ref:doc@{}]]", hash_content("ok")),
    ] {
        let host = Stale(Cell::new(0));
        let out = expand(&format!("![[doc]] {pin}"), &host, Default::default());
        assert_eq!((out.text.as_str(), host.0.get()), ("ok …", 3));
        assert_eq!(out.sources.len(), 1);
    }
}
