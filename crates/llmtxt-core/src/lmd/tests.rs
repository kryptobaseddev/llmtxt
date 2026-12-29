use super::*;
use crate::hash_content;
use serde::Deserialize;

#[test]
fn frontmatter_only_at_start_and_preserves_bom() {
    let source = "\u{feff}---\r\ntitle: [[private]]\r\n---\r\n[[public]]\r\n";
    let doc = scan(source);
    assert_eq!(
        &source[doc.frontmatter.unwrap()],
        "---\r\ntitle: [[private]]\r\n---\r\n"
    );
    assert_eq!(doc.references.len(), 1);
    assert_eq!(doc.references[0].line, 4);
    assert_eq!(&source[doc.references[0].span.clone()], "[[public]]");
    assert!(scan("\n---\n[[a]]\n---\n").frontmatter.is_none());
    assert_eq!(scan("---\n[[a]]").references.len(), 1);
}

#[test]
fn cleo_wikilink_grammar_and_byte_offsets() {
    let source = "🍎 [[ slug ]] [[a b#Heading]] [[x|label|more]] [[r#h|l]] [[x#|]]\n[[#no]] [[ | ]] [[bad\nlink]] [[bad]more]]";
    let doc = scan(source);
    let refs = &doc.references;
    assert_eq!(
        refs.iter().map(|r| r.address).collect::<Vec<_>>(),
        ["slug", "a b", "x", "r", "x"]
    );
    assert_eq!(refs[0].kind, ReferenceKind::Link);
    assert_eq!(&source[refs[0].span.clone()], "[[ slug ]]");
    assert_eq!(refs[0].span.start, 5);
    assert_eq!(refs[1].fragment, Some("Heading"));
    assert_eq!(refs[2].label, Some("label|more"));
    assert_eq!((refs[3].fragment, refs[3].label), (Some("h"), Some("l")));
    assert_eq!((refs[4].fragment, refs[4].label), (Some(""), Some("")));
    assert_eq!(scan("[[#bad [[good]]").references[0].target, "good");
}

#[test]
fn schemes_are_host_defined() {
    let doc = scan("[[task:T123]] [[project:space/key@3]] [[sym:Name]] [[page:x]] [[custom:ref]]");
    assert_eq!(
        doc.references
            .iter()
            .map(|r| (r.scheme.unwrap(), r.target))
            .collect::<Vec<_>>(),
        [
            ("task", "T123"),
            ("project", "space/key"),
            ("sym", "Name"),
            ("page", "x"),
            ("custom", "ref")
        ]
    );
}

#[test]
fn pins_are_separate_from_fragments_and_labels() {
    let doc = scan("[[ref@a58e1a#^note|label]]");
    let r = &doc.references[0];
    assert_eq!(
        (r.address, r.target, r.revision),
        ("ref@a58e1a", "ref", Some("a58e1a"))
    );
    assert_eq!((r.fragment, r.label), (Some("^note"), Some("label")));
}

#[test]
fn embeds_use_views_instead_of_labels() {
    let source = "α ![[ref]] ![[project:space/key@3#Intro|outline]]";
    let doc = scan(source);
    assert_eq!(doc.references[0].view, None);
    let r = &doc.references[1];
    assert_eq!(r.kind, ReferenceKind::Embed);
    assert_eq!(r.view, Some("outline"));
    assert_eq!(r.label, None);
    assert_eq!(
        &source[r.span.clone()],
        "![[project:space/key@3#Intro|outline]]"
    );
}

#[test]
fn relation_only_at_line_start() {
    let source = "supersedes:: [[adr-12]] [[link]]\ntext related:: [[other]]\n related:: [[third]]";
    let doc = scan(source);
    let r = &doc.references[0];
    assert_eq!(r.kind, ReferenceKind::Relation);
    assert_eq!(r.relation, Some("supersedes"));
    assert_eq!(&source[r.span.clone()], "supersedes:: [[adr-12]]");
    assert!(
        doc.references[1..]
            .iter()
            .all(|r| r.kind == ReferenceKind::Link)
    );
}

