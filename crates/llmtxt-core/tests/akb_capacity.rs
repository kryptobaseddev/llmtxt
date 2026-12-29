//! Public synthetic pin measurements. Run with --test akb_capacity -- --nocapture.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::json;
use std::{cell::RefCell, collections::HashSet, io::Write};

const SIBLING: &str = "![[beacon]]";
const SIGNAL: &str = "Harbour open.";
const LIMIT: &str = "⟨incomplete⟩";

struct Recorder<'a> {
    target: &'a str,
    route: &'a str,
    calls: RefCell<Vec<String>>,
}

impl Recorder<'_> {
    fn record(&self, r: &Reference<'_>, route: &str) -> &str {
        self.calls.borrow_mut().push(r.address.into());
        match r.target {
            "atlas" => {
                assert_eq!(route, self.route);
                self.target
            }
            "beacon" => SIGNAL,
            _ => "Surveyed.",
        }
    }

    fn pinned(&self, r: &Reference<'_>, route: &str) -> CitationTarget {
        CitationTarget {
            address: r.address.into(),
            revision: r.revision.unwrap().into(),
            text: self.record(r, route).into(),
            state: RevisionState::Current,
        }
    }
}

impl Resolver for Recorder<'_> {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        let text = self.record(r, "ordinary");
        Resolution::Found {
            address: r.address.into(),
            text: text.into(),
            hash: hash_content(text),
        }
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        Some(self.pinned(r, "passage"))
    }

    fn resolve_digest(&self, r: &Reference<'_>) -> Option<DigestTarget> {
        Some(DigestTarget::Document(self.pinned(r, "digest")))
    }
}

fn measure(tag: &str, target: &str, route: &str, link: &str, sibling_first: bool) {
    let order = if sibling_first {
        "sibling-first"
    } else {
        "sibling-last"
    };
    let pair = |pin: &str, sibling: &str| {
        if sibling_first {
            format!("{sibling}\n\n{pin}")
        } else {
            format!("{pin}\n\n{sibling}")
        }
    };
    let source = pair(link, SIBLING);
    let docs = [("port", source.as_str())];
    let pin = scan(link).references[0].address;
    let nested = scan(target).references;
    let mut requests = if sibling_first {
        vec!["beacon", pin]
    } else {
        vec![pin, "beacon"]
    };
    // An ordinary revision link exposes neither a digest nor a byte range.
    if route != "ordinary" {
        requests.extend(nested.iter().map(|r| r.address));
    }
    let host = Recorder {
        target,
        route,
        calls: RefCell::default(),
    };
    let mut row = json!({"references": nested.len(), "order": order, "route": route});
    for output in ["text", "html", "graph", "reader_map"] {
        let actual = match output {
            "text" => json!(expand(&source, &host, Default::default())),
            "html" => json!(render_html(
                &source,
                RenderOptions {
                    resolver: Some(&host),
                    ..Default::default()
                }
            )),
            "graph" => json!(reader_graph(&docs, &host)),
            _ => json!(reader_map(&docs, usize::MAX, &host)),
        };

        // Nested addresses can repeat during loading. The first root recurs at delivery.
        let calls = host.calls.take();
        assert!(calls.len() <= 1024, "{row} {output}");
        let split = calls
            .iter()
            .skip(1)
            .position(|a| a == requests[0])
            .expect("no final authorization calls")
            + 1;
        let (load, delivery) = calls.split_at(split);
        assert_eq!(split, requests.len().min(2 + 255), "{row} {output}");
        assert_eq!(load, &requests[..split], "{row} {output}");
        assert_eq!(delivery, load, "missing final check: {row} {output}");
        let seen: HashSet<_> = load.iter().map(String::as_str).collect();
        // The blocked load never reaches the resolver. Call split + 1 is a recheck.
        let first = requests.get(split).map(|address| {
            assert_eq!(calls.len(), 514, "{row} {output}");
            json!({
                "after_call": split, "load_ordinal": split + 1, "address": address
            })
        });
        assert!(seen.contains("beacon"), "{row} {output}");
        let pin_ok = split == requests.len();
        let projected = pair(if pin_ok { link } else { LIMIT }, SIBLING);
        let clean = [("port", projected.as_str())];
        let inline = projected.replace(SIBLING, SIGNAL);
        let incomplete = first.is_some().then_some(DiagnosticCode::ResolutionLimit);
        let expected = match output {
            "text" => json!(Expanded {
                text: inline,
                sources: vec![Source {
                    address: "beacon".into(),
                    hash: hash_content(SIGNAL),
                }],
                incomplete,
                ..Default::default()
            }),
            "html" => {
                let mut page = render_html(&inline, Default::default());
                page.incomplete = incomplete;
                json!(page)
            }
            "graph" => {
                let mut edges = graph(&clean);
                edges.truncated = first.is_some();
                json!(edges)
            }
            _ => json!(Expanded {
                text: map(&clean, usize::MAX),
                incomplete,
                ..Default::default()
            }),
        };
        assert_eq!(actual, expected, "{row} {output}");
        row[output] = json!({
            "load": load.len(), "final": delivery.len(), "total": calls.len(),
            "duplicates": calls.len() - seen.len(),
            "nested_loads": load.iter().filter(|a| a.starts_with("shoal-")).count(),
            "first_incomplete": first,
            "pin": if pin_ok { "delivered" } else { "incomplete" },
            "sibling": "delivered",
            "incomplete": actual.get("incomplete"), "truncated": actual.get("truncated"),
        });
    }
    // CI runs plain cargo test, so keep the evidence visible with capture enabled too.
    writeln!(std::io::stdout().lock(), "{tag} {row}").unwrap();
}

