//! Public examples, independent of the optional acceptance fixture.
use llmtxt_core::{hash_content, lmd::*};
use std::cell::Cell;

struct Once(Cell<usize>);

impl Resolver for Once {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution {
        let calls = self.0.get();
        self.0.set(calls + 1);
        if calls == 0 {
            Resolution::Found {
                address: reference.address.into(),
                text: "blue".into(),
                hash: hash_content("blue"),
            }
        } else {
            Resolution::Missing
        }
    }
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
    let host = Once(Cell::new(0));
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
    assert_eq!(host.0.get(), 2);
    assert_eq!(denied.diagnostics[0].code, DiagnosticCode::Missing);
    assert!(!denied.html.contains("blue"));
    assert!(!denied.html.contains(&hash_content("blue")));
}

#[test]
fn duplicate_project_embeds_record_each_text_expansion() {
    let host = Once(Cell::new(0));
    let result = expand("![[palette@2]] ![[palette@2]]", &host, Default::default());
    assert_eq!(host.0.get(), 2);
    assert_eq!(result.sources.len(), 1);
    assert_eq!(result.sources[0].address, "palette@2");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::Missing);
    assert_eq!(result.text.matches("blue").count(), 1);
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