#[test]
fn block_ids_address_multiline_blocks() {
    let source = "line one\nline two ^foo-3  \n\n[[doc#^foo-3]]\n\nnot ^middle\nof block\n\nx^y\n";
    let doc = scan(source);
    assert_eq!(doc.block_ids.len(), 1);
    let block = &doc.block_ids[0];
    assert_eq!(block.id, "foo-3");
    assert_eq!(&source[block.span.clone()], "^foo-3");
    assert_eq!(&source[block.block.clone()], "line one\nline two");
    assert_eq!(doc.references[0].fragment, Some("^foo-3"));
}

#[test]
fn nested_components_keep_attributes_and_body_spans() {
    let source =
        ":::panel {#main .red .wide color=red title=\"two words\"}\n::::note\n[[a]]\n::::\n:::\n";
    let doc = scan(source);
    assert_eq!(doc.components.len(), 2);
    let outer = &doc.components[0];
    assert_eq!(outer.name, "panel");
    assert_eq!(outer.attributes["id"], "main");
    assert_eq!(outer.attributes["class"], "red wide");
    assert_eq!(outer.attributes["color"], "red");
    assert_eq!(outer.attributes["title"], "two words");
    assert_eq!(outer.span, 0..source.len());
    let inner = &doc.components[1];
    assert_eq!(inner.parent, Some(0));
    assert_eq!(inner.span, outer.body);
    assert_eq!(&source[inner.body.clone()], "[[a]]\n");
    assert_eq!(doc.references[0].line, 3);
}

#[test]
fn component_fences_bound_paragraphs_and_blocks() {
    let text = ":::panel\n::::note\nanswer ^key\n::::\n:::\n";
    let doc = scan(text);
    assert_eq!(text[doc.first_paragraph.unwrap()].trim(), "answer ^key");
    assert_eq!(read(&[("d", text)], "d#^key"), Some("answer"));
}

#[test]
fn code_comments_and_metadata_are_opaque() {
    let source = "---\nx: [[hidden]]\n---\n\
        `` ` [[code]] ` `` [[a]] `more\n[[multiline]]`\n\n\
        <!-- [[x]]\n```\n![[y]]\n--> [[b]]\n\
        ````rust\n[[example]]\n```\n[[still-code]]\n````\n\
        ~~~\n## Literal\n:::test\n[[fenced]]\n~~~\n\
        > ```\n> [[quote]]\n> ```\n\n\
        `<!--` [[c]] <!-- [[d]] --> [[e]] <!-- [[unclosed]]";
    let doc = scan(source);
    assert_eq!(
        doc.references.iter().map(|r| r.target).collect::<Vec<_>>(),
        ["a", "c", "e"]
    );
    assert!(doc.headings.is_empty());
    assert!(doc.components.is_empty());
    assert_eq!(&*doc.sections[1].id, "h-literal");
}

#[test]
fn headings_include_levels_and_containing_cleo_id() {
    let text = "# Main\r\n## Ch. 1\r\n### Nested ###\r\nunderlined\n---\n";
    let doc = scan(text);
    assert_eq!(
        doc.headings
            .iter()
            .map(|h| (h.level, h.title, h.section_id.as_ref(), h.line))
            .collect::<Vec<_>>(),
        [
            (1, "Main", "s0", 1),
            (2, "Ch. 1", "h-ch-1", 2),
            (3, "Nested", "h-ch-1", 3),
            (2, "underlined", "h-ch-1", 4)
        ]
    );
    assert_eq!(&text[doc.headings[1].span.clone()], "## Ch. 1");
}

#[test]
fn section_ids_and_lossless_partition_match_cleo() {
    // Generated with sectionIds(splitDocIntoSections(source)) from cleocode
    // 26899b81eb, packages/core/src/docs/section-merge.ts.
    #[derive(Deserialize)]
    struct Fixture {
        source: String,
        ids: Vec<String>,
    }
    let cases: Vec<Fixture> = serde_json::from_str(include_str!("section_ids.json")).unwrap();
    for Fixture { source, ids } in cases {
        let doc = scan(&source);
        assert_eq!(
            doc.sections
                .iter()
                .map(|s| s.id.as_ref())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            doc.sections
                .iter()
                .map(|s| &source[s.span.clone()])
                .collect::<String>(),
            source
        );
    }
}

