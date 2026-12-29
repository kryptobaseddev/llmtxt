//! Public examples, independent of the optional acceptance fixture.
use llmtxt_core::{hash_content, lmd::*};
use std::cell::Cell;

struct Access(Cell<usize>, usize);

impl Resolver for Access {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution {
        let calls = self.0.get();
        self.0.set(calls + 1);
        if calls < self.1 {
            Resolution::Found {
                address: reference.address.into(),
                text: "blue".into(),
                hash: hash_content("blue"),
            }
        } else {
            Resolution::Missing
        }
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        let Resolution::Found { text, .. } = self.resolve(r) else {
            return None;
        };
        Some(CitationTarget {
            revision: r.revision?.into(),
            text,
            state: RevisionState::Current,
        })
    }
}

fn render(source: &str, host: &dyn Resolver) -> Rendered {
    render_html(
        source,
        RenderOptions {
            resolver: Some(host),
            include_toc: true,
            embed_url_template: Some("/lazy/{ref}"),
            ..Default::default()
        },
    )
}

#[test]
fn project_and_digest_pins_are_distinct_whole_tokens() {
    let digits = "8".repeat(64);
    let text = format!("[[project:demo/palette@2]] [[ref:ink@{digits}]] [[ref:ink@2]]");
    let doc = scan(&text);
    assert_eq!(doc.references.len(), 3);
    assert!(doc.references[2].akb_pin().is_none());
    assert_eq!(doc.references[0].akb_pin(), Some(AkbPin::Revision(2)));
    assert_eq!(doc.references[1].akb_pin(), Some(AkbPin::Digest(&digits)));
}

#[test]
fn render_then_refuse_the_same_field_on_a_fresh_lookup() {
    let host = Access(Cell::new(0), 2);
    let render = || {
        render_html(
            "![[palette@2]]",
            RenderOptions {
                resolver: Some(&host),
                ..Default::default()
            },
        )
    };
    assert!(render().html.contains("blue"));
    let denied = render();
    assert_eq!(host.0.get(), 3);
    assert_eq!(denied.diagnostics[0].code, DiagnosticCode::Missing);
    assert!(!denied.html.contains("blue"));
    assert!(!denied.html.contains(&hash_content("blue")));
}

#[test]
fn duplicate_links_and_embeds_recheck_each_load_before_delivery() {
    for link in [
        "[[palette@2]]".to_owned(),
        cite("ink@3", "blue", 0..4).unwrap(),
        format!("[[ref:ink@{}]]", hash_content("blue")),
    ] {
        for prefix in ["", "!"] {
            let pair = format!("{prefix}{link} {prefix}{link}");
            for (grants, calls) in [(0, 2), (1, 3), (2, 4), (3, 4), (4, 4)] {
                let host = Access(Cell::new(0), grants);
                let text = expand(&pair, &host, Default::default());
                assert_eq!(host.0.get(), calls);
                host.0.set(0);
                let page = render(&pair, &host);
                assert_eq!(host.0.get(), calls);
                if grants < 4 {
                    assert_eq!(text.text, "… …");
                    assert!(text.sources.is_empty());
                    assert_eq!(page.html, "<p>… …</p>\n");
                } else if prefix == "!" {
                    assert_eq!(text.text, "blue blue");
                    assert_eq!(text.sources.len(), 1);
                    assert_eq!(page.html.matches("blue").count(), 2);
                } else {
                    assert_eq!(text.text, pair);
                    assert_eq!(page.html.matches("<a ").count(), 2);
                }
            }
        }
    }
}

