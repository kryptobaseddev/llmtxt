use super::*;
use crate::hash_content;
use serde_json::json;

fn ids(source: &str) -> BlockIdMap {
    BlockIdMap {
        base_sha256: hash_content(source),
        blocks: scan(source)
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| (format!("L{i}"), b.into()))
            .collect(),
    }
}

fn view(source: &str, options: AgentViewOptions<'_>) -> String {
    agent_view(&leaves(source, &ids(source)).unwrap(), options).unwrap()
}

#[test]
fn both_projections_use_the_same_leaves_on_every_fixture() {
    for source in [
        include_str!("fixtures/v1/blocks.lmd"),
        include_str!("fixtures/v1/mixed.lmd"),
        "",
        "\u{feff}## Heading\r\n\r\n🚀\r\r### Å\r结束",
        "   \n\n",
        "A\n===\n\n- one\n- two\n\n> [[ref]]\n",
        ":::record\n{ \"not\": \"canonical\" }\n:::\n",
    ] {
        let ids = ids(source);
        let doc = leaves(source, &ids).unwrap();
        let stored = serde_json::to_string(&doc).unwrap();
        let restored: Vec<Leaf> = serde_json::from_str(&stored).unwrap();
        let human = human_view(&restored);
        assert_eq!(human, source);
        assert_eq!(
            render_html(&human, RenderOptions::default()).html,
            render_html(source, RenderOptions::default()).html
        );
        let text = agent_view(&restored, AgentViewOptions::default()).unwrap();
        let result = from_agent_view(source, &ids, &text).unwrap();
        assert_eq!(result.edit.source.as_bytes(), source.as_bytes());
        assert_eq!(result.preserved, ids);
        assert!(result.edit.changes.is_empty());
    }
}

#[test]
fn native_records_have_typed_fields_and_one_editable_payload() {
    let fields = [
        ("count".into(), json!(7)),
        ("ready".into(), json!(false)),
        ("refs".into(), json!(["[[doc@3#F]]"])),
    ]
    .into_iter()
    .collect();
    let doc = [Leaf::record("option".into(), fields)];
    let source = human_view(&doc);
    let mut map = ids(&source);
    map.blocks = [("option".into(), map.blocks.remove("L0").unwrap())].into();
    assert_eq!(doc[0].outgoing, ["doc@3#F"]);
    assert_eq!(leaves(&source, &map).unwrap(), doc);
    let text = agent_view(&doc, Default::default()).unwrap();
    assert!(text.contains("record\toption\t{\"count\":7,\"ready\":false"));
    let updated = from_agent_view(&source, &map, &text.replace("false", "true")).unwrap();
    let current = leaves(&updated.edit.source, &updated.preserved).unwrap();
    let LeafContent::Record(fields) = &current[0].content else {
        panic!("not a record")
    };
    assert_eq!(fields["count"], 7);
    assert_eq!(fields["ready"], true);
    assert_eq!(
        from_agent_view(&source, &map, &text.replace("false", "NaN")),
        Err(EditConflict::InvalidView)
    );
}

#[test]
fn selection_outline_and_batch_edit_preserve_original_order_and_bytes() {
    let source = "## 第一 ###\r\n\r\nold [[A@1]]\r\n\r\n## 二\r\n\r\nlast";
    let map = ids(source);
    let doc = leaves(source, &map).unwrap();
    let all = agent_view(&doc, Default::default()).unwrap();
    assert!(all.contains("h2\tL0\t第一\nh2\tL4\t二\nprose\tL2\told [[A@1]]\n"));
    assert_eq!(doc[2].outgoing, ["A@1"]);
    let selected = view(
        source,
        AgentViewOptions {
            section: Some("h-第一"),
            ..Default::default()
        },
    );
    assert!(selected.contains("old [[A@1]]"));
    assert!(!selected.contains("last"));
    let part = view(
        source,
        AgentViewOptions {
            leaf_ids: Some(&["L2", "L4"]),
            ..Default::default()
        },
    );
    assert!(!part.contains("第一"));
    let changed = from_agent_view(
        source,
        &map,
        &part.replace("二", "🦀").replace("old", "e\u{301}"),
    )
    .unwrap();
    assert_eq!(
        changed.edit.source,
        source.replace("二", "🦀").replace("old", "e\u{301}")
    );
    assert_eq!(changed.edit.changes.len(), 2);
    assert!(changed.edit.changes[0].old_span.start < changed.edit.changes[1].old_span.start);
    assert_eq!(changed.preserved, ids(&changed.edit.source));
    assert_eq!(
        agent_view(
            &doc,
            AgentViewOptions {
                leaf_ids: Some(&["ghost"]),
                ..Default::default()
            }
        ),
        Err(EditConflict::UnknownBlock)
    );
    assert_eq!(
        agent_view(
            &doc,
            AgentViewOptions {
                section: Some("missing"),
                ..Default::default()
            }
        ),
        Err(EditConflict::UnknownSection)
    );
}