#[test]
fn lint_reports_exact_hidden_bytes_including_literals() {
    let text = "\u{feff}é\u{200b}\n`\u{202e}\u{2069}`\u{feff}";
    let diagnostics = lint(text);
    use DiagnosticCode::*;
    assert_eq!(
        diagnostics
            .iter()
            .map(|d| (d.code, d.line, &text[d.span.clone()]))
            .collect::<Vec<_>>(),
        [
            (ZeroWidth, 1, "\u{200b}"),
            (BidiControl, 2, "\u{202e}"),
            (BidiControl, 2, "\u{2069}"),
            (UnexpectedBom, 2, "\u{feff}")
        ]
    );
}

struct Docs<'a>(&'a [(&'a str, &'a str)]);

impl Resolver for Docs<'_> {
    fn resolve(&self, reference: &Reference<'_>) -> Resolution {
        let address = if reference.address == "alias" {
            "a"
        } else {
            reference.address
        };
        match self.0.iter().find(|(key, _)| *key == address) {
            Some((_, text)) => Resolution::Found {
                address: address.to_string(),
                text: text.to_string(),
                hash: hash_content(text),
            },
            None => Resolution::Missing,
        }
    }
}

#[test]
fn full_outline_summary_and_card() {
    let book = "---\ntitle: \"Book\"\ndescription: fallback\nsummary: 'It''s short'\n---\n# One\n\nHello\n\n## Two\nTail";
    let docs = Docs(&[
        ("book", book),
        ("intro", "---\ndescription: Intro\n---\n# Title\nMore"),
        ("bare", "# Title\n\nFirst\nparagraph\n\nSecond"),
    ]);
    let result = expand(
        "[[book]] ![[book]] / ![[book|outline]] / ![[book|summary]] / ![[book|card]] / ![[intro|summary]] / ![[bare|summary]]",
        &docs,
        ExpandOptions::default(),
    );
    assert_eq!(
        result.text,
        format!(
            "[[book]] {book} / # One\n## Two / It's short / Book (book, {} bytes) / Intro / First\nparagraph",
            book.len()
        )
    );
    assert!(result.diagnostics.is_empty());
    assert_eq!(result.sources.len(), 6);
    assert_eq!(result.sources[0].hash, hash_content(book));
    assert_eq!(result.sources[1].hash, hash_content("# One\n## Two"));
    let options = ExpandOptions {
        default_view: View::Summary,
        ..Default::default()
    };
    assert_eq!(
        expand("![[bare]] ![[bare|full]]", &docs, options).text,
        "First\nparagraph # Title\n\nFirst\nparagraph\n\nSecond"
    );
}

#[test]
fn pinned_fragments_and_map_addresses_expand_exactly() {
    let source = "Top\r\n## Part ツ\r\nline ![[b]] ^id\r\n### Child\r\nend\r\n## Part ツ\r\nagain";
    let docs = Docs(&[("project:space/k@3", source), ("b", "ok")]);
    let result = expand(
        "![[project:space/k@3#part-ツ]]|![[project:space/k@3#^id]]|![[project:space/k@3#h-part-ツ~2]]|![[project:space/k@3#s0]]",
        &docs,
        ExpandOptions::default(),
    );
    assert_eq!(
        result.text,
        "## Part ツ\r\nline ok ^id\r\n### Child\r\nend\r\n|line ok|## Part ツ\r\nagain|Top\r\n"
    );
    assert!(result.diagnostics.is_empty());
}

#[test]
fn missing_and_refused_targets_only_leave_editor_spans() {
    let source = "α ![[no]] [[visible]]\n![[a#unknown]] ![[a|future]]";
    let result = expand(source, &Docs(&[("a", "known")]), ExpandOptions::default());
    assert_eq!(result.text, "α … …\n… …");
    assert_eq!(
        result
            .diagnostics
            .iter()
            .map(|d| (d.code, &source[d.span.clone()]))
            .collect::<Vec<_>>(),
        [
            (DiagnosticCode::Missing, "![[no]]"),
            (DiagnosticCode::Missing, "[[visible]]"),
            (DiagnosticCode::Missing, "![[a#unknown]]"),
            (DiagnosticCode::UnknownView, "![[a|future]]")
        ]
    );
    assert!(result.sources.is_empty());
}

