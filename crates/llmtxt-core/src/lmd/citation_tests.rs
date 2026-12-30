use super::*;
use crate::hash_content;
use std::cell::Cell;
use std::collections::BTreeMap;

const RULE: &str = "Store the receipt.";
const RECORD_B: &str = "# Rules\r\n\r\nStore the receipt.\r\n\r\nNext";

#[derive(Default)]
struct Records {
    ordinary: Cell<usize>,
    checked: Cell<usize>,
    denied: Cell<bool>,
}

impl Resolver for Records {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        self.ordinary.set(self.ordinary.get() + 1);
        Resolution::Found {
            text: "latest, never quote this".into(),
            address: r.address.to_string(),
            hash: "latest".into(),
        }
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        self.checked.set(self.checked.get() + 1);
        if self.denied.get() {
            return None;
        }
        use RevisionState::*;
        let (text, state) = match r.address {
            "A@3" => ("# Rules\r\n\r\nErase the receipt.\r\n\r\nNext", Current),
            "B@3" => (RECORD_B, Current),
            "large@3" => {
                return Some(CitationTarget {
                    address: r.address.into(),
                    revision: "3".into(),
                    text: format!("{RECORD_B}{}", "x".repeat(2048)),
                    state: Current,
                });
            }
            "project:demo/old@3" => (RECORD_B, Changed),
            "project:demo/old@4" => ("# First\n\n# Moved\n\nStore the receipt.\n", Current),
            "former@2" => (
                RECORD_B,
                Replaced {
                    successor: "B@3".into(),
                },
            ),
            "wrong@3" => {
                return Some(CitationTarget {
                    address: r.address.into(),
                    revision: "4".into(),
                    text: RECORD_B.into(),
                    state: Changed,
                });
            }
            _ if matches!(r.akb_pin(), Some(AkbPin::Digest(_))) => (RECORD_B, Current),
            _ => return None,
        };
        Some(CitationTarget {
            address: r.address.into(),
            revision: r.revision?.to_owned(),
            text: text.into(),
            state,
        })
    }
}

fn rule(address: &str) -> String {
    let start = RECORD_B.find(RULE).unwrap();
    cite(address, RECORD_B, start..start + RULE.len()).unwrap()
}

#[test]
fn record_a_does_not_contain_record_bs_rule() {
    let resolver = Records::default();
    let good = rule("B@3");
    let wrong = good.replace("B@3", "A@3");
    let input = format!("Code: `{good}`\n\n{wrong} {good} [[B@3]]");
    let checks = check_citations(&input, &resolver).collect::<Vec<_>>();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].status, CitationStatus::PassageNotFound);
    assert_eq!(&input[checks[0].span.clone()], wrong);
    assert_eq!(checks[0].text, None);
    assert_eq!(checks[1].status, CitationStatus::Current);
    assert_eq!(checks[1].text.as_deref(), Some(RULE));
    let embed = format!("!{wrong}");
    let result = expand(&embed, &resolver, ExpandOptions::default());
    assert_eq!(result.text, "…");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::PassageNotFound);
    assert!(result.sources.is_empty());
    assert_eq!(resolver.ordinary.get(), 0);
}

#[test]
fn moved_passage_is_verified_only_in_the_pinned_revision() {
    let resolver = Records::default();
    let old = rule("project:demo/old@3");
    let updated = old.replace("@3", "@4");
    let input = format!("{old} {updated}");
    let mut results = check_citations(&input, &resolver);
    let original = results.next().unwrap();
    assert_eq!(original.status, CitationStatus::Changed);
    assert_eq!(original.text.as_deref(), Some(RULE));
    assert_eq!(
        results.next().unwrap().status,
        CitationStatus::PassageNotFound
    );
    let result = expand(&format!("!{old}"), &resolver, ExpandOptions::default());
    assert_eq!(result.text, RULE);
    assert_eq!(result.sources[0].address, "project:demo/old@3");
    assert_eq!(result.sources[0].hash, hash_content(RULE));
    assert_eq!(resolver.ordinary.get(), 0);
}

