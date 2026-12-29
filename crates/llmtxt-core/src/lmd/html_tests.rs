use super::*;

fn html(source: &str) -> String {
    render_html(source, RenderOptions::default()).html
}

#[test]
fn reference_markup() {
    for (source, expected) in [
        (
            "[[slug]]",
            r#"<a class="lmd-ref" data-kind="link" data-scheme="" data-target="slug">slug</a>"#,
        ),
        (
            "[[team/doc|A & B]]",
            r#"<a class="lmd-ref" data-kind="link" data-scheme="" data-target="team/doc">A &amp; B</a>"#,
        ),
        (
            "[[memory:3#Plan]]",
            r#"<a class="lmd-ref" data-kind="link" data-scheme="memory" data-target="3" data-fragment="Plan">memory:3#Plan</a>"#,
        ),
        (
            "[[project:space/key@3#^id|Notes]]",
            r#"<a class="lmd-ref" data-kind="link" data-scheme="project" data-target="space/key" data-revision="3" data-fragment="^id">Notes</a>"#,
        ),
        (
            "supersedes:: [[old]]",
            r#"<a class="lmd-ref" data-kind="relation" data-scheme="" data-target="old" data-relation="supersedes">supersedes:: old</a>"#,
        ),
        (
            "@Ada",
            r#"<a class="lmd-mention" data-kind="mention" data-scheme="" data-target="Ada">@Ada</a>"#,
        ),
        (
            "#東京",
            r#"<a class="lmd-tag" data-kind="tag" data-scheme="" data-target="東京">#東京</a>"#,
        ),
    ] {
        assert_eq!(html(source), format!("<p>{expected}</p>\n"), "{source}");
    }
    assert_eq!(
        html("![[doc]]"),
        r#"<section class="lmd-embed" data-ref="doc">doc</section>"#
    );
    assert_eq!(
        html("[@Ada](page) ![#name](pic) `[[literal]]`"),
        "<p><a href=\"page\">@Ada</a> <img src=\"pic\" alt=\"#name\" /> <code>[[literal]]</code></p>\n"
    );
}

#[test]
fn embed_template_encodes_the_address_and_validates_the_result() {
    let render = |template| {
        render_html(
            "![[team/doc#A B|summary]]",
            RenderOptions {
                embed_url_template: Some(template),
                ..Default::default()
            },
        )
    };
    assert_eq!(
        render("/load?ref={ref}&v=1").html,
        r#"<section class="lmd-embed" data-ref="team/doc#A B" data-view="summary" hx-get="/load?ref=team%2Fdoc%23A%20B&amp;v=1" hx-trigger="revealed" hx-swap="outerHTML">team/doc#A B</section>"#
    );
    for template in [
        "jAvAsCrIpT:{ref}",
        "javascript&#58;{ref}",
        "java\tscript:{ref}",
    ] {
        let rendered = render(template);
        assert!(!rendered.html.contains("hx-"));
        assert_eq!(rendered.diagnostics[0].code, DiagnosticCode::UnsafeUrl);
    }
}

#[test]
fn nested_components_and_opaque_pages() {
    let doc = ":::note {title='A \"quote\" & B' hx-get=evil onload=evil style=evil}\n::::child\n**ok**\n::::\n:::\n";
    assert_eq!(
        html(doc),
        concat!(
            "<div class=\"lmd-block\" data-block=\"note\" data-title=\"A &quot;quote&quot; &amp; B\">",
            "<div class=\"lmd-block\" data-block=\"child\">\n<p><strong>ok</strong></p>\n</div>\n</div>\n"
        )
    );
    assert_eq!(
        html("<CleoQuery q=\"A & B\" />"),
        "<div class=\"lmd-block\" data-block=\"CleoQuery\" data-q=\"A &amp; B\"></div>\n"
    );
    assert_eq!(
        html("```cleo-html\n<script>[[x]]</script>\n```"),
        "<pre class=\"lmd-page\" data-block=\"cleo-html\">&lt;script&gt;[[x]]&lt;/script&gt;\n</pre>\n"
    );
}

#[test]
fn frontmatter_toc_and_block_anchors() {
    let header = "---\ntitle: Private title\ndescription: 'Short'\n---\n";
    let source = format!("{header}# Main\n## Déjà vu\nHere ^intro\n\n## Déjà vu\n");
    let rendered = render_html(
        &source,
        RenderOptions {
            include_toc: true,
            ..Default::default()
        },
    );
    assert_eq!(rendered.frontmatter, Some(0..header.len()));
    assert_eq!(rendered.title.as_deref(), Some("Private title"));
    assert_eq!(rendered.summary.as_deref(), Some("Short"));
    assert!(!rendered.html.contains("Private"));
    assert!(rendered.html.contains("<p id=\"intro\">Here</p>"));
    assert!(!rendered.html.contains("^intro"));
    let toc: Vec<_> = rendered
        .toc
        .iter()
        .map(|h| (h.level, h.title.as_str(), h.id.as_str()))
        .collect();
    assert_eq!(
        toc,
        [
            (1, "Main", "h1-main"),
            (2, "Déjà vu", "h-déjà-vu"),
            (2, "Déjà vu", "h-déjà-vu~2")
        ]
    );
    for (level, _, id) in toc {
        assert!(rendered.html.contains(&format!("<h{level} id=\"{id}\">")));
    }
    assert!(
        render_html(&source, RenderOptions::default())
            .toc
            .is_empty()
    );
}