#[test]
fn cycles_use_canonical_address_and_only_active_ancestors() {
    let docs = Docs(&[("a", "A ![[b]]"), ("b", "B ![[alias]]")]);
    let result = expand("![[a]]|![[a]]", &docs, ExpandOptions::default());
    assert_eq!(result.text, "A B …|A B …");
    assert_eq!(result.diagnostics.len(), 2);
    assert!(
        result
            .diagnostics
            .iter()
            .all(|d| d.code == DiagnosticCode::Cycle && d.address.as_deref() == Some("b"))
    );
    assert!(matches!(result.sources.as_slice(), [a, b] if a.address == "a" && b.address == "b"));
    assert_eq!(result.sources[0].hash, hash_content("A B …"));
    assert_eq!(result.sources[1].hash, hash_content("B …"));
}

#[test]
fn depth_default_three_and_zero_are_enforced() {
    let docs = Docs(&[
        ("a", "a![[b]]"),
        ("b", "b![[c]]"),
        ("c", "c![[d]]"),
        ("d", "d"),
    ]);
    let result = expand("![[a]]", &docs, ExpandOptions::default());
    assert_eq!(result.text, "abc⟨incomplete⟩");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::DepthLimit);
    let disabled = ExpandOptions {
        max_depth: 0,
        ..Default::default()
    };
    let result = expand("![[a]]", &docs, disabled);
    assert_eq!(result.text, "⟨incomplete⟩");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::DepthLimit);
}

#[test]
fn byte_budget_counts_utf8_and_cumulative_nested_work() {
    let docs = Docs(&[("a", "🍎🍎"), ("b", "![[a]]")]);
    let options = ExpandOptions {
        max_bytes: 8,
        ..Default::default()
    };
    assert_eq!(expand("![[a]]", &docs, options).text, "🍎🍎");
    let result = expand("x![[a]]", &docs, options);
    assert_eq!(result.text, "x⟨incomplete⟩");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::ByteLimit);
    let result = expand("![[b]]", &docs, options);
    assert_eq!(result.text, "⟨incomplete⟩");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::ByteLimit);
    let options = ExpandOptions {
        max_bytes: 14,
        ..options
    };
    let result = expand("![[a]]![[a]]", &docs, options);
    assert_eq!(result.text, "🍎🍎⟨incomplete⟩");
    assert_eq!(result.diagnostics.len(), 1);
}

#[test]
fn graph_preserves_occurrences_and_finds_dangling_fragments() {
    let input =
        "supersedes:: [[b#Part]]\n![[b#^note]] [[task:X@3]] [[b#missing]] [[gone]] [[gone]]";
    let graph = graph(&[("b", "## Part\nhello ^note"), ("a", input), ("c", "[[b]]")]);
    assert_eq!(graph.edges.len(), 7);
    let edge = &graph.edges[0];
    assert_eq!(
        (edge.from, edge.to, edge.kind, edge.relation, edge.fragment),
        (
            "a",
            "b",
            ReferenceKind::Relation,
            Some("supersedes"),
            Some("Part")
        )
    );
    assert_eq!(graph.edges[1].kind, ReferenceKind::Embed);
    assert_eq!(
        graph.backlinks["b"].iter().copied().collect::<Vec<_>>(),
        ["a", "c"]
    );
    assert_eq!(graph.dangling, ["b#missing", "gone", "task:X@3"]);
}

#[test]
fn map_is_order_independent_and_budgeted_by_bytes() {
    let mut docs = [
        ("b", "# Beta\n## Heading\n[[a]]"),
        ("a", "# α\n[[b#heading]] [[b]]"),
    ];
    let full = map(&docs, usize::MAX);
    docs.reverse();
    assert_eq!(full, map(&docs, usize::MAX));
    let rows: Vec<_> = full.lines().collect();
    assert_eq!(rows.len(), 5);
    for row in &rows {
        let fields: Vec<_> = row.split('\t').collect();
        let bytes = read(&docs, fields[0]).unwrap();
        assert_eq!(fields[2], format!("{} B", bytes.len()));
        assert_eq!(fields[3], &hash_content(bytes)[..8]);
    }
    assert!(read(&docs, "unknown").is_none());
    assert!(read(&docs, "b#unknown").is_none());
    let a = docs[0].1;
    assert_eq!(
        rows[0],
        format!("a\tα\t{} B\t{}\tin=1 out=2", a.len(), &hash_content(a)[..8])
    );
    assert!(rows[1].starts_with("b\tBeta\t") && rows[1].ends_with("in=2 out=1"));
    assert!(rows[2].starts_with("a#s0\t"));
    let section = "## Heading\n[[a]]";
    assert_eq!(
        rows[4],
        format!(
            "b#h-heading\tHeading\t{} B\t{}\tin=1 out=1",
            section.len(),
            &hash_content(section)[..8]
        )
    );
    for budget in 0..=full.len().div_ceil(4) {
        let output = map(&docs, budget);
        assert!(full.starts_with(&output));
        assert!(output.len() <= budget * 4);
        assert!(output.is_empty() || output.ends_with('\n'));
    }
}

