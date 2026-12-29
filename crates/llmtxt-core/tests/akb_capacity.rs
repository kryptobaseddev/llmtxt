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
    let mut requests = vec![pin];
    // An ordinary revision link exposes neither a digest nor a byte range.
    if route != "ordinary" {
        requests.extend(nested.iter().map(|r| r.address));
    }
    requests.insert(if sibling_first { 0 } else { requests.len() }, "beacon");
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
        assert_eq!(load, &requests[..split], "{row} {output}");
        assert_eq!(delivery, load, "missing final check: {row} {output}");
        let seen: HashSet<_> = load.iter().map(String::as_str).collect();
        // The blocked load never reaches the resolver. Call split + 1 is a recheck.
        let first = requests.get(split).map(|address| {
            assert_eq!(calls.len(), 1024, "{row} {output}");
            json!({
                "after_call": split, "load_ordinal": split + 1, "address": address
            })
        });
        let sibling_ok = seen.contains("beacon");
        let pin_ok = requests[split..].iter().all(|&a| a == "beacon");
        let projected = pair(
            if pin_ok { link } else { LIMIT },
            if sibling_ok { SIBLING } else { LIMIT },
        );
        let clean = [("port", projected.as_str())];
        let inline = projected.replace(SIBLING, SIGNAL);
        let incomplete = first.is_some().then_some(DiagnosticCode::ResolutionLimit);
        let expected = match output {
            "text" => json!(Expanded {
                text: inline,
                sources: if sibling_ok {
                    vec![Source {
                        address: "beacon".into(),
                        hash: hash_content(SIGNAL),
                    }]
                } else {
                    vec![]
                },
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
            "sibling": if sibling_ok { "delivered" } else { "incomplete" },
            "incomplete": actual.get("incomplete"), "truncated": actual.get("truncated"),
        });
    }
    // CI runs plain cargo test, so keep the evidence visible with capture enabled too.
    writeln!(std::io::stdout().lock(), "{tag} {row}").unwrap();
}

#[test]
fn pin_capacity_evidence() {
    for count in [511, 512, 513, 600] {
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
