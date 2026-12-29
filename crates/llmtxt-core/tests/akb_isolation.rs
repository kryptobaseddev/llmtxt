//! A withheld inclusion must have the same effect as an absent one.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::json;
use std::cell::Cell;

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
    last_p_check: Cell<usize>,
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
            port: String::new(),
            grants,
            refuse_once: false,
            p_calls: Cell::new(0),
            last_p_check: Cell::new(0),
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
            "port" => &self.port,
            "beacon" => BEACON,
            "wrapper" => "[[p]] [[alias]]",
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
            self.last_p_check.set(self.checks.get());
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
    fn authorize(&self, r: &Reference<'_>, check: Check) -> Option<SourceKey> {
        let address = canonical(r.target);
        if address == "p" {
            assert_eq!(check == Check::Admission, self.p_calls.get() < 2);
        }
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
    let visible = Cell::new(None);
    let verify = || {
        let p_calls = host.p_calls.take();
        let admitted = if host.refuse_once && host.grants < 2 {
            1
        } else {
            host.grants.min(2)
        };
        assert_eq!(p_calls, 2 + admitted, "{source}");
        if source.contains("![[wrapper]]") {
            // Missing at both admissions means there is no delivery to schedule.
            assert_eq!(
                host.last_p_check.get() == host.checks.get(),
                admitted > 0 && source.ends_with("![[wrapper]]")
            );
        }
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
                    for grants in [1, 3] {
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

fn check_neighbours(missing: &serde_json::Value, n: usize) {
    // q is the third of five roots, so its 102 pairs leave room for 101 links.
    let q = "[[public]] ".repeat(101) + &"⟨incomplete⟩ ".repeat(n - 101);
    let text = missing["expansion"]["text"].as_str().unwrap();
    assert!(text.contains(&q) && text.contains(BEACON));
    let sources = missing["expansion"]["sources"].as_array().unwrap();
    for (address, body) in [("q", q.as_str()), ("beacon", BEACON)] {
        assert!(sources.contains(&json!({"address": address, "hash": hash_content(body)})));
    }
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
    for n in [511, 512, 513, 600] {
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
                    check_neighbours(&missing, n);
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
            let expected = (512usize / (3 + padding)).saturating_sub(1).min(100);
            let text = missing["expansion"]["text"].as_str().unwrap();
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
