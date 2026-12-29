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
        let Resolution::Found { address, text, .. } = self.resolve(r) else {
            return None;
        };
        Some(CitationTarget {
            address,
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

        fn resolve_digest(&self, r: &Reference<'_>) -> Option<DigestTarget> {
            Some(DigestTarget::Section {
                address: format!("a@{}", r.revision?),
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

struct Child<'a>(&'a str);

impl Resolver for Child<'_> {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        if r.address != "child" {
            return Resolution::Missing;
        }
        Resolution::Found {
            address: "child".into(),
            text: self.0.into(),
            hash: hash_content(self.0),
        }
    }

    fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
        Some(CitationTarget {
            address: "child".into(),
            text: self.0.into(),
            revision: r.revision?.into(),
            state: RevisionState::Current,
        })
    }
}

fn journal(address: &str) -> String {
    format!("# Journal\n\nPreview.\n\n## Window\n\nAmber ^memo\n\n## Aside\n\n[[{address}]]")
}

fn excerpt() -> String {
    let body = journal("child");
    let start = body.find("Amber").unwrap();
    format!("!{}", cite("child@3", &body, start..start + 5).unwrap())
}

fn check_view(input: &str, visible: &str) {
    for address in ["child", "restricted@7"] {
        let body = journal(address);
        let host = Child(&body);
        let text = expand(input, &host, Default::default());
        let page = render(input, &host);
        assert!(text.text.contains(visible) && page.html.contains(visible));
        assert!(matches!(text.sources.as_slice(), [s] if s.hash == hash_content(&text.text)));
        let output = serde_json::to_string(&(text, page)).unwrap();
        assert!(!output.contains(&hash_content(&body)));
        assert!(!output.contains("restricted"));
    }
}

#[test]
fn outline_hashes_only_delivered_headings() {
    check_view("![[child|outline]]", "Window");
}

#[test]
fn summary_hashes_only_the_delivered_paragraph() {
    check_view("![[child|summary]]", "Preview.");
}

#[test]
fn block_hashes_only_delivered_text() {
    check_view("![[child#^memo]]", "Amber");
}

#[test]
fn section_hashes_only_delivered_text() {
    check_view("![[child#Window]]", "Amber");
}

#[test]
fn passage_hashes_only_delivered_text() {
    check_view(&excerpt(), "Amber");
}

#[test]
fn card_hashes_only_the_rendered_card() {
    check_view("![[child|card]]", "Journal (child,");
}

#[test]
fn changing_an_unseen_address_cannot_change_any_reader_bytes() {
    let input = format!(
        "![[child|outline]] ![[child|summary]] ![[child#^memo]] ![[child#Window]] {} ![[child|card]] ![[child]]",
        excerpt()
    );
    let project = |address| {
        let body = journal(address);
        let host = Child(&body);
        let roots = [("root", input.as_str())];
        let text = expand(&input, &host, Default::default());
        assert_eq!(text.text.ends_with("[[child]]"), address == "child");
        serde_json::to_string(&(
            text,
            render(&input, &host),
            reader_graph(&roots, &host),
            reader_map(&roots, usize::MAX, &host),
        ))
        .unwrap()
    };
    let denied = project("oak@7");
    assert_ne!(denied, project("child"));
    assert_eq!(denied, project("much-longer-maple@29"));
}

#[test]
fn html_citation_attributes_cannot_fingerprint_a_refused_reference() {
    for address in ["child", "private"] {
        let body = format!("[[{address}]] amber");
        let host = Child(&body);
        for link in [
            cite("child@3", &body, 0..body.len()).unwrap(),
            cite("child@3", &body, body.len() - 5..body.len()).unwrap(),
            format!("[[ref:child@{}]]", hash_content(&body)),
        ] {
            let text = expand(&link, &host, Default::default());
            let page = render(&link, &host);
            if address == "child" {
                assert_eq!(text.text, link);
                assert!(page.html.contains("data-revision="));
                assert_eq!(page.html.contains("data-passage="), link.contains('~'));
            } else {
                assert_eq!(text.text, "…");
                assert_eq!(page.html, "<p>…</p>\n");
                assert!(reader_graph(&[("root", &link)], &host).edges.is_empty());
            }
        }
    }
}

