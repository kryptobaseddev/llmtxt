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
            assert!(text.sources.is_empty() && graph.edges.is_empty());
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
fn section_pins_bind_identity_text_and_optional_title() {
    struct Ink(Option<&'static str>);
    impl Resolver for Ink {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            panic!("unchecked section")
        }

        fn resolve_digest(&self, _: &Reference<'_>) -> Option<DigestTarget> {
            Some(DigestTarget::Section {
                id: "ink".into(),
                text: "blå\n".into(),
                title: self.0.map(str::to_owned),
                state: RevisionState::Current,
            })
        }
    }
    for (title, canonical) in [
        (None, r#"{"id":"ink","text":"blå\n"}"#),
        (Some("A"), r#"{"id":"ink","text":"blå\n","title":"A"}"#),
    ] {
        let pin = hash_content(canonical);
        let embed = format!("![[ref:ink@{pin}]]");
        let ok = expand(&embed, &Ink(title), Default::default());
        assert_eq!(ok.text, "blå\n");
        assert_eq!(ok.sources[0].address, format!("ink@{pin}"));
        assert_eq!(ok.sources[0].hash, hash_content("blå\n"));
        for bad in [
            embed.replace("ink@", "other@"),
            embed.replace(&pin, &hash_content("blå\n")),
            embed.clone(),
        ] {
            let host = Ink(if bad == embed { Some("B") } else { title });
            let checked = check_citations(&bad, &host).next().unwrap();
            assert_eq!(checked.status, CitationStatus::DigestMismatch);
        }
    }
}
