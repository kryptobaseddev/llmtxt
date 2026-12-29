use super::*;
use crate::hash_content;
use std::collections::BTreeMap;

#[test]
fn partitions_and_hashes_cover_exact_bytes() {
    for input in [
        "",
        "\u{feff}",
        "\r\n\r\t ",
        "a\r\nb\rc\n",
        "\u{feff}---\rtitle: x\r---\r## A\r\nb\r\n## A\r🦀",
        "preceding\n:::note\n::::child\ntext\n::::\n:::\nfollowing",
        "- a\n- b\n\n> quoted\n\n***\n\n<div>HTML</div>\n",
    ] {
        let doc = scan(input);
        let mut cursor = 0;
        for block in doc.blocks {
            assert_eq!(block.span.start, cursor);
            assert!(block.span.end > cursor);
            assert_eq!(hash_content(&input[block.span.clone()]), block.sha256);
            cursor = block.span.end;
        }
        assert_eq!(cursor, input.len());
        let mut cursor = 0;
        for section in doc.sections {
            assert_eq!(section.span.start, cursor);
            assert_eq!(hash_content(&input[section.span.clone()]), section.sha256);
            cursor = section.span.end;
        }
        assert_eq!(cursor, input.len());
    }
}

#[test]
fn block_identity_ignores_other_edits_and_disambiguates_duplicates() {
    let ids = |source: &str| {
        scan(source)
            .blocks
            .into_iter()
            .filter(|b| &source[b.span.clone()] == "same\n")
            .map(|b| b.id)
            .collect::<Vec<_>>()
    };
    let original = ids("first\n\nsame\n\nsame\n");
    assert_eq!(original.len(), 2);
    assert_eq!(original[1], format!("{}~2", original[0]));
    assert_eq!(
        original,
        ids("# Different\n\nlonger text\n\nsame\n\nsame\n")
    );
}

#[test]
fn component_delimiters_and_content_are_disjoint() {
    let input = "left\r:::note {title='🦀'}\r\n::::inner\ntext\r::::\n:::\rright";
    let doc = scan(input);
    assert_eq!(
        doc.blocks.iter().map(|b| b.kind).collect::<Vec<_>>(),
        [
            BlockKind::Paragraph,
            BlockKind::Component,
            BlockKind::Paragraph
        ]
    );
    assert_eq!(
        &input[doc.components[0].opening.clone()],
        ":::note {title='🦀'}\r\n"
    );
    assert_eq!(&input[doc.components[1].body.clone()], "text\r");
    assert_eq!(&input[doc.components[0].closing.clone().unwrap()], ":::\r");
    for c in &doc.components {
        assert_eq!(c.opening.start, c.span.start);
        assert_eq!(c.body.start, c.opening.end);
        assert_eq!(c.closing.as_ref().unwrap(), &(c.body.end..c.span.end));
    }
    let doc = scan(":::unclosed\nTail");
    assert!(doc.components[0].closing.is_none());
}

#[test]
fn heading_and_reference_parts_slice_to_original_text() {
    let source = "\u{feff}##\tA🦀e\u{301} ###\r\rTitle\r\n===\r\n\r\n@Ada #文 [[ old@rev # F |🦀 ]] ![[task:old@7#^b| card ]] [[x#|]]";
    let doc = scan(source);
    assert_eq!(doc.headings.len(), 2);
    assert_eq!(&source[doc.headings[0].marker_span.clone()], "##");
    assert_eq!(&source[doc.headings[1].marker_span.clone()], "===");
    for h in doc.headings {
        assert_eq!(&source[h.text_span], h.title);
    }
    assert_eq!(doc.references.len(), 5);
    for r in doc.references {
        assert_eq!(&source[r.target_span], r.target);
        for (span, value) in [
            (r.fragment_span, r.fragment),
            (r.revision_span, r.revision),
            (r.view_span, r.view),
            (r.label_span, r.label),
        ] {
            assert_eq!(span.map(|s| &source[s]), value);
        }
    }
}

#[test]
fn section_edit_is_optimistic_and_local() {
    let prefix = "\u{feff}# Intro\r\n";
    let old = "## Part\r🦀\r\n";
    let suffix = "## Part\n\tlast";
    let input = format!("{prefix}{old}{suffix}");
    let new = "## Part\rChanged e\u{301}\n";
    let edited = edit_section(&input, "h-part", new, &hash_content(old)).unwrap();
    assert_eq!(edited.source, format!("{prefix}{new}{suffix}"));
    assert_eq!(&input[edited.old_span], old);
    assert_eq!(&edited.source[edited.new_span], new);
    assert_eq!(
        edit_section(&input, "unknown", "", ""),
        Err(EditConflict::UnknownSection)
    );
    assert_eq!(
        edit_section(&input, "h-part", "no", "stale"),
        Err(EditConflict::HashMismatch {
            current_sha256: hash_content(old)
        })
    );
    assert_eq!(
        edit_section(&input, "h-part~2", "", &hash_content(suffix))
            .unwrap()
            .source,
        format!("{prefix}{old}")
    );
    assert_eq!(
        edit_section("", "s0", "first", &hash_content(""))
            .unwrap()
            .new_span,
        0..5
    );
}

