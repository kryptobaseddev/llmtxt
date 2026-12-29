use super::*;

#[test]
fn section_id_only_on_its_opening_heading() {
    let result = render_html(
        "## A\n\nB\n---\n\n  ## B\n\n> ## B\n\n## A",
        RenderOptions {
            include_toc: true,
            ..Default::default()
        },
    );
    assert_safe(&result.html);
    assert_eq!(
        result
            .toc
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        [
            "lmd-h-a",
            "lmd-h2-b",
            "lmd-h2-b~2",
            "lmd-h2-b~3",
            "lmd-h-a~2"
        ]
    );
    for entry in result.toc {
        assert!(result.html.contains(&format!("<h2 id=\"{}\">", entry.id)));
    }
}

#[test]
fn repeated_block_ids_get_suffixes_and_diagnostics() {
    let source = "First ^name\n\nSecond ^name\n\n- Last ^name\n\n[go](#^name)";
    let result = render_html(source, RenderOptions::default());
    assert_safe(&result.html);
    for id in ["name", "name~2", "name~3"] {
        assert!(result.html.contains(&format!("id=\"lmd-b-{id}\"")));
    }
    assert!(result.html.contains("href=\"#lmd-b-name\""));
    assert_eq!(result.diagnostics.len(), 2);
    for (d, line) in result.diagnostics.iter().zip([3, 5]) {
        assert_eq!(d.code, DiagnosticCode::DuplicateBlockId);
        assert_eq!(d.line, line);
        assert_eq!(&source[d.span.clone()], "^name");
    }
}

#[test]
fn repeated_footnote_definitions_do_not_collide() {
    let result = html("See [^x] and [^x~2].\n\n[^x]: one\n\n[^x]: two\n\n[^x~2]: three");
    assert_safe(&result);
    assert!(result.contains("href=\"#lmd-fn-x\""));
    assert!(result.contains("id=\"lmd-fn-x~2\""));
}

#[test]
fn missing_resolutions_have_a_shared_limit() {
    use std::cell::Cell;
    struct Absent(Cell<usize>);
    impl Resolver for Absent {
        fn resolve(&self, _: &Reference<'_>) -> Resolution {
            self.0.set(self.0.get() + 1);
            Resolution::Missing
        }
    }
    let resolver = Absent(Cell::new(0));
    let mut source = String::new();
    for n in 0..400 {
        source.push_str(&format!("[[doc{n}]] @user{n} #tag{n} "));
    }
    source.push_str("[[doc0|cached]] ![[beyond]]");
    let result = render_html(
        &source,
        RenderOptions {
            resolver: Some(&resolver),
            ..Default::default()
        },
    );
    // A missing root cannot donate its delivery slot to a later root.
    assert_eq!(resolver.0.get(), 512);
    assert_eq!(result.diagnostics.len(), 512 + 1);
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::ResolutionLimit)
            .count(),
        1
    );
    assert_eq!(result.html.matches('…').count(), 512);
    assert_eq!(result.html.matches("⟨incomplete⟩").count(), 690);
    assert_eq!(result.incomplete, Some(DiagnosticCode::ResolutionLimit));
    assert!(!result.html.contains("data-"));
    assert!(!result.html.contains("cached"));
}

#[test]
fn embedded_paths_reject_dot_segments_before_encoding() {
    for address in [
        "../../x",
        "topic/./item",
        "topic/..",
        "../x",
        "topic%2F..%2fx",
        "a/%2e%2E/b",
        "%2e%2E%2fchild",
        r"a\..\b",
        "a%5C..%5cb",
    ] {
        let result = render_html(
            &format!("![[{address}]]"),
            RenderOptions {
                embed_url_template: Some("/fragments/{ref}"),
                ..Default::default()
            },
        );
        assert_safe(&result.html);
        assert!(!result.html.contains("hx-"), "{address}");
        assert_eq!(result.diagnostics[0].code, DiagnosticCode::UnsafeUrl);
    }
    let result = render_html(
        "![[dir/..notes/a.b]]",
        RenderOptions {
            embed_url_template: Some("/fragments/{ref}"),
            ..Default::default()
        },
    );
    assert_safe(&result.html);
    assert!(
        result
            .html
            .contains("hx-get=\"/fragments/dir%2F..notes%2Fa.b\"")
    );
}