#[test]
fn pin_capacity_evidence() {
    for count in [255, 256, 510, 511, 512, 513, 600] {
        let unique = (1..=count)
            .map(|n| format!("[[shoal-{n}]]\n"))
            .collect::<String>();
        let repeated = vec!["[[shoal-1]]"; count].join(" ");
        for (tag, target) in [
            ("CAPACITY-EVIDENCE", unique),
            ("CAPACITY-EVIDENCE-REPEATED", repeated),
        ] {
            assert_eq!(scan(&target).references.len(), count);
            for (route, link) in [
                ("ordinary", "[[atlas@7]]".to_owned()),
                (
                    "passage",
                    cite("atlas@7", &target, 0..target.len()).unwrap(),
                ),
                ("digest", format!("[[ref:atlas@{}]]", hash_content(&target))),
            ] {
                for sibling_first in [true, false] {
                    measure(tag, &target, route, &link, sibling_first);
                }
            }
        }
    }
}

#[test]
fn corpus_checks_later_roots_before_nested_references() {
    let target = "[[shoal-1]] ".repeat(600);
    let pin = format!("[[ref:atlas@{}]]", hash_content(&target));
    let host = Recorder {
        target: &target,
        route: "digest",
        calls: RefCell::default(),
    };
    let docs = [("a", pin.as_str()), ("b", SIBLING)];
    let projected = [("a", LIMIT), ("b", SIBLING)];
    let graph = reader_graph(&docs, &host);
    assert!(graph.truncated);
    assert!(matches!(graph.edges.as_slice(), [e] if e.from == "b" && e.to == "beacon"));
    let graph_calls = host.calls.take();
    let summary = reader_map(&docs, usize::MAX, &host);
    assert_eq!(summary.text, map(&projected, usize::MAX));
    assert_eq!(summary.incomplete, Some(DiagnosticCode::ResolutionLimit));
    assert_eq!(host.calls.take(), graph_calls);
    assert_eq!(graph_calls.len(), 514);
    assert_eq!(graph_calls[1], "beacon");
    assert_eq!(graph_calls[..257], graph_calls[257..]);
}

#[test]
fn large_embeds_leave_both_checks_for_siblings() {
    let target = "[[shoal-1]] ".repeat(600);
    let host = Recorder {
        target: &target,
        route: "ordinary",
        calls: RefCell::default(),
    };
    let visible = "[[shoal-1]] ".repeat(255) + &format!("{LIMIT} ").repeat(600 - 255);
    for roots in [["atlas", "beacon"], ["beacon", "atlas"]] {
        let source = roots.map(|name| format!("![[{name}]]")).join(" ");
        let text = expand(&source, &host, Default::default());
        let calls = host.calls.take();
        assert_eq!(calls.len(), 514);
        assert_eq!(calls[..2], roots);
        assert_eq!(calls[..257], calls[257..]);
        assert_eq!(text.incomplete, Some(DiagnosticCode::ResolutionLimit));
        let expected = roots.map(|name| if name == "atlas" { &visible } else { SIGNAL });
        assert_eq!(text.text, expected.join(" "));
    }

    // Without a sibling the single root still gets the full budget.
    let alone = expand("![[atlas]]", &host, Default::default());
    let calls = host.calls.take();
    assert_eq!(calls.len(), 1024);
    assert_eq!(calls[..512], calls[512..]);
    assert_eq!(alone.text.matches("[[shoal-1]]").count(), 511);
}

#[test]
fn nested_checks_keep_the_scanned_source_offsets_and_passage_range() {
    struct Positions<'a>(&'a str, RefCell<Vec<serde_json::Value>>);

    impl Resolver for Positions<'_> {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            self.1.borrow_mut().push(json!(r));
            Resolution::Found {
                address: r.address.into(),
                text: SIGNAL.into(),
                hash: hash_content(SIGNAL),
            }
        }

        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            let text = if r.target == "atlas" {
                self.0
            } else {
                self.1.borrow_mut().push(json!(r));
                SIGNAL
            };
            Some(CitationTarget {
                address: r.address.into(),
                revision: r.revision?.into(),
                text: text.into(),
                state: RevisionState::Current,
            })
        }
    }

    let inner = cite("inner@3", SIGNAL, 2..6).unwrap();
    let body = format!("⚓ [[pier@4#East|dock]]\n\nText {inner}");
    let host = Positions(&body, RefCell::default());
    let expected = scan(&body).references;
    let quote = cite("atlas@7", &body, body.find('[').unwrap()..body.len()).unwrap();
    for source in [quote.clone(), format!("!{quote}")] {
        let result = expand(&source, &host, Default::default());
        assert!(result.diagnostics.is_empty());
        let calls = host.1.take();
        assert_eq!(
            json!(calls),
            json!([expected[0], expected[1], expected[0], expected[1]])
        );
    }
}