#[test]
fn mutated_inputs_never_panic_or_lose_bytes() {
    let seed = "---\ntitle: 'é'\n---\n# 🐋\r\n## S\n:::foo {#x .y a=\"z\"}\n`a` [[b#^c]] ![[a]] ^id\n:::\n<!-- x -->\n~~~\n[[q]]\n~~~";
    let mutations = [
        "", "\n", "```", "[[", "]]", "|", "^", "!", "@", "#", "<!--", "-->", "::::", "\u{feff}",
        "🧵", "\"", "\0",
    ];
    for (i, c) in seed.char_indices() {
        for replacement in mutations {
            let mut s = seed.to_string();
            s.replace_range(i..i + c.len_utf8(), replacement);
            let doc = scan(&s);
            assert_eq!(
                doc.sections
                    .iter()
                    .map(|n| &s[n.span.clone()])
                    .collect::<String>(),
                s
            );
            for span in doc
                .references
                .iter()
                .map(|n| &n.span)
                .chain(doc.headings.iter().map(|n| &n.span))
                .chain(doc.components.iter().flat_map(|n| [&n.span, &n.body]))
                .chain(doc.block_ids.iter().flat_map(|n| [&n.span, &n.block]))
            {
                assert!(s.get(span.clone()).is_some());
            }
            let output = expand(&s, &Docs(&[]), ExpandOptions::default());
            let mut expected = s.clone();
            for r in super::scan::reader(&s).references.iter().rev() {
                expected.replace_range(r.span.clone(), "…");
            }
            assert_eq!(output.text, expected);
            let _ = lint(&s);
            let _ = graph(&[("a", &s)]);
            let _ = map(&[("a", &s)], 64);
        }
    }
}

#[test]
fn highest_configured_depth_still_stops_a_chain() {
    struct Chain;
    impl Resolver for Chain {
        fn resolve(&self, reference: &Reference<'_>) -> Resolution {
            let next = reference.target.parse::<u16>().unwrap() + 1;
            let text = format!("![[{next}]]");
            Resolution::Found {
                address: reference.address.to_owned(),
                hash: hash_content(&text),
                text,
            }
        }
    }
    let options = ExpandOptions {
        max_depth: u8::MAX,
        ..Default::default()
    };
    let result = expand("![[0]]", &Chain, options);
    assert_eq!(result.text, "⟨incomplete⟩");
    assert_eq!(result.diagnostics[0].code, DiagnosticCode::DepthLimit);
}

#[test]
fn studio_prose_matches_javascript_byte_spans() {
    // Generated with the Studio /gu expression on Node (Unicode 17),
    // converting match indices to UTF-8 with Buffer.byteLength.
    #[derive(Deserialize)]
    struct Fixture {
        source: String,
        spans: Vec<(usize, usize)>,
    }
    let cases: Vec<Fixture> = serde_json::from_str(include_str!("studio.json")).unwrap();
    for Fixture { source, spans } in cases {
        let refs = scan(&source).references;
        assert_eq!(
            refs.iter()
                .map(|r| (r.span.start, r.span.end))
                .collect::<Vec<_>>(),
            spans,
            "{source}"
        );
    }
}

#[test]
fn studio_addresses_preserve_spelling() {
    let source = "@dev #ops [[slug]] [[projectID/slug]] [[memory:ID]] [[project:space/key@rev]]";
    let refs = scan(source).references;
    assert_eq!(refs.len(), 6);
    assert_eq!(
        (refs[0].kind, refs[0].target),
        (ReferenceKind::Mention, "dev")
    );
    assert_eq!((refs[1].kind, refs[1].target), (ReferenceKind::Tag, "ops"));
    assert_eq!((refs[3].scheme, refs[3].target), (None, "projectID/slug"));
    assert_eq!((refs[4].scheme, refs[4].target), (Some("memory"), "ID"));
    assert_eq!(
        (refs[5].scheme, refs[5].target, refs[5].revision),
        (Some("project"), "space/key", Some("rev"))
    );
    assert_eq!(refs[5].address, "project:space/key@rev");
    let graph = graph(&[("doc", source)]);
    assert_eq!(graph.edges[0].to, "@dev");
    assert_eq!(graph.edges[1].to, "#ops");
}