#[test]
fn stale_hash_base_control_edits_duplicates_and_splits_conflict_atomically() {
    let source = "one\n\ntwo";
    let map = ids(source);
    let view = view(source, Default::default()).replace("one", "edit");
    assert!(matches!(
        from_agent_view("one\n\nnew", &map, &view),
        Err(EditConflict::BaseMismatch { .. })
    ));
    assert!(matches!(
        from_agent_view("one\n\nnew", &ids("one\n\nnew"), &view),
        Err(EditConflict::HashMismatch { .. })
    ));
    assert!(matches!(
        from_agent_view(source, &map, &view.replace("L2", "L0")),
        Err(EditConflict::Ambiguous { .. })
    ));
    assert_eq!(
        from_agent_view(source, &map, &view.replace("L2", "other")),
        Err(EditConflict::UnknownBlock)
    );
    assert!(matches!(
        from_agent_view(source, &map, &view.replace("two", "new\\n\\nblock")),
        Err(EditConflict::Ambiguous { .. })
    ));
    assert!(matches!(
        from_agent_view(source, &map, &view.replacen('!', "!stale", 1)),
        Err(EditConflict::HashMismatch { .. })
    ));
    assert_eq!(
        from_agent_view(source, &map, &view.replace("prose", "code")),
        Err(EditConflict::InvalidView)
    );
    assert_eq!(
        from_agent_view(source, &map, "$0\ttruncated"),
        Err(EditConflict::InvalidView)
    );
}

#[test]
fn handles_never_collide_with_literal_text_ids_or_other_declarations() {
    let url = "https://example.org/long-path/to/resource?query=a";
    let digest = hash_content("example");
    let path = "/var/cache/packages/example/data.bin";
    let source = format!("{url} {url} $0 $$1 $42 {digest} {path} \\a\t魚");
    let mut map = ids(&source);
    map.blocks = [("$0\tid".into(), map.blocks.remove("L0").unwrap())].into();
    let view = agent_view(&leaves(&source, &map).unwrap(), Default::default()).unwrap();
    assert!(view.starts_with(&format!("$0\t{url}\n$1\t{digest}\n$2\t{path}\n!")));
    assert_eq!(view.matches(url).count(), 1);
    assert!(view.contains("prose\t$$0\\tid\t$0 $0 $$0 $$$$1 $$42 $1 $2"));
    assert_eq!(
        from_agent_view(&source, &map, &view).unwrap().edit.source,
        source
    );
    assert_eq!(
        from_agent_view(&source, &map, &view.replace("$0 $0", "$2 $0"))
            .unwrap()
            .edit
            .source,
        source.replacen(url, path, 1)
    );
    assert_eq!(
        from_agent_view(&source, &map, &view.replace("$0 $0", "$9 $0")),
        Err(EditConflict::InvalidView)
    );
    assert!(matches!(
        from_agent_view(&source, &map, &view.replace(url, "bad")),
        Err(EditConflict::HashMismatch { .. })
    ));
}

#[test]
fn a_budget_inside_a_table_omits_the_whole_table_and_its_handles() {
    let source = "## H\n\n| A | B |\n| :--- | ---: |\n| one | two |\n| 🦀 | https://example.org/path/to/resource |\n";
    let text = view(source, Default::default());
    assert!(text.contains("table\tL2\tA\tB\n\tone\ttwo\n\t🦀\t$0\n"));
    let short = view(
        source,
        AgentViewOptions {
            max_bytes: Some(text.len() - 1),
            ..Default::default()
        },
    );
    assert!(short.contains("h2\tL0\tH"));
    assert!(!short.contains("table"));
    assert!(!short.contains("$0"));
    assert_eq!(
        from_agent_view(source, &ids(source), &short)
            .unwrap()
            .edit
            .source,
        source
    );
    for budget in [
        0,
        1,
        short.len() / 4,
        text.len() / 4,
        text.len().div_ceil(4),
    ] {
        let partial = view(
            source,
            AgentViewOptions {
                max_tokens: Some(budget),
                ..Default::default()
            },
        );
        assert!(partial.len() <= budget * 4);
        assert_eq!(
            from_agent_view(source, &ids(source), &partial)
                .unwrap()
                .edit
                .source,
            source
        );
    }
    let updated = from_agent_view(source, &ids(source), &text.replace("two", "三")).unwrap();
    assert_eq!(updated.edit.source, source.replace("two", "三"));
    assert_eq!(
        from_agent_view(source, &ids(source), &text.replace("two", "a|b")),
        Err(EditConflict::InvalidView)
    );
}