#[test]
fn supersession_missing_denial_and_wrong_revision_are_distinct_from_drift() {
    let resolver = Records::default();
    let input = format!(
        "{} {} {}",
        rule("former@2"),
        rule("absent@1"),
        rule("wrong@3")
    );
    let checks = check_citations(&input, &resolver).collect::<Vec<_>>();
    assert_eq!(
        checks[0].status,
        CitationStatus::Replaced {
            successor: "B@3".into()
        }
    );
    assert_eq!(checks[0].text.as_deref(), Some(RULE));
    assert_eq!(checks[1].status, CitationStatus::Missing);
    assert_eq!(checks[2].status, CitationStatus::Missing);
    assert!(checks[2].text.is_none());
    resolver.denied.set(true);
    assert!(
        check_citations(&input, &resolver)
            .all(|c| c.status == CitationStatus::Missing && c.text.is_none())
    );
    assert_eq!(resolver.checked.get(), 6);
    assert_eq!(resolver.ordinary.get(), 0);
}

#[test]
fn every_expansion_checks_permissions_and_digest_before_delivery() {
    let resolver = Records::default();
    let link = rule("B@3");
    let embed = format!("!{link}");
    let wrong = cite("B@3", "other", 0..5).unwrap();
    let source = format!("[[B@3]]\n\n{embed}\n\n!{wrong}");
    let options = || RenderOptions {
        resolver: Some(&resolver),
        embed_url_template: Some("/read/{ref}"),
        ..Default::default()
    };
    let rendered = render_html(&source, options());
    assert!(rendered.html.contains(RULE));
    assert!(!rendered.html.contains("latest, never quote this"));
    assert!(!rendered.html.contains("hx-get"));
    assert!(!rendered.html.contains("data-passage="));
    assert_eq!(
        rendered.diagnostics[0].code,
        DiagnosticCode::PassageNotFound
    );
    // The failed passage is checked again before delivery too.
    assert_eq!(resolver.checked.get(), 4);
    assert_eq!(resolver.ordinary.get(), 2);
    assert_eq!(
        expand(&embed, &resolver, ExpandOptions::default()).text,
        RULE
    );
    resolver.denied.set(true);
    assert_eq!(
        expand(&embed, &resolver, ExpandOptions::default()).text,
        "…"
    );
    let denied = render_html(&embed, options());
    assert_eq!(denied.diagnostics[0].code, DiagnosticCode::Missing);
    assert!(!denied.html.contains(RULE));
    assert!(!denied.html.contains("hx-get"));
    assert_eq!(resolver.checked.get(), 8);
}

#[test]
fn akb_pins_match_whole_tokens_and_decimal_digests_are_opaque() {
    let digits = "1".repeat(64);
    let hex = "fa".repeat(32);
    let input = format!(
        "[[project:name/key@3]] [[key@3]] [[ref:id@{digits}]] [[ref:id@{hex}]] [[key@9007199254740991]]"
    );
    let doc = scan(&input);
    use AkbPin::*;
    assert_eq!(
        doc.references
            .iter()
            .filter_map(Reference::akb_pin)
            .collect::<Vec<_>>(),
        [
            Revision(3),
            Revision(3),
            Digest(&digits),
            Digest(&hex),
            Revision(9_007_199_254_740_991)
        ]
    );
    let address = format!("ref:id@{digits}");
    let resolver = Records::default();
    let citation = rule(&address);
    let checked = check_citations(&citation, &resolver).next().unwrap();
    assert_eq!(checked.address, address);
    assert_eq!(checked.status, CitationStatus::DigestMismatch);
    assert_eq!(resolver.checked.get(), 1);
    assert_eq!(resolver.ordinary.get(), 0);
}

