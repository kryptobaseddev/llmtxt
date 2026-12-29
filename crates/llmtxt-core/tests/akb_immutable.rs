//! Synthetic checks for request-local reuse. Compare entire serialized reader outputs.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::{Value, json};
use std::cell::Cell;

const BODY: &str = "Blue water";

#[derive(Default)]
struct Host {
    split: bool,
    // Zero denies every check. Other ordinals deny only that one check.
    deny: Option<usize>,
    change: Option<fn(&mut SourceKey)>,
    checks: Cell<usize>,
    loads: Cell<usize>,
    miss_first_load: bool,
}

impl Host {
    fn allowed(&self) -> bool {
        self.checks.set(self.checks.get() + 1);
        self.deny != Some(0) && self.deny != Some(self.checks.get())
    }

    fn combined(&self) -> Option<String> {
        assert!(!self.split);
        self.loads.set(self.loads.get() + 1);
        self.allowed().then(|| BODY.to_owned())
    }
}

impl Resolver for Host {
    fn immutable_source(&self, _: &Reference<'_>) -> Option<&dyn ImmutableSource> {
        self.split.then_some(self)
    }

    fn resolve(&self, _: &Reference<'_>) -> Resolution {
        self.combined()
            .map_or(Resolution::Missing, |text| Resolution::Found {
                address: "canonical".into(),
                hash: hash_content(&text),
                text,
            })
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        Some(CitationTarget {
            address: "canonical".into(),
            revision: r.revision?.into(),
            text: self.combined()?,
            state: RevisionState::Current,
        })
    }
}

impl ImmutableSource for Host {
    fn authorize(&self, r: &Reference<'_>, check: Check) -> Option<SourceKey> {
        if !self.allowed() {
            return None;
        }
        let mut key = SourceKey {
            project: "harbour".into(),
            subject: "reader".into(),
            binding: "record".into(),
            route: r.address.into(),
            version: "v-17".into(),
            grant: "grant-2".into(),
            range: r.passage.as_ref().map(|p| p.bytes.clone()),
            address: "canonical".into(),
            revision: r.revision.map(str::to_owned),
        };
        if check == Check::Delivery
            && let Some(change) = self.change
        {
            change(&mut key);
        }
        Some(key)
    }

    fn load(&self, _: &SourceKey) -> Option<String> {
        self.loads.set(self.loads.get() + 1);
        (!self.miss_first_load || self.loads.get() != 1).then(|| BODY.into())
    }
}

fn render(output: &str, source: &str, host: &dyn Resolver) -> Value {
    let docs = [("root", source)];
    match output {
        "text" => json!(expand(source, host, Default::default())),
        "html" => json!(render_html(
            source,
            RenderOptions {
                resolver: Some(host),
                include_toc: true,
                embed_url_template: Some("/lazy/{ref}"),
                ..Default::default()
            }
        )),
        "graph" => json!(reader_graph(&docs, host)),
        "map" => json!(reader_map(&docs, usize::MAX, host)),
        _ => unreachable!(),
    }
}