#[test]
fn markdown_tables_tasks_code_and_footnotes() {
    assert_eq!(
        html("| Head | B |\n| :---: | ---: |\n| a | ~~old~~ |"),
        concat!(
            "<table><thead><tr><th>Head</th><th>B</th></tr></thead><tbody>\n",
            "<tr><td>a</td><td><del>old</del></td></tr>\n</tbody></table>\n"
        )
    );
    assert_eq!(
        html("- [x] done\n- [ ] open"),
        concat!(
            "<ul>\n<li><input disabled=\"\" type=\"checkbox\" checked=\"\"/>\ndone</li>\n",
            "<li><input disabled=\"\" type=\"checkbox\"/>\nopen</li>\n</ul>\n"
        )
    );
    assert_eq!(
        html("```rust\nlet x = a < b;\n```"),
        "<pre><code class=\"language-rust\">let x = a &lt; b;\n</code></pre>\n"
    );
    assert!(
        html("Text[^1]\n\n[^1]: Note\n")
            .contains("<sup class=\"footnote-reference\"><a href=\"#1\">1</a></sup>")
    );
}

#[test]
fn resolver_marks_links_and_inlines_only_authorized_body() {
    struct Docs;
    impl Resolver for Docs {
        fn resolve(&self, r: &Reference<'_>) -> Resolution {
            if r.address == "child" {
                Resolution::Found {
                    text: "---\nsecret: hidden\n---\n**Child**\n\n<script>bad()</script>\n".into(),
                    address: "child".into(),
                    hash: "hash".into(),
                }
            } else {
                Resolution::Missing
            }
        }
    }
    let rendered = render_html(
        "[[child]] [[denied]]\n\n![[child]]\n\n![[absent]]",
        RenderOptions {
            resolver: Some(&Docs),
            ..Default::default()
        },
    );
    assert!(rendered.html.contains("class=\"lmd-ref\""));
    assert!(rendered.html.contains("class=\"lmd-ref lmd-missing\""));
    assert!(rendered.html.contains("class=\"lmd-embed lmd-missing\""));
    assert!(rendered.html.contains("<strong>Child</strong>"));
    assert!(rendered.html.contains("&lt;script&gt;bad()&lt;/script&gt;"));
    assert!(!rendered.html.contains("hidden"));
    assert_eq!(
        rendered
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::Missing)
            .count(),
        2
    );
}

#[test]
fn relative_and_absolute_links_and_images() {
    let rendered = render_html(
        "[ab](../ab) ![pic](x.png) [here](#section) <a@example.org> [web](https://example.org/) [old](http://example.org/)",
        RenderOptions {
            base_url: Some("https://host/docs/guide"),
            ..Default::default()
        },
    );
    assert!(rendered.diagnostics.is_empty());
    for value in [
        "href=\"https://host/ab\"",
        "src=\"https://host/docs/x.png\"",
        "href=\"#section\"",
        "href=\"mailto:a@example.org\"",
        "href=\"https://example.org/\"",
        "href=\"http://example.org/\"",
    ] {
        assert!(
            rendered.html.contains(value),
            "missing {value} in {}",
            rendered.html
        );
    }
    assert_eq!(html("[local](doc)"), "<p><a href=\"doc\">local</a></p>\n");
}

#[test]
fn bad_destinations_leave_text_and_report_each_location() {
    for destination in [
        "JaVaScRiPt:alert(1)",
        "vbscript:evil",
        "data:image/png,abc",
        "file:///etc/passwd",
        "ftp://example.org",
        "//example.org/path",
        "j&#x61;vascript:alert(1)",
        "javascript&colon;alert(1)",
        "javascript&#58;evil",
        "java&#9;script:evil",
        "java&#10;script:evil",
        "java%73cript%3Aevil",
    ] {
        let source = format!("first\n\n[text]({destination}) ![alt]({destination})");
        let rendered = render_html(&source, RenderOptions::default());
        assert_eq!(
            rendered.html, "<p>first</p>\n<p>text alt</p>\n",
            "{destination}"
        );
        assert_eq!(rendered.diagnostics.len(), 2, "{destination}");
        for d in rendered.diagnostics {
            assert_eq!((d.code, d.line), (DiagnosticCode::UnsafeUrl, 3));
            assert!(source[d.span].contains(destination));
        }
    }
}