#[test]
fn digest_embeds_keep_unseen_bytes_out_of_headings_and_maps() {
    struct Pinned<'a>(&'a str);
    impl Resolver for Pinned<'_> {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            Child(self.0).resolve(r)
        }

        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            Some(CitationTarget {
                address: format!("child@{}", hash_content(self.0)),
                ..Child(self.0).resolve_citation(r)?
            })
        }
    }
    let project = |address| {
        let body = journal(address);
        let pin = hash_content(&body);
        let host = Pinned(&body);
        let input =
            format!("## See ![[ref:child@{pin}#Window]]\n\n![[ref:child@{pin}|card]]\n\n[[child]]");
        let roots = [("root", input.as_str())];
        let text = expand(&input, &host, Default::default());
        assert!(text.text.contains("Amber"));
        let page = render(&input, &host);
        assert!(page.html.contains("Amber"));
        assert!(page.html.contains("Journal (child,"));
        assert!(page.html.contains("data-target=\"child\""));
        let output = serde_json::to_string(&(
            text,
            page,
            reader_graph(&roots, &host),
            reader_map(&roots, usize::MAX, &host),
        ))
        .unwrap();
        assert!(!output.contains(&pin));
        output
    };
    assert_eq!(project("oak@7"), project("much-longer-maple@29"));
}

#[test]
fn frontmatter_is_checked_in_metadata_and_embedded_views() {
    let mut control = None;
    for token in ["[[secretkey@3]]", "[[longer-secret-key@123|label]]"] {
        let source = format!(
            "---\ntitle: About {token}\ndescription: 'See {token}'\nother: {token}\n---\nBody"
        );
        let host = Child(&source);
        let page = render(&source, &host);
        assert_eq!(page.title.as_deref(), Some("About …"));
        assert_eq!(page.summary.as_deref(), Some("See …"));
        assert_eq!(page.html, "<p>Body</p>\n");
        let text = expand(
            "![[child]] ![[child|card]] ![[child|summary]]",
            &host,
            Default::default(),
        );
        assert!(text.text.starts_with(&source.replace(token, "…")));
        assert!(text.text.contains("About … (child,"));
        assert!(text.text.ends_with("See …"));
        let view = serde_json::json!([page, text, render("![[child]]", &host)]);
        assert!(!view.to_string().contains("secret"));
        assert_eq!(control.get_or_insert_with(|| view.clone()), &view);
    }
}

#[test]
fn frontmatter_offsets_and_attributes_do_not_reveal_refusals() {
    let source =
        "---\nsummary: 'By @secret'\n---\n:::note {title=\"See [[secretkey@3]]\"}\n[[child]]\n:::";
    let host = Child("ok");
    let page = render(source, &host);
    assert_eq!(page.summary.as_deref(), Some("By …"));
    assert!(page.html.contains("data-attr-title=\"See …\""));
    assert!(page.html.contains("data-target=\"child\""));
    let graph = reader_graph(&[("root", source)], &host);
    let projected = source
        .replace("@secret", "…")
        .replace("[[secretkey@3]]", "…");
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(&projected[graph.edges[0].span.clone()], "[[child]]");
}

#[test]
fn passage_edges_cannot_split_a_nested_reference() {
    let body = "α [[secretref@3]] β";
    let start = body.find("retref").unwrap();
    let end = body.find("@3").unwrap();
    for (range, expected) in [
        (start..body.len(), "…"),
        (0..end, "…"),
        (start..end, "…"),
        (0..body.len(), "α … β"),
    ] {
        let quote = format!("!{}", cite("quote@1", body, range).unwrap());
        let host = Child(body);
        let text = expand(&quote, &host, Default::default());
        assert_eq!(text.text, expected);
        assert_eq!(render(&quote, &host).html, format!("<p>{expected}</p>\n"));
        if expected == "…" {
            assert!(text.sources.is_empty());
            assert!(reader_graph(&[("root", &quote)], &host).edges.is_empty());
            assert_eq!(
                reader_map(&[("root", &quote)], usize::MAX, &host).text,
                map(&[("root", "…")], usize::MAX)
            );
        }
    }
}