#[test]
fn invalid_pins_never_become_checked_citations_or_lose_their_suffix() {
    let resolver = Records::default();
    let digits = "1".repeat(64);
    let invalid = [
        "key@".to_string(),
        "key@-2".into(),
        "key@+3".into(),
        "project:name/key@1.2".into(),
        "key@2x".into(),
        "key@1e3".into(),
        "key@01".into(),
        "key@0".into(),
        "key@3@4".into(),
        "key@9007199254740992".into(),
        "project:name/key@3/extra".into(),
        format!("key@{digits}"),
        format!("ref:id@{digits}x"),
        format!("ref:id@{}", "A".repeat(64)),
        "ref:id@3".into(),
        "key@3~0:1:bad".into(),
        format!("key~0:1:{digits}"),
        format!("key@3~0:1:{digits}x"),
        format!("key@3~5:2:{digits}"),
        format!("key@3~0:{}:{digits}", "9".repeat(45)),
        format!("key@bad~0:1:{digits}"),
        format!("project:bad/extra/key@3~0:1:{digits}"),
    ];
    for address in invalid {
        let input = format!("[[{address}]]");
        let doc = scan(&input);
        assert!(
            matches!(doc.references.as_slice(), [r] if r.address == address && r.akb_pin().is_none() && r.passage.is_none()),
            "{address}"
        );
        assert!(check_citations(&input, &resolver).next().is_none());
        assert_eq!(cite(&address, "ok", 0..2), Err(CiteError::InvalidAddress));
    }
    assert_eq!((resolver.ordinary.get(), resolver.checked.get()), (0, 0));
}

#[test]
fn cite_uses_exact_block_bytes_and_reports_source_spans_in_both_units() {
    let block = scan(RECORD_B)
        .blocks
        .into_iter()
        .find(|b| b.kind == BlockKind::Paragraph)
        .unwrap();
    let link = cite("B@3", RECORD_B, block.span.clone()).unwrap();
    let source = format!("🦀 {}", link.replace("]]", "|label]]"));
    let doc = scan(&source);
    let r = &doc.references[0];
    let p = r.passage.as_ref().unwrap();
    assert_eq!(p.bytes, block.span);
    assert_eq!(p.sha256, block.sha256);
    assert_eq!(&source[p.span.clone()], p.to_string());
    assert_eq!(&source[p.sha256_span.clone()], p.sha256);
    assert_eq!(&source[p.start_span.clone()], p.bytes.start.to_string());
    assert_eq!(&source[p.end_span.clone()], p.bytes.end.to_string());
    assert_eq!(&source[r.revision_span.clone().unwrap()], "3");
    assert_eq!(&source[r.target_span.clone()], "B");
    let utf16 = scan_utf16(&source);
    let units = source.encode_utf16().collect::<Vec<_>>();
    let u = utf16.references[0].passage.as_ref().unwrap();
    assert_eq!(u.bytes, p.bytes);
    for (a, b) in [
        (&p.span, &u.span),
        (&p.start_span, &u.start_span),
        (&p.end_span, &u.end_span),
        (&p.sha256_span, &u.sha256_span),
    ] {
        assert_eq!(
            &source[a.clone()],
            String::from_utf16(&units[b.clone()]).unwrap()
        );
    }
    let renamed = rewrite_references(&source, &BTreeMap::from([("B", "A")])).unwrap();
    assert_eq!(renamed.source, source.replace("B@3", "A@3"));
    for range in [0..0, 1..2, 0..usize::MAX] {
        assert_eq!(cite("B@3", "🦀", range), Err(CiteError::InvalidSpan));
    }
}

fn assert_ordinary(address: &str) {
    let input = format!("[[{address}]]");
    // Legacy wikilinks split only the last name-like suffix, with any first character.
    let (base, revision) = address
        .rsplit_once('@')
        .filter(|(base, suffix)| {
            !base.is_empty()
                && !suffix.is_empty()
                && suffix
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        })
        .map_or((address, None), |(base, suffix)| (base, Some(suffix)));
    let (scheme, target) = base
        .split_once(':')
        .filter(|(s, t)| !t.is_empty() && s.chars().all(char::is_alphabetic))
        .map_or((None, base), |(s, t)| (Some(s), t));
    let doc = scan(&input);
    assert_eq!(doc.references.len(), 1, "{address}");
    let r = &doc.references[0];
    assert_eq!(
        (r.kind, r.address, r.scheme, r.target, r.revision),
        (ReferenceKind::Link, address, scheme, target, revision)
    );
    assert!(r.akb_pin().is_none() && r.passage.is_none(), "{address}");
    assert_eq!(graph(&[("doc", &input)]).edges[0].to, address);
    let edited = rewrite_references_in(
        &input,
        ReferenceKind::Link,
        scheme,
        &BTreeMap::from([(target, "next")]),
    )
    .unwrap();
    let mut wanted = input.clone();
    wanted.replace_range(r.target_span.clone(), "next");
    assert_eq!(edited.source, wanted);
    let html = render_html(&input, RenderOptions::default()).html;
    assert!(html.contains("class=\"lmd-ref\"") && html.contains(&format!(">{address}</a>")));
    assert!(html.contains(&format!("data-target=\"{target}\"")));
}

