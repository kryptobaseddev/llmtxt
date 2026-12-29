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
        "\u{feff}---\r\ntitle: A\r\n---\r\n\n<!-- note -->\r\n\n# X\r\n\r\n[x]: /link\n\tend🦀",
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
    assert!(short.ends_with("!cut remaining=1 cursor=1\n"));
    let rest = view(
        source,
        AgentViewOptions {
            cursor: 1,
            ..Default::default()
        },
    );
    assert!(rest.contains("table\tL2"));
    assert!(!rest.contains("!cut") && !rest.contains("h2\tL0"));
    assert!(
        from_agent_view(
            source,
            &ids(source),
            &short.replace("!cut remaining=1 cursor=1\n", "")
        )
        .is_err()
    );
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
        let projected = agent_view(
            &leaves(source, &ids(source)).unwrap(),
            AgentViewOptions {
                max_tokens: Some(budget),
                ..Default::default()
            },
        );
        if budget * 4 < short.len() {
            assert_eq!(projected, Err(EditConflict::BudgetTooSmall));
            continue;
        }
        let partial = projected.unwrap();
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

#[test]
fn record_runs_have_one_header_and_guard_each_edited_row() {
    let record = |id: &str, name, value| {
        Leaf::record(
            id.into(),
            [("name".into(), name), ("value".into(), value)]
                .into_iter()
                .collect(),
        )
    };
    let doc = [
        record("L0", json!("one"), json!(["X", 7])),
        record("L1", json!("=🦀\n$0\t"), json!(null)),
        record("L2", json!(""), json!("null")),
    ];
    let base = human_view(&doc);
    let source = format!("{base}after the table\n");
    let map = ids(&source);
    let text = view(&source, Default::default());
    assert!(text.ends_with("record.id\tname\tvalue\nL0\tone\t=[\"X\",7]\nL1\t==🦀\\n$$0\\t\t=null\nL2\t\tnull\n\nprose\tL3\tafter the table\n"), "{text}");
    assert_eq!(
        from_agent_view(&source, &map, &text).unwrap().edit.source,
        source
    );
    let changed = from_agent_view(&source, &map, &text.replace("=null", "=true")).unwrap();
    assert_eq!(changed.edit.source, source.replace(":null", ":true"));
    assert_eq!(changed.edit.changes.len(), 1);
    assert_eq!(changed.edit.changes[0].old_span, map.blocks["L1"].span);
    for invalid in [
        text.replace("\tname\t", "\tother\t"),
        text.replace("=null", "=bad"),
        text.replace("L2\t\t", "L2\t"),
        text.replace("L0\tone", "L1\tone"),
        text.replace("L2\t\tnull\n", ""),
    ] {
        assert!(from_agent_view(&source, &map, &invalid).is_err());
    }

    let cut = text.find("L2\t").unwrap() + "!cut remaining=2 cursor=2\n".len();
    let part = view(
        &source,
        AgentViewOptions {
            max_bytes: Some(cut),
            ..Default::default()
        },
    );
    assert!(part.len() <= cut);
    assert!(part.ends_with("\t=null\n!cut remaining=2 cursor=2\n"));
    assert_eq!(
        from_agent_view(&source, &map, &part).unwrap().edit.source,
        source
    );
}

#[test]
fn repeated_record_values_pay_for_the_guard_and_round_trip() {
    let mut tsv = String::from("id\tdefault\n");
    let records: Vec<_> = (0..120)
        .map(|i| {
            let value = if i % 2 == 0 { "false" } else { "null" };
            tsv.push_str(&format!("L{i}\t{value}\n"));
            Leaf::record(
                format!("L{i}"),
                [(
                    "default".into(),
                    if i % 2 == 0 {
                        json!(false)
                    } else {
                        json!(value)
                    },
                )]
                .into_iter()
                .collect(),
            )
        })
        .collect();
    let base = human_view(&records);
    let text = agent_view(&records, Default::default()).unwrap();
    assert!(text.len() <= tsv.len(), "{} > {}", text.len(), tsv.len());
    assert_eq!(text.matches("record.id\tdefault\n").count(), 1);
    assert_eq!(text.matches("false").count(), 1);
    let result = from_agent_view(&base, &ids(&base), &text).unwrap();
    assert!(result.edit.changes.is_empty());
    assert_eq!(result.edit.source, base);
}

#[test]
fn budget_cursor_resumes_without_omitting_or_repeating_a_leaf() {
    let source =
        "first long paragraph here\n\nsecond long paragraph here\n\nthird long paragraph here";
    let doc = leaves(source, &ids(source)).unwrap();
    let page = |cursor| {
        agent_view(
            &doc,
            AgentViewOptions {
                cursor,
                max_bytes: Some(132),
                ..Default::default()
            },
        )
    };
    let pages = [page(0).unwrap(), page(1).unwrap(), page(2).unwrap()];
    assert!(pages[0].ends_with("!cut remaining=2 cursor=1\n"));
    assert!(pages[1].ends_with("!cut remaining=1 cursor=2\n"));
    assert!(!pages[2].contains("!cut"));
    for (i, value) in pages.iter().enumerate() {
        assert!(value.len() <= 132);
        assert!(value.contains(&format!("prose\tL{}\t", 2 * i)));
        assert_eq!(value.matches("prose\t").count(), 1);
        assert_eq!(
            from_agent_view(source, &ids(source), value)
                .unwrap()
                .edit
                .source,
            source
        );
    }
    assert_eq!(page(4), Err(EditConflict::InvalidView));
}