#[test]
fn reuse_bytes_only_after_each_check_and_only_for_one_render() {
    for link in [
        "[[project:harbour/chart@7]]".into(),
        cite("chart@7", BODY, 0..4).unwrap(),
        format!("[[ref:chart@{}]]", hash_content(BODY)),
    ] {
        for prefix in ["", "!"] {
            let pair = format!("## {prefix}{link}\n\n{prefix}{link}");
            for output in ["text", "html", "graph", "map"] {
                let control = render(
                    output,
                    &pair,
                    &Host {
                        deny: Some(0),
                        ..Host::default()
                    },
                );
                let granted = render(output, &pair, &Host::default());
                assert_ne!(granted, control);
                // Refuse only the second admission or second delivery, then the first
                // admission only (a later grant must still be checked), or all calls.
                for (deny, checks, loads) in [
                    (None, 4, 1),
                    // After a refusal, both copies are checked once more from the start.
                    (Some(2), 3 + 2, 1),
                    (Some(4), 4 + 2, 1),
                    (Some(1), 3 + 2, 1),
                    (Some(0), 2, 0),
                ] {
                    for split in [false, true] {
                        let host = Host {
                            split,
                            deny,
                            ..Host::default()
                        };
                        for _ in 0..2 {
                            let actual = render(output, &pair, &host);
                            assert_eq!(&actual, if deny.is_some() { &control } else { &granted });
                            assert_eq!(host.checks.take(), checks);
                            assert_eq!(host.loads.take(), if split { loads } else { checks });
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn changed_identity_fails_before_loading_at_delivery() {
    let link = cite("chart@7", BODY, 0..4).unwrap();
    let source = format!("!{link} {link}");
    let changes: [fn(&mut SourceKey); 9] = [
        |k| k.project.push('x'),
        |k| k.subject.push('x'),
        |k| k.binding.push('x'),
        |k| k.route.push('x'),
        |k| k.version.push('x'),
        |k| k.grant.push('x'),
        |k| k.range = Some(0..5),
        |k| k.address.push('x'),
        |k| k.revision = Some("8".into()),
    ];
    for output in ["text", "html", "graph", "map"] {
        let missing = render(
            output,
            &source,
            &Host {
                deny: Some(0),
                ..Host::default()
            },
        );
        for change in changes {
            let host = Host {
                split: true,
                change: Some(change),
                ..Host::default()
            };
            assert_eq!(render(output, &source, &host), missing);
            assert_eq!((host.checks.get(), host.loads.get()), (4 + 2, 1));
        }
    }
}

#[test]
fn never_cache_a_failed_load_or_a_failed_pin() {
    let host = Host {
        split: true,
        miss_first_load: true,
        ..Host::default()
    };
    let out = expand("![[chart]] ![[chart]]", &host, Default::default());
    assert_eq!(out.text, "… …");
    // The failed load withdraws the record, so nothing loads it again.
    assert_eq!((host.checks.get(), host.loads.get()), (2 + 2, 1));
    for token in [
        cite("chart@7", "red", 0..3).unwrap(),
        format!("[[ref:chart@{}]]", hash_content("red")),
    ] {
        let host = Host {
            split: true,
            ..Host::default()
        };
        let out = expand(&format!("{token} {token}"), &host, Default::default());
        assert_eq!(out.text, "… …");
        assert_eq!((host.checks.get(), host.loads.get()), (2, 2));
    }
}

#[test]
fn distinct_ranges_load_separately_and_cached_bytes_still_spend_budget() {
    let first = cite("chart@7", BODY, 0..4).unwrap();
    let second = cite("chart@7", BODY, 5..10).unwrap();
    let host = Host {
        split: true,
        ..Host::default()
    };
    let out = expand(&format!("!{first} !{second}"), &host, Default::default());
    assert_eq!(out.text, BODY);
    assert_eq!((host.checks.take(), host.loads.take()), (4, 2));
    let options = ExpandOptions {
        max_bytes: 15,
        ..Default::default()
    };
    let out = expand("[[a]][[a]]", &host, options);
    assert_eq!(out.text, "[[a]]⟨incomplete⟩");
    assert_eq!(out.incomplete, Some(DiagnosticCode::ByteLimit));
    assert_eq!((host.checks.get(), host.loads.get()), (3, 1));
}

#[test]
fn repeated_nested_checks_fill_the_budget_even_when_the_bytes_are_shared() {
    struct Atlas<'a> {
        body: &'a str,
        child: Host,
    }

    impl Resolver for Atlas<'_> {
        fn immutable_source(&self, r: &Reference<'_>) -> Option<&dyn ImmutableSource> {
            (r.target == "chart" && self.child.split).then_some(&self.child)
        }

        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            if r.target == "beacon" {
                return Resolution::Found {
                    text: "Open".into(),
                    address: "beacon".into(),
                    hash: hash_content("Open"),
                };
            }
            self.child.resolve(r)
        }

        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            Some(CitationTarget {
                address: "atlas".into(),
                revision: r.revision?.into(),
                text: self.body.into(),
                state: RevisionState::Current,
            })
        }
    }

    let body = "[[chart]] ".repeat(510);
    let source = format!("[[ref:atlas@{}]] ![[beacon]]", hash_content(&body));
    let atlas = |split, deny| Atlas {
        body: &body,
        child: Host {
            split,
            deny,
            ..Host::default()
        },
    };
    for output in ["text", "html", "graph", "map"] {
        let missing = render(output, &source, &atlas(false, Some(0)));
        let granted = render(output, &source, &atlas(false, None));
        assert_ne!(granted, missing);
        for (deny, checks) in [(None, 1020), (Some(2), 511 + 510), (Some(512), 1020 + 510)] {
            for split in [false, true] {
                let host = atlas(split, deny);
                let actual = render(output, &source, &host);
                assert_eq!(&actual, if deny.is_some() { &missing } else { &granted });
                assert_eq!(host.child.checks.get(), checks);
                assert_eq!(host.child.loads.get(), if split { 1 } else { checks });
            }
        }
    }
}