#[test]
fn ordinary_at_links_survive_scan_graph_rewrite_and_render() {
    for target in [
        "user@example.com",
        "@alice",
        "my doc@3",
        "pkg@1.2",
        "doc@58e1a",
        "icon@2x",
        "release@2024-01-01",
    ] {
        assert_ordinary(target);
    }
}

#[test]
fn non_pin_suffixes_preserve_the_legacy_wikilink_grammar() {
    for base in [
        "a",
        "x y",
        "project:q/key",
        "ref:key",
        "other:key",
        "a@b",
        "",
    ] {
        for first in ["0", "1", "8", "a", "-", "_", ".", "+", "🦀", "@"] {
            for tail in ["x", "a1", "-01", ".2", "~0:1:partial", "@tail", "/x", "ß"] {
                assert_ordinary(&format!("{base}@{first}{tail}"));
            }
        }
    }
}

#[test]
fn checks_bound_every_lookup_and_never_reuse_quotes() {
    let resolver = Records::default();
    let link = rule("B@3");
    let mut input = link.repeat(10);
    for i in 0..1024 {
        input.push_str(&link.replace("B@3", &format!("absent{i}@3")));
    }
    input.push_str(&link);
    let results = check_citations(&input, &resolver).collect::<Vec<_>>();
    assert_eq!(resolver.checked.get(), 1024);
    assert_eq!(results.len(), 1035);
    assert_eq!(results[10].status, CitationStatus::Missing);
    assert_eq!(results[1033].status, CitationStatus::ResolutionLimit);
    assert_eq!(results[1034].status, CitationStatus::ResolutionLimit);
    assert!(results[1034].text.is_none());
    resolver.denied.set(true);
    assert_eq!(
        check_citations(&link, &resolver).next().unwrap().status,
        CitationStatus::Missing
    );
    assert_eq!(resolver.checked.get(), 1025);
}

#[test]
fn checked_links_charge_the_passage_each_time() {
    let resolver = Records::default();
    let source = rule("large@3").repeat(10);
    let rendered = render_html(
        &source,
        RenderOptions {
            max_source_bytes: 4096,
            resolver: Some(&resolver),
            ..Default::default()
        },
    );
    assert!(
        rendered.diagnostics.is_empty(),
        "{:?}",
        rendered.diagnostics
    );
    assert_eq!(resolver.checked.get(), 20);
    assert_eq!(rendered.html.matches("data-passage=").count(), 10);
}

#[test]
fn digest_pins_check_actual_bytes_even_if_the_resolver_echoes_the_hash() {
    struct Echo;
    impl Resolver for Echo {
        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            Some(CitationTarget {
                address: r.address.into(),
                revision: r.revision?.into(),
                text: "wrong body".into(),
                state: RevisionState::Current,
            })
        }
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            Resolution::Found {
                text: "wrong body".into(),
                address: r.address.into(),
                hash: r.revision.unwrap().into(),
            }
        }
    }
    let address = format!("ref:id@{}", hash_content(RECORD_B));
    let checked = rule(&address);
    let resolver = Records::default();
    assert_eq!(
        check_citations(&checked, &resolver).next().unwrap().status,
        CitationStatus::Current
    );
    let input = format!("![[{address}]]");
    assert_eq!(
        check_citations(&input, &Echo).next().unwrap().status,
        CitationStatus::DigestMismatch
    );
    let expanded = expand(&input, &Echo, ExpandOptions::default());
    assert_eq!(expanded.text, "…");
    assert_eq!(expanded.diagnostics[0].code, DiagnosticCode::DigestMismatch);
    let rendered = render_html(
        &input,
        RenderOptions {
            resolver: Some(&Echo),
            embed_url_template: Some("/read/{ref}"),
            ..Default::default()
        },
    );
    assert_eq!(rendered.diagnostics[0].code, DiagnosticCode::DigestMismatch);
    assert!(!rendered.html.contains("wrong body"));
    assert!(!rendered.html.contains("hx-get"));
}

