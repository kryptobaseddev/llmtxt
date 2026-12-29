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
    let result = rewrite_references(&input, &map).unwrap();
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
    let noop = rewrite_references("[[x]]", &BTreeMap::from([("x", "x")])).unwrap();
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
    let changed = rewrite_references(input, &BTreeMap::from([("old", "new")])).unwrap();
    assert_eq!(
        changed.source,
        r"\[[old|@old #old]] \![[old]] \@old \#old [[new]]"
    );
}

fn identities(source: &str, ids: &[(&str, usize)]) -> BlockIdMap {
    let blocks = scan(source).blocks;
    BlockIdMap {
        base_sha256: hash_content(source),
        blocks: ids
            .iter()
            .map(|(id, i)| (id.to_string(), (&blocks[*i]).into()))
            .collect(),
    }
}

#[test]
fn block_edit_is_guarded_and_keeps_caller_ids_across_equal_siblings() {
    let source = "first\n\nsame\n";
    let blocks = scan(source).blocks;
    assert_eq!(
        edit_block(source, "absent", "", ""),
        Err(EditConflict::UnknownBlock)
    );
    assert_eq!(
        edit_block(source, &blocks[0].id, "", "stale"),
        Err(EditConflict::HashMismatch {
            current_sha256: hash_content("first\n")
        })
    );
    let plain = edit_block(source, &blocks[0].id, "same\n", &blocks[0].sha256).unwrap();
    let map = identities(source, &[("α", 0), ("β", 2)]);
    let tracked = map
        .edit_block(source, "α", "same\n", &blocks[0].sha256)
        .unwrap();
    assert_eq!(tracked.edit, plain);
    assert_eq!(plain.source, "same\n\nsame\n");
    assert_eq!(
        tracked.preserved,
        identities(&plain.source, &[("α", 0), ("β", 2)])
    );
    let next = tracked
        .preserved
        .edit_block(&plain.source, "β", "", &hash_content("same\n"))
        .unwrap();
    assert_eq!(next.deleted, ["β"]);
    assert_eq!(next.preserved, identities("same\n\n", &[("α", 0)]));
}

#[test]
fn caller_ids_follow_section_moves_and_equal_insertions_before_the_section() {
    let source = "## A\n## B\n## C\n";
    let ids = identities(source, &[("a", 0), ("b", 1), ("c", 2)]);
    let added = ids
        .edit_section(source, "h-a", "## A\n## B\n", &hash_content("## A\n"))
        .unwrap();
    assert_eq!(
        added.preserved,
        identities(&added.edit.source, &[("a", 0), ("b", 2), ("c", 3)])
    );
    assert!(added.deleted.is_empty());

    let input = "# Left\n# Middle\n# Right\n";
    let ids = identities(input, &[("l", 0), ("m", 1), ("r", 2)]);
    let moved = ids
        .edit_section(
            input,
            "s0",
            "# Right\n# Left\n# Changed\n",
            &hash_content(input),
        )
        .unwrap();
    assert_eq!(
        moved.preserved,
        identities(&moved.edit.source, &[("l", 1), ("r", 0)])
    );
    assert_eq!(moved.deleted, ["m"]);
    let deleted = ids
        .edit_section(input, "s0", "# Middle\n", &hash_content(input))
        .unwrap();
    assert_eq!(deleted.deleted, ["l", "r"]);
    assert_eq!(deleted.preserved, identities("# Middle\n", &[("m", 0)]));
}

#[test]
fn deleting_a_paragraph_with_a_repeated_separator_removes_only_its_identity() {
    let input = "one\n\ntwo\n\nthree";
    let ids = identities(input, &[("1", 0), ("2", 2), ("3", 4)]);
    let result = ids
        .edit_section(input, "s0", "one\n\nthree", &hash_content(input))
        .unwrap();
    assert_eq!(result.deleted, ["2"]);
    assert_eq!(
        result.preserved,
        identities(&result.edit.source, &[("1", 0), ("3", 2)])
    );
}