#[test]
fn raw_tags_are_text_and_values_cannot_create_attributes() {
    assert_eq!(html("<div>Hi</div>\n"), "&lt;div&gt;Hi&lt;/div&gt;\n");
    assert_eq!(
        html("text <b>hello</b>"),
        "<p>text &lt;b&gt;hello&lt;/b&gt;</p>\n"
    );
    let rendered = html("[[x\" onclick=\"evil|text & more]]");
    assert!(rendered.contains("data-target=\"x&quot; onclick=&quot;evil\""));
    assert_safe(&rendered);
    assert_safe(&html("![\" onerror=\"evil](ok \"&quot; style=&quot;bad\")"));
}

// Check actual tags and quoted attributes. Escaped source examples can safely
// include text like "onerror=" or "javascript:".
fn assert_safe(output: &str) {
    for start in output.split('<').skip(1) {
        let (tag, _) = start.split_once('>').expect("unterminated tag");
        let tag = tag.trim_matches('/').trim();
        let (name, mut attrs) = tag.split_once(' ').unwrap_or((tag, ""));
        assert!(
            matches!(
                name,
                "p" | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "strong"
                    | "em"
                    | "del"
                    | "pre"
                    | "code"
                    | "br"
                    | "hr"
                    | "table"
                    | "thead"
                    | "tbody"
                    | "tr"
                    | "th"
                    | "td"
                    | "ul"
                    | "ol"
                    | "li"
                    | "input"
                    | "div"
                    | "section"
                    | "blockquote"
                    | "span"
                    | "a"
                    | "img"
                    | "sup"
            ),
            "unexpected tag in {output}"
        );
        while !attrs.is_empty() {
            let (key, tail) = attrs.split_once("=\"").expect("unquoted attribute");
            let (value, rest) = tail.split_once('"').expect("missing quote");
            assert!(
                matches!(
                    key,
                    "id" | "class"
                        | "title"
                        | "href"
                        | "alt"
                        | "src"
                        | "start"
                        | "disabled"
                        | "checked"
                        | "type"
                        | "hx-get"
                        | "hx-trigger"
                        | "hx-swap"
                ) || (key.starts_with("data-")
                    && !key.starts_with("data-hx-")
                    && !key.contains(char::is_whitespace)),
                "unexpected attribute {key} in {output}"
            );
            if matches!(key, "href" | "src" | "hx-get") {
                let url = value.trim().to_ascii_lowercase();
                let head = url.split(['/', '?', '#']).next().unwrap();
                assert!(
                    !url.contains(char::is_control)
                        && !url.starts_with("//")
                        && (!head.contains(':')
                            || url.starts_with("http:")
                            || url.starts_with("https:")
                            || url.starts_with("mailto:")),
                    "unsafe URL in {output}"
                );
            }
            attrs = rest.trim_start();
        }
    }
}

#[test]
fn backend_owasp_corpus() {
    // Read the source fixture at compile time so both suites exercise the same payloads.
    let backend = include_str!("../../../../apps/backend/src/__tests__/xss-sanitize.test.ts");
    let (_, array) = backend.split_once("const OWASP_PAYLOADS:").unwrap();
    let (array, _) = array.split_once("\n];").unwrap();
    let mut count = 0;
    for raw in array
        .lines()
        .filter_map(|s| s.trim().strip_prefix("payload: "))
    {
        let raw = raw.trim_end_matches(',');
        let payload = if raw.starts_with('"') {
            serde_json::from_str::<String>(raw).unwrap()
        } else {
            raw.strip_prefix('\'')
                .unwrap()
                .strip_suffix('\'')
                .unwrap()
                .replace("\\n", "\n")
                .replace("\\t", "\t")
                .replace("\\x00", "\0")
                .replace("\\'", "'")
        };
        count += 1;
        assert_safe(&html(&payload));
        assert_safe(&html(&format!("[link]({payload}) ![alt]({payload})")));
        assert_safe(&html(&format!("[[x|{payload}]]")));
        assert_safe(&html(&format!("```cleo-html\n{payload}\n```")));
    }
    assert!(count >= 51, "read only {count} backend payloads");
}

#[test]
fn mutated_documents_never_emit_active_markup() {
    let seed = "## Ω\n:::note {value='a'}\n[[a|b]] @Ada #é ![[doc]]\n[link](path) ![alt](pic)\n:::\n\n<CleoQuery q=\"a\" />\n\n```cleo-html\n<b>ok</b>\n```\n";
    for (offset, c) in seed.char_indices() {
        for replacement in [
            "",
            "\0\n",
            "\u{feff}",
            "😇",
            "'<script>1</script>",
            "\" onerror=\"x",
            "JaVaScRiPt:",
            "data:",
            "&quot;",
            "```",
            "]]",
            "<!--",
            "\r\n:::",
        ] {
            let mut s = seed.to_owned();
            s.replace_range(offset..offset + c.len_utf8(), replacement);
            let rendered = render_html(
                &s,
                RenderOptions {
                    embed_url_template: Some("/fragments/{ref}"),
                    include_toc: true,
                    ..Default::default()
                },
            );
            assert_safe(&rendered.html);
        }
    }
}