#[test]
fn redaction_cannot_create_unchecked_navigation() {
    let host = Access(Cell::new(0), 0);
    let source = "@secretuser#secretchannel #secretgroup@other";
    let page = render(source, &host);
    assert_eq!(host.0.get(), 2);
    assert_eq!(page.html, "<p>…#secretchannel …@other</p>\n");
    assert_eq!(render("![[child]]", &Child(source)).html, page.html);
    let open = Access(Cell::new(0), 4);
    let page = render("@open #tag", &open);
    assert_eq!(open.0.get(), 4);
    assert_eq!(page.html.matches("data-target=").count(), 2);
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
    for count in 511..=513 {
        let links = "[[ok]] ".repeat(count);
        let exact = reader_graph(&[("root", &links)], &host);
        assert_eq!(exact.truncated, count > 512);
        assert_eq!(exact.edges.len(), count.min(512));
        let text = expand(&links, &host, Default::default());
        let page = render(&links, &host);
        assert_eq!(text.text.matches("[[ok]]").count(), count.min(512));
        assert_eq!(page.html.matches("data-target=").count(), count.min(512));
        for limit in [text.incomplete, page.incomplete] {
            assert_eq!(
                limit,
                (count > 512).then_some(DiagnosticCode::ResolutionLimit)
            );
        }
    }
}

#[test]
fn reader_map_counts_and_hashes_only_the_redacted_document() {
    let source =
        "---\ntitle: About [[secretkey@3]]\n---\n## A [[secretkey@3]]\n@user#inert [[child]]";
    let projected = "---\ntitle: About …\n---\n## A …\n…#inert [[child]]";
    let out = reader_map(&[("root", source)], usize::MAX, &Child("ok"));
    let first = format!(
        "root\tAbout …\t{} B\t{}\tin=0 out=1",
        projected.len(),
        &hash_content(projected)[..8]
    );
    assert_eq!(out.text.lines().next(), Some(first.as_str()));
    assert!(out.text.contains("root#h-a\tA …\t"));
    assert!(!out.text.contains("secret"));
    assert!(out.incomplete.is_none());
    let host = Access(Cell::new(0), 3);
    let docs = [
        ("a", "---\ntitle: [[hidden]]\n---"),
        ("b", "---\ntitle: [[hidden]]\n---"),
    ];
    let out = reader_map(&docs, usize::MAX, &host);
    assert_eq!(host.0.get(), 4);
    assert_eq!(out.text.matches("\t…\t").count(), 2);
}

#[test]
fn passage_boundaries_keep_the_original_reference_context() {
    let host = Child("prefix #first@second and x@literal");
    let start = host.0.find("@literal").unwrap();
    let quote = format!("!{}", cite("quote@1", host.0, start..host.0.len()).unwrap());
    assert_eq!(render(&quote, &host).html, "<p>@literal</p>\n");
    let host = Child("text     [[secretref@3]]");
    let quote = format!("!{}", cite("quote@1", host.0, 5..host.0.len()).unwrap());
    let text = expand(&quote, &host, Default::default());
    assert_eq!(text.text, "    …");
    assert!(!render(&quote, &host).html.contains("secretref"));
}

#[test]
fn granted_metadata_and_nested_links_survive_both_checks() {
    let source = "---\ntitle: See [[child]]\nsummary: Via [[child]]\n---\nBody";
    let host = Access(Cell::new(0), usize::MAX);
    let page = render(source, &host);
    assert_eq!(page.title.as_deref(), Some("See [[child]]"));
    assert_eq!(page.summary.as_deref(), Some("Via [[child]]"));
    assert_eq!(host.0.get(), 4);
    assert_eq!(expand(source, &host, Default::default()).text, source);
    let out = reader_map(&[("root", source)], usize::MAX, &host);
    assert!(out.text.contains("See [[child]]"));
    assert_eq!(host.0.get(), 12);
    let body = "Read [[child]] next";
    let quote = format!("!{}", cite("quote@1", body, 8..10).unwrap());
    let host = Child(body);
    assert_eq!(expand(&quote, &host, Default::default()).text, "[[child]]");
    assert!(render(&quote, &host).html.contains("data-target=\"child\""));
}