#[test]
fn refusals_have_one_reader_projection_and_private_diagnostics() {
    use serde_json::json;
    let mut control = None;
    for (link, grants, code) in [
        ("[[missing@1]]".into(), 0, DiagnosticCode::Missing),
        (
            "[[project:private/forbidden@9]]".into(),
            0,
            DiagnosticCode::Missing,
        ),
        ("[[ambiguous@2]]".into(), 0, DiagnosticCode::Missing),
        ("[[revoked@2]]".into(), 1, DiagnosticCode::Missing),
        (
            format!("[[ref:stale@{}]]", hash_content("red")),
            2,
            DiagnosticCode::DigestMismatch,
        ),
        (
            cite("moved@3", "pink", 0..4).unwrap(),
            2,
            DiagnosticCode::PassageNotFound,
        ),
    ] {
        for prefix in ["", "!"] {
            let source = format!("{prefix}{link}");
            let host = Access(Cell::new(0), grants);
            let text = expand(&source, &host, Default::default());
            host.0.set(0);
            let page = render(&source, &host);
            host.0.set(0);
            let graph = reader_graph(&[("root", &source)], &host);
            assert_eq!(text.text, "…");
            assert_eq!(page.html, "<p>…</p>\n");
            assert!(text.sources.is_empty());
            assert!(!page.html.contains("data-"));
            assert!(!page.html.contains("hx-get"));
            assert!(!page.html.contains("href="));
            assert!(!page.html.contains("/lazy/"));
            assert!(json!(text).get("diagnostics").is_none());
            assert!(json!(page).get("diagnostics").is_none());
            assert!(graph.edges.is_empty());
            assert!(graph.backlinks.is_empty() && graph.dangling.is_empty());
            for diagnostic in [&text.diagnostics[0], &page.diagnostics[0]] {
                assert_eq!(diagnostic.code, code);
                assert_eq!(diagnostic.span, 0..source.len());
            }
            let projection = json!([text, page, graph]);
            assert_eq!(
                control.get_or_insert_with(|| projection.clone()),
                &projection
            );
        }
    }
}

#[test]
fn heading_metadata_and_graph_offsets_do_not_reveal_hidden_tokens() {
    let hidden = "[[project:secret/key@27|private]]";
    let source = format!("## A {hidden}\n\n![alt {hidden}](image)");
    let page = render(&source, &Access(Cell::new(0), 0));
    assert_eq!(page.title.as_deref(), Some("A …"));
    assert_eq!(page.toc[0].title, "A …");
    assert_eq!(page.toc[0].id, "lmd-h-a");
    assert!(!serde_json::to_string(&page).unwrap().contains("secret"));
    let source = format!("{hidden} [bad](javascript:alert)");
    let page = render(&source, &Access(Cell::new(0), 0));
    let unsafe_url = page
        .diagnostics
        .iter()
        .find(|d| d.code == DiagnosticCode::UnsafeUrl)
        .unwrap();
    assert_eq!(&source[unsafe_url.span.clone()], "[bad](javascript:alert)");
    let source = format!("{hidden} [[open]]");
    struct Partial;
    impl Resolver for Partial {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            if r.address == "open" {
                Access(Cell::new(0), 1).resolve(r)
            } else {
                Resolution::Missing
            }
        }
    }
    let graph = reader_graph(&[("root", &source)], &Partial);
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].span, "… ".len().."… [[open]]".len());
    assert_eq!(graph.dangling, ["open"]);
}

#[test]
fn single_revocation_discards_buffered_output_and_provenance() {
    let source = format!("![[ref:ink@{}]]", hash_content("blue"));
    let host = Access(Cell::new(0), 1);
    let text = expand(&source, &host, Default::default());
    assert_eq!(host.0.get(), 2);
    assert_eq!(text.text, "…");
    assert!(text.sources.is_empty());
    host.0.set(0);
    let page = render(&source, &host);
    assert_eq!(host.0.get(), 2);
    assert_eq!(page.html, "<p>…</p>\n");
    let reader = serde_json::json!([text, page]).to_string();
    for secret in [
        "blue",
        "ink",
        "diagnostics",
        "data-",
        "hx-get",
        &hash_content("blue"),
    ] {
        assert!(!reader.contains(secret));
    }
}