#[test]
fn caller_ids_never_guess_among_equal_candidates_or_split_blocks() {
    let source = "# A\n# B\n";
    let ids = identities(source, &[("a", 0), ("b", 1)]);
    let duplicate = "# A\n# A\n# B\n";
    assert_eq!(
        ids.edit_section(source, "s0", duplicate, &hash_content(source)),
        Err(EditConflict::Ambiguous {
            ids: vec!["a".into()]
        })
    );
    assert_eq!(
        ids.edit_block(source, "a", "# C\n# D\n", &hash_content("# A\n")),
        Err(EditConflict::Ambiguous {
            ids: vec!["a".into()]
        })
    );
    // A became B or was deleted and a second B appeared. Neither is proven.
    assert!(matches!(
        identities(source, &[("a", 0)]).edit_section(
            source,
            "s0",
            "# B\n# B\n",
            &hash_content(source)
        ),
        Err(EditConflict::Ambiguous { .. })
    ));
    let dup_ids = identities(duplicate, &[("first", 0), ("second", 1)]);
    assert_eq!(
        dup_ids
            .edit_section(duplicate, "s0", duplicate, &hash_content(duplicate))
            .unwrap()
            .preserved,
        dup_ids
    );
    assert_eq!(
        dup_ids.edit_section(duplicate, "s0", source, &hash_content(duplicate)),
        Err(EditConflict::Ambiguous {
            ids: vec!["first".into(), "second".into()]
        })
    );
}

#[test]
fn reference_edits_move_the_anchors_without_relying_on_hash_uniqueness() {
    let input = "[[a]] [[a|x]]\r\n\r\n[[a]] [[a|x]]\r\n\r\nlast";
    let ids = identities(input, &[("left", 0), ("right", 2), ("unchanged", 4)]);
    let edited = ids
        .rewrite_references(input, &BTreeMap::from([("a", "🦀")]))
        .unwrap();
    assert_eq!(edited.edit.changes.len(), 4);
    assert_eq!(
        edited.preserved,
        identities(
            &edited.edit.source,
            &[("left", 0), ("right", 2), ("unchanged", 4)]
        )
    );
    assert_eq!(
        ids.rewrite_references(input, &BTreeMap::from([("a", "a")]))
            .unwrap()
            .preserved,
        ids
    );
}

#[test]
fn invalid_maps_are_rejected_before_applying_an_edit() {
    let source = "🦀";
    let mut ids = identities(source, &[("stable", 0)]);
    assert_eq!(
        ids.edit_block("new base", "stable", "", &hash_content(source)),
        Err(EditConflict::BaseMismatch {
            current_sha256: hash_content("new base")
        })
    );
    assert_eq!(
        ids.edit_block(source, "stable", "", "stale"),
        Err(EditConflict::HashMismatch {
            current_sha256: hash_content(source)
        })
    );
    ids.blocks.get_mut("stable").unwrap().span = 1..usize::MAX;
    assert!(matches!(
        ids.edit_section(source, "s0", "x", &hash_content(source)),
        Err(EditConflict::InvalidIdentity { .. })
    ));
    assert!(matches!(
        identities(source, &[("one", 0), ("two", 0)])
            .rewrite_references(source, &BTreeMap::from([("a", "b")])),
        Err(EditConflict::InvalidIdentity { .. })
    ));
}

#[test]
fn unmatched_section_insert_does_not_inherit_a_deleted_id() {
    let source = "# A\n# B\n";
    let ids = identities(source, &[("a", 0), ("b", 1)]);
    let next = "# B\n# C\n";
    let edited = ids
        .edit_section(source, "s0", next, &hash_content(source))
        .unwrap();
    assert_eq!(edited.deleted, ["a"]);
    assert_eq!(edited.preserved, identities(next, &[("b", 0)]));
}

#[test]
fn caller_map_wins_over_a_stale_positional_id() {
    let source = "same\n\nsame\n";
    let id = &scan(source).blocks[0].id;
    let sha = hash_content("same\n");
    let ids = identities(source, &[(id, 2)]);
    assert!(matches!(
        edit_block(source, id, "changed\n", &sha),
        Err(EditConflict::Ambiguous { .. })
    ));
    let edited = ids.edit_block(source, id, "changed\n", &sha).unwrap();
    assert_eq!(edited.edit.source, "same\n\nchanged\n");
    assert_eq!(
        edited.preserved,
        identities(&edited.edit.source, &[(id, 2)])
    );
}

#[test]
fn mapped_edits_use_the_same_namespace_and_section_guards() {
    let source = "## A\n[[foo]] [[task:foo]] @foo\n## B";
    let ids = identities(source, &[("body", 1)]);
    let rename = BTreeMap::from([("foo", "bar")]);
    let result = ids
        .rewrite_references_in(source, ReferenceKind::Link, Some("task"), &rename)
        .unwrap();
    assert_eq!(result.edit.source, source.replace("task:foo", "task:bar"));
    assert_eq!(
        result.preserved,
        identities(&result.edit.source, &[("body", 1)])
    );
    assert_eq!(
        ids.edit_section(
            source,
            "h-a",
            "## A",
            &hash_content(source.trim_end_matches("## B"))
        ),
        Err(EditConflict::MissingSectionNewline)
    );
}
