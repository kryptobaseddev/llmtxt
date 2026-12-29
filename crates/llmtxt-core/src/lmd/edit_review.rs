use super::*;
use crate::hash_content;
use std::collections::BTreeMap;

#[test]
fn renames_are_atomic_and_scoped_by_kind_and_scheme() {
    let text = "[[foo]] @foo #foo [[task:foo]] ![[foo]]\nrel:: [[foo]]";
    let map = BTreeMap::from([("foo", "bar")]);
    assert_eq!(
        rewrite_references(text, &map).unwrap().source,
        text.replacen("foo", "bar", 1)
    );
    for (kind, scheme, token) in [
        (ReferenceKind::Link, Some("task"), "[[task:foo]]"),
        (ReferenceKind::Mention, None, "@foo"),
        (ReferenceKind::Tag, None, "#foo"),
        (ReferenceKind::Embed, None, "![[foo]]"),
        (ReferenceKind::Relation, None, "rel:: [[foo]]"),
    ] {
        let edited = rewrite_references_in(text, kind, scheme, &map).unwrap();
        assert_eq!(edited.changes.len(), 1);
        assert_eq!(
            edited.source,
            text.replace(token, &token.replace("foo", "bar"))
        );
    }
    for value in [
        "",
        "x\ny",
        "x#frag",
        "x|label",
        "task:x",
        "x@3",
        "x]] [[new",
        &"a".repeat(257),
    ] {
        let map = BTreeMap::from([("foo", "bar"), ("x", value)]);
        let input = "[[foo]] [[x]]";
        assert!(matches!(
            rewrite_references_in(input, ReferenceKind::Link, None, &map),
            Err(EditConflict::InvalidTarget { .. })
        ));
        assert!(matches!(
            rewrite_references(input, &map),
            Err(EditConflict::InvalidTarget { .. })
        ));
    }
    assert!(matches!(
        rewrite_references_in(
            text,
            ReferenceKind::Tag,
            None,
            &BTreeMap::from([("foo", "two words")])
        ),
        Err(EditConflict::InvalidTarget { .. })
    ));
}

#[test]
fn html_block_tails_code_and_fences_are_never_renamed() {
    let raw = "<!-- c --> [[x]]\n\n<div>[[x]]</div>\n\n`[[x]]`\n\n~~~\n[[x]]\n~~~\n\n";
    let source = format!("{raw}[[x]]");
    assert_eq!(scan(&source).references.len(), 1);
    assert_eq!(
        rewrite_references(&source, &BTreeMap::from([("x", "y")]))
            .unwrap()
            .source,
        format!("{raw}[[y]]")
    );
}

#[test]
fn duplicate_hash_ids_require_an_explicit_current_span() {
    let source = "same\n\nsame\n";
    let blocks = scan(source).blocks;
    let sha = hash_content("same\n");
    for i in [0, 2] {
        assert!(matches!(
            edit_block(source, &blocks[i].id, "x\n", &sha),
            Err(EditConflict::Ambiguous { .. })
        ));
    }
    assert_eq!(
        edit_block_at(source, blocks[2].span.clone(), "x\n", &sha)
            .unwrap()
            .source,
        "same\n\nx\n"
    );
    assert_eq!(
        edit_block_at(source, 1..usize::MAX, "", &sha),
        Err(EditConflict::UnknownBlock)
    );
    assert!(matches!(
        edit_block_at(source, blocks[0].span.clone(), "", "stale"),
        Err(EditConflict::HashMismatch { .. })
    ));
}

#[test]
fn section_replacement_never_joins_the_next_heading() {
    let source = "## A\nold\r\n## B";
    let sha = hash_content("## A\nold\r\n");
    for new in ["## A\nnew", "new\r"] {
        assert_eq!(
            edit_section(source, "h-a", new, &sha),
            Err(EditConflict::MissingSectionNewline)
        );
    }
    assert_eq!(
        edit_section(source, "h-a", "", &sha).unwrap().source,
        "## B"
    );
    assert_eq!(
        edit_section(source, "h-a", "new\r\n", &sha).unwrap().source,
        "new\r\n## B"
    );
    assert_eq!(
        edit_section(source, "h-b", "end", &hash_content("## B"))
            .unwrap()
            .source,
        "## A\nold\r\nend"
    );
}

#[test]
fn only_scan_utf16_converts_editor_offsets() {
    let source = "🦀\n\n[[x]]\u{200b}";
    let doc = scan(source);
    assert_eq!(scan_utf16(source).references[0].span.start, 4);
    assert_eq!(
        component_manifest(source).unresolved_references[0]
            .span
            .start,
        6
    );
    assert_eq!(lint(source)[0].span, 11..14);
    let result = rewrite_references(source, &BTreeMap::from([("x", "🦀")])).unwrap();
    assert_eq!(result.changes[0].old_span, 8..9);
    assert_eq!(result.changes[0].new_span, 8..12);
    let edit = edit_section(source, "s0", "🦀", &doc.sections[0].sha256).unwrap();
    assert_eq!(edit.new_span, 0..4);
}