#[test]
fn rewrite_changes_only_original_targets_once() {
    let inert = "\u{feff}---\rx: [[old]]\r---\r\n`[[old]]` \\[[old]] <!-- [[old]] -->\n\n<div>[[old]]</div>\n\n    [[old]]\n\n~~~example\r[[old]]\r~~~\r\n\n";
    let input = format!(
        "{inert}[[old#Title|old]] [[ project:old@4#^key |old]]\r![[old| summary ]]\nsupersedes:: [[old]]\n@old #old [[新]]"
    );
    let map = BTreeMap::from([("old", "新"), ("新", "changed")]);
    let result = rewrite_references(&input, &map);
    assert_eq!(
        result.source,
        format!(
            "{inert}[[新#Title|old]] [[ project:old@4#^key |old]]\r![[old| summary ]]\nsupersedes:: [[old]]\n@old #old [[changed]]"
        )
    );
    assert_eq!(result.changes.len(), 2);
    for change in result.changes {
        assert_eq!(
            &result.source[change.new_span],
            map[&input[change.old_span]]
        );
    }
    let noop = rewrite_references("[[x]]", &BTreeMap::from([("x", "x")]));
    assert!(noop.changes.is_empty());
}

#[test]
fn manifest_is_declarative_and_has_provenance() {
    let input = "<CleoQuery q=\"open @Ada\" />\r\n\r\n<CleoQuery q=\"bad\" onload=\"x\" />\r\n\r\n:::note\n[[a]] ![[b]]\n:::";
    let manifest = component_manifest(input);
    assert_eq!(manifest.provenance.sha256, hash_content(input));
    assert_eq!(manifest.provenance.bytes, input.len());
    assert_eq!(manifest.components.len(), 2);
    assert_eq!(manifest.components[0].attributes["q"], "open @Ada");
    assert_eq!(
        manifest
            .unresolved_references
            .iter()
            .map(|r| r.target)
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
}

#[test]
fn fence_parts_preserve_crlf_cr_and_unclosed_tail() {
    let input = "~~~example\r[[hidden]]\r~~~\r\n\r\n```cleo-html\r\n<b>[[hidden]]</b>\r\n```\n\n```\n[[hidden]]";
    let doc = scan(input);
    assert!(doc.references.is_empty());
    assert_eq!(doc.fences.len(), 3);
    assert_eq!(&input[doc.fences[0].opening.clone()], "~~~example\r");
    assert_eq!(&input[doc.fences[0].body.clone()], "[[hidden]]\r");
    assert_eq!(&input[doc.fences[1].body.clone()], "<b>[[hidden]]</b>\r\n");
    assert_eq!(doc.components[0].closing, doc.fences[1].closing);
    assert_eq!(doc.fences[2].closing, None);
    for f in doc.fences {
        assert_eq!(f.opening, f.span.start..f.body.start);
        if let Some(close) = f.closing {
            assert_eq!(close, f.body.end..f.span.end);
        } else {
            assert_eq!(f.body.end, f.span.end);
        }
    }
}

#[test]
fn versioned_raw_fixtures() {
    use serde_json::Value;
    fn fixture(file: &str) -> &'static [u8] {
        match file {
            "v1/blocks.lmd" => include_bytes!("fixtures/v1/blocks.lmd"),
            "v1/blocks.json" => include_bytes!("fixtures/v1/blocks.json"),
            "v1/mixed.lmd" => include_bytes!("fixtures/v1/mixed.lmd"),
            "v1/mixed.utf8.json" => include_bytes!("fixtures/v1/mixed.utf8.json"),
            "v1/mixed.utf16.json" => include_bytes!("fixtures/v1/mixed.utf16.json"),
            _ => panic!("unknown fixture {file}"),
        }
    }
    let manifest: Value = serde_json::from_slice(include_bytes!("fixtures/manifest.json")).unwrap();
    assert_eq!(manifest["version"], 1);
    let mut failures = Vec::new();
    for case in manifest["cases"].as_array().unwrap() {
        let source = std::str::from_utf8(fixture(case["source"].as_str().unwrap())).unwrap();
        for (mode, doc) in [("utf8", scan(source)), ("utf16", scan_utf16(source))] {
            let actual = serde_json::to_value(doc).unwrap();
            let name = case[mode].as_str().unwrap();
            let expected: Value = serde_json::from_slice(fixture(name)).unwrap();
            if expected != actual {
                for (key, v) in actual.as_object().unwrap() {
                    if expected[key] != *v {
                        eprintln!("{name} {key}: {v}");
                    }
                }
                failures.push(name);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "scan fixture differences: {failures:?}"
    );
}

#[test]
fn escaped_examples_protect_labels_too() {
    let input = r"\[[old|@old #old]] \![[old]] \@old \#old [[old]]";
    let doc = scan(input);
    assert_eq!(doc.references.len(), 1);
    let changed = rewrite_references(input, &BTreeMap::from([("old", "new")]));
    assert_eq!(
        changed.source,
        r"\[[old|@old #old]] \![[old]] \@old \#old [[new]]"
    );
}