#[test]
fn studio_skips_nonprose_and_escapes() {
    let source = r#"\@escaped \#escaped \[[escaped]] \\@yes `@code #code` @ok
[@label](#anchor "title @hidden") ![alt](https://example.org/#hidden) [ref][dest]
before <span title="@attr">#body [[inside]]</span> after #yes
<https://example.org/?q=@no>

[dest]: #destination "@secret"

<div>
@raw #raw [[ignored]] ![[skip]]
</div>

~~~
@fence #fence
~~~
<!-- @comment #comment --> @after"#;
    let refs = scan(source).references;
    assert_eq!(
        refs.iter().map(|r| r.address).collect::<Vec<_>>(),
        ["@yes", "@ok", "@label", "#yes"]
    );
}

#[test]
fn query_only_matches_a_single_exact_component_block() {
    let source = "  <CleoQuery q=\"a @mention #tag [[no]]\"  />  \n\n@visible";
    let doc = scan(source);
    assert_eq!(doc.components.len(), 1);
    let query = &doc.components[0];
    assert_eq!(query.name, "CleoQuery");
    assert_eq!(query.attributes["q"], "a @mention #tag [[no]]");
    assert!(query.body.is_empty());
    assert_eq!(doc.references.len(), 1);
    assert_eq!(doc.references[0].address, "@visible");
    for invalid in [
        "<CleoQuery q=\"\"/>",
        "<CleoQuery q=\"one\ntwo\"/>",
        "<CleoQuery q=\"one\" id=\"extra\"/>",
        "<CleoQuery  q=\"one\"/>",
        "<CleoQuery q='one'/>",
        "<cleoquery q=\"one\"/>",
        "prefix <CleoQuery q=\"one\"/>",
        "<CleoQuery q=\"one\"/> suffix",
        "<CleoQuery q=\"one\"/>\nmore",
        "`<CleoQuery q=\"one\"/>`",
        "text <!--\n\n<CleoQuery q=\"hidden\"/>\n\n-->",
    ] {
        assert!(scan(invalid).components.is_empty(), "{invalid}");
    }
    for (len, expected) in [(90, 1), (91, 0)] {
        let text = format!("<CleoQuery q=\"{}\"/>", "🍎".repeat(len));
        assert_eq!(scan(&text).components.len(), expected);
    }
}

#[test]
fn sandbox_is_a_component_with_an_opaque_exact_body() {
    let body = "<div>@private #hidden [[target]]</div>\r\n:::fake\r\n";
    let text = format!(":::outer\r\n~~~~cleo-html\r\n{body}~~~~\r\n:::\r\n@outside");
    let doc = scan(&text);
    assert_eq!(doc.components.len(), 2);
    let sandbox = &doc.components[1];
    assert_eq!(
        (sandbox.name, sandbox.parent, sandbox.line),
        ("cleo-html", Some(0), 2)
    );
    assert_eq!(&text[sandbox.body.clone()], body);
    assert_eq!(doc.references.len(), 1);
    assert_eq!(doc.references[0].address, "@outside");
    assert!(scan("```cleo-html extra\n@no\n```").components.is_empty());
    let unclosed = "```cleo-html\n@opaque";
    let span = scan(unclosed).components[0].body.clone();
    assert_eq!(&unclosed[span], "@opaque");
}

#[test]
fn readme_reference_table_matches_the_scanner() {
    let readme = include_str!("README.md");
    let (_, sample) = readme.split_once("```text\n").unwrap();
    let (source, table) = sample.split_once("\n```").unwrap();
    let doc = scan(source);
    assert_eq!(doc.references.len(), 9);
    for r in doc.references {
        let kind = serde_json::to_value(r.kind).unwrap();
        let row = format!(
            "| {} | `{}..{}` | {} | `{}` | `{}` |",
            r.line,
            r.span.start,
            r.span.end,
            kind.as_str().unwrap(),
            r.address,
            r.target
        );
        assert!(table.contains(&row), "{row}");
    }
}