#[test]
fn subject_lookup_reports_only_in_force_records_or_a_scoped_conflict() {
    let target = |state, text: &str| CitationTarget {
        address: "receipt".into(),
        state,
        text: text.into(),
        revision: "3".into(),
    };
    let replaced = target(
        RevisionState::Replaced {
            successor: "B@3".into(),
        },
        "obsolete",
    );
    let changed = target(RevisionState::Changed, "previous");
    let current = target(RevisionState::Current, RULE);
    let other = target(RevisionState::Current, "different");
    let candidate = |subject, scope, address, target| SubjectRecord {
        subject,
        scope,
        address,
        target,
    };
    let mut records = vec![
        candidate("receipt", "sales", "A@3", &replaced),
        candidate("receipt", "sales", "D@3", &changed),
        candidate("receipt", "other", "E@3", &other),
        candidate("price", "sales", "F@3", &other),
    ];
    assert_eq!(
        lookup_subject(&records, "receipt", "sales"),
        SubjectLookup::Missing
    );
    records.push(candidate("receipt", "sales", "B@3", &current));
    assert_eq!(
        lookup_subject(&records, "receipt", "sales"),
        SubjectLookup::Found {
            address: "B@3",
            revision: "3",
            text: RULE,
        }
    );
    records.push(candidate("receipt", "sales", "C@3", &other));
    records.reverse();
    assert_eq!(
        lookup_subject(&records, "receipt", "sales"),
        SubjectLookup::Conflict {
            addresses: vec!["B@3", "C@3"],
        }
    );
}

#[test]
fn whole_digest_uses_checked_state_instead_of_assuming_current() {
    struct History;
    impl Resolver for History {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            panic!("unchecked")
        }
        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            let state = match r.target {
                "old" => RevisionState::Replaced {
                    successor: "new@2".into(),
                },
                "edited" => RevisionState::Changed,
                "new" => RevisionState::Current,
                _ => return None,
            };
            Some(CitationTarget {
                address: r.address.into(),
                revision: r.revision?.into(),
                text: RULE.into(),
                state,
            })
        }
    }
    let hash = hash_content(RULE);
    let input = format!(
        "[[ref:old@{hash}]] [[ref:edited@{hash}]] [[ref:new@{hash}]] [[ref:missing@{hash}]]"
    );
    let statuses = check_citations(&input, &History)
        .map(|r| r.status)
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            CitationStatus::Replaced {
                successor: "new@2".into()
            },
            CitationStatus::Changed,
            CitationStatus::Current,
            CitationStatus::Missing
        ]
    );
}

#[test]
fn checked_budget_charges_each_passage_not_full_targets() {
    struct Books(Cell<usize>);
    impl Resolver for Books {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            panic!("unchecked")
        }
        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            self.0.set(self.0.get() + 1);
            Some(CitationTarget {
                address: r.address.into(),
                revision: r.revision?.into(),
                text: "x".repeat(3 * 1024 * 1024),
                state: RevisionState::Current,
            })
        }
    }
    let books = Books(Cell::new(0));
    let first = cite("one@3", "xxx", 0..1).unwrap();
    let second = cite("two@3", "xxx", 0..2).unwrap();
    let third = cite("one@3", "xxx", 2..3).unwrap();
    let input = format!("{first} {second} {third} {first}");
    assert_eq!(
        check_citations(&input, &books)
            .map(|r| r.text.unwrap())
            .collect::<Vec<_>>(),
        ["x", "xx", "x", "x"].map(Into::into)
    );
    assert_eq!(books.0.get(), 4);
    let render = render_html(
        &input,
        RenderOptions {
            resolver: Some(&books),
            max_source_bytes: 1024,
            ..Default::default()
        },
    );
    assert!(render.diagnostics.is_empty());
    assert_eq!(books.0.get(), 12);
    let body = "x".repeat(1024);
    let input = format!(
        "{} {}",
        cite("a@1", &body, 0..600).unwrap(),
        cite("b@1", &body, 0..600).unwrap()
    );
    let render = render_html(
        &input,
        RenderOptions {
            resolver: Some(&books),
            max_source_bytes: 1024,
            ..Default::default()
        },
    );
    assert_eq!(render.diagnostics[0].code, DiagnosticCode::ByteLimit);
}