#[test]
fn alias_revocation_is_order_independent_and_local_to_its_source() {
    struct Changing(Cell<bool>);
    impl Resolver for Changing {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            if r.address == "alias" && self.0.replace(true) {
                return Resolution::Missing;
            }
            let address = if r.address == "other" {
                "other"
            } else {
                "base"
            };
            Resolution::Found {
                address: address.into(),
                text: address.into(),
                hash: hash_content(address),
            }
        }
    }
    for pair in ["![[alias]] ![[base]]", "![[base]] ![[alias]]"] {
        let source = format!("{pair} ![[other]]");
        let out = expand(&source, &Changing(Cell::new(false)), Default::default());
        assert_eq!(out.text, "… … other");
        assert!(matches!(out.sources.as_slice(), [s] if s.address == "other"));
        let page = render(&source, &Changing(Cell::new(false)));
        assert!(page.html.contains("other"));
        assert_eq!(page.html.matches('…').count(), 2);
        let graph = reader_graph(&[("root", &source)], &Changing(Cell::new(false)));
        assert!(matches!(graph.edges.as_slice(), [e] if e.to == "other"));
    }
}

#[test]
fn citation_revocation_covers_the_plain_copy_in_either_order() {
    struct Versions {
        deny: bool,
        checked: Cell<usize>,
    }
    impl Resolver for Versions {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            Resolution::Found {
                address: r.address.into(),
                text: "blue".into(),
                hash: hash_content("blue"),
            }
        }

        fn resolve_citation(&self, r: &Reference<'_>) -> Option<CitationTarget> {
            self.checked.set(self.checked.get() + 1);
            if self.deny && self.checked.get() == 2 {
                return None;
            }
            Some(CitationTarget {
                address: "doc".into(),
                revision: r.revision?.into(),
                text: "blue".into(),
                state: RevisionState::Current,
            })
        }

        fn resolve_digest(&self, r: &Reference<'_>) -> Option<DigestTarget> {
            let target = self.resolve_citation(r)?;
            Some(if r.target == "part" {
                DigestTarget::Section {
                    address: target.address,
                    id: "part".into(),
                    title: None,
                    text: target.text,
                    state: target.state,
                }
            } else {
                DigestTarget::Document(target)
            })
        }
    }
    let section_pin = hash_content(r#"{"id":"part","text":"blue"}"#);
    for citation in [
        cite("doc@3", "blue", 0..4).unwrap(),
        format!("[[ref:alias@{}]]", hash_content("blue")),
        format!("[[ref:part@{section_pin}]]"),
    ] {
        for pair in [
            format!("!{citation} ![[doc]]"),
            format!("![[doc]] !{citation}"),
        ] {
            let input = format!("{pair} ![[other]]");
            for deny in [false, true] {
                let host = || Versions {
                    deny,
                    checked: Cell::new(0),
                };
                let resolver = host();
                let text = expand(&input, &resolver, Default::default());
                assert_eq!(resolver.checked.get(), 2);
                let page = render(&input, &host());
                let roots = [("root", input.as_str())];
                let graph = reader_graph(&roots, &host());
                let summary = reader_map(&roots, usize::MAX, &host());
                if deny {
                    assert_eq!(text.text, "… … blue");
                    assert!(matches!(text.sources.as_slice(), [s] if s.address == "other"));
                    assert_eq!(page.html.matches('…').count(), 2);
                    assert!(matches!(graph.edges.as_slice(), [e] if e.to == "other"));
                    assert_eq!(summary.text, map(&[("root", "… … ![[other]]")], usize::MAX));
                } else {
                    assert_eq!(text.text, "blue blue blue");
                    assert!(matches!(text.sources.as_slice(), [doc, other]
                        if doc.address == "doc" && other.address == "other"));
                    assert_eq!(page.html.matches("blue").count(), 3);
                    assert_eq!(graph.edges.len(), 3);
                    assert_eq!(summary.text, map(&roots, usize::MAX));
                }
            }
        }
    }
}