#[test]
fn section_pins_bind_identity_text_and_optional_title() {
    struct SectionHost<'a>(&'a str, Option<&'a str>);
    impl Resolver for SectionHost<'_> {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            panic!("unchecked section")
        }

        fn resolve_digest(&self, _: &Reference<'_>) -> Option<DigestTarget> {
            Some(DigestTarget::Section {
                id: "a".into(),
                text: self.0.into(),
                title: self.1.map(str::to_owned),
                state: RevisionState::Current,
            })
        }
    }
    // Independent AKB reference-format vectors (0.15.2).
    for (text, title, pin) in [
        (
            "Hello.",
            None,
            "0f9432d9d7f98f28a0ae5271cc795e64beab7928025481f49a508e096eb41cb2",
        ),
        (
            "Hello.",
            Some(""),
            "85be23a5f80265a5b2882fd79c1c934c453038a90dcdabc26dcc1e575e647617",
        ),
        (
            "A \"b\"\r\nπ",
            Some("T"),
            "3af68d3780754efb99edf1b78d882c3c0d6a893f355f05533f12e935fb915433",
        ),
    ] {
        let host = SectionHost(text, title);
        let address = format!("ref:a@{pin}");
        let embed = format!("![[{address}]]");
        let ok = expand(&embed, &host, Default::default());
        assert_eq!(ok.text, text);
        assert_eq!(ok.sources[0].address, format!("a@{pin}"));
        assert_eq!(ok.sources[0].hash, hash_content(text));
        let passage = cite(&address, text, 0..1).unwrap();
        assert_eq!(
            check_citations(&passage, &host)
                .next()
                .unwrap()
                .text
                .as_deref(),
            Some(&text[..1])
        );
        for (bad, resolver) in [
            (embed.replace("a@", "other@"), &host),
            (embed.replace(pin, &hash_content(text)), &host),
            (embed.clone(), &SectionHost(text, Some("changed"))),
        ] {
            let checked = check_citations(&bad, resolver).next().unwrap();
            assert_eq!(checked.status, CitationStatus::DigestMismatch);
        }
    }
}

#[test]
fn changed_parent_drops_children_and_their_diagnostics_before_delivery() {
    struct Changed(Cell<bool>);
    impl Resolver for Changed {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            let text = match r.address {
                "parent" if !self.0.replace(true) => "![[child]] ![[private]]",
                "parent" => "different",
                "child" => "secret",
                _ => return Resolution::Missing,
            };
            Resolution::Found {
                address: r.address.into(),
                text: text.into(),
                hash: "unchanged host hash".into(),
            }
        }
    }

    let authored = "![[parent]]";
    let text = expand(authored, &Changed(Cell::new(false)), Default::default());
    let page = render(authored, &Changed(Cell::new(false)));
    assert_eq!(text.text, "…");
    assert_eq!(page.html, "<p>…</p>\n");
    assert!(text.sources.is_empty());
    for diagnostics in [text.diagnostics, page.diagnostics] {
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].address.is_none());
        assert_eq!(diagnostics[0].span, 0..authored.len());
    }
}

#[test]
fn delivery_revokes_all_aliases_of_the_same_source() {
    struct Aliases(Cell<usize>);
    impl Resolver for Aliases {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            let n = self.0.get() + 1;
            self.0.set(n);
            if n == 4 {
                return Resolution::Missing;
            }
            Resolution::Found {
                address: "canonical".into(),
                text: "private".into(),
                hash: hash_content("private"),
            }
        }
    }
    for pair in ["![[one]] ![[two]]", "[[one]] [[two]]"] {
        let host = Aliases(Cell::new(0));
        let text = expand(pair, &host, Default::default());
        assert_eq!(host.0.get(), 4);
        assert_eq!(text.text, "… …");
        assert!(text.sources.is_empty());
        host.0.set(0);
        assert_eq!(render(pair, &host).html, "<p>… …</p>\n");
        host.0.set(0);
        assert!(reader_graph(&[("root", pair)], &host).edges.is_empty());
        assert_eq!(host.0.get(), 4);
    }
}

#[test]
fn reader_limits_are_explicit_and_distinct_from_denial() {
    let host = Access(Cell::new(0), usize::MAX);
    let source = "@user #tag ".repeat(256) + &"[[allowed]] ".repeat(488);
    let text = expand(&source, &host, Default::default());
    let page = render(&source, &host);
    let graph = reader_graph(&[("root", &source)], &host);
    assert_eq!(host.0.get(), 3 * 1024);
    assert_eq!(graph.edges.len(), 512);
    assert_eq!(serde_json::json!(graph)["truncated"], true);
    for result in [serde_json::json!(text), serde_json::json!(page)] {
        assert_eq!(result["incomplete"], "resolutionLimit");
        assert!(result.get("diagnostics").is_none());
    }
    for output in [&text.text, &page.html] {
        assert!(!output.contains('…'));
        assert!(!output.contains("allowed"));
        assert!(output.contains("incomplete"));
    }
    let exact = "[[ok]] ".repeat(512);
    let exact = reader_graph(&[("root", &exact)], &host);
    assert_eq!(serde_json::json!(exact)["truncated"], false);
}
