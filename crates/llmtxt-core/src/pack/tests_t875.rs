//! Synthetic tests for T875 & T876: pack-digest-stamped IndexWeb rebuild equality,
//! pure budgeted Agent Map (`atlas`) calls, cold/superseded handling, budget-stop semantics,
//! and strict `allowed_ids` isolation.

use super::*;
use std::collections::HashSet;

fn build_atlas_fixture() -> (PackTables, Vec<u8>, Vec<RefEdgeRow>, [u8; 32], [u8; 32]) {
    let mut b = PackBuilder::new(PackOptions::live());

    // Doc 1: two versions (v1 superseded, v2 in-force head) > 1024 bytes so structural chunking
    // splits unchanged Intro and modified Details into separate chunks, plus a UUID.
    let shared_intro =
        "Shared intro paragraph across revisions describing pack layout and navigation.\n"
            .repeat(14);
    let doc1_v1 = format!(
        "# Spec Alpha\n\n## Intro\n{shared_intro}\n## Details\nOriginal v1 body with UUID 123e4567-e89b-12d3-a456-426614174000.\n"
    )
    .into_bytes();
    let doc1_v2 = format!(
        "# Spec Alpha\n\n## Intro\n{shared_intro}\n## Details\nUpdated v2 body with phrase atlas-unique-finding and UUID 123e4567-e89b-12d3-a456-426614174000.\n"
    )
    .into_bytes();
    let sha1_v1 = b.add_version("T875", "alpha", "v1", None, "text/markdown", doc1_v1);
    let sha1_v2 = b.add_version(
        "T875",
        "alpha",
        "v2",
        Some("v1".to_string()),
        "text/markdown",
        doc1_v2,
    );

    // Doc 2: active in-force doc linking to alpha
    let doc2 =
        b"# Spec Beta\n\nDepends on alpha and references shared phrase atlas-unique-finding.\n"
            .to_vec();
    b.add_version("T875", "beta", "v1", None, "text/markdown", doc2);

    // Doc 3: cold archive report (excluded unless include_cold = true)
    let doc3_cold =
        b"# Old Work Report\n\nContains phrase atlas-unique-finding in cold archive.\n".to_vec();
    let sha_cold = b.add_object(doc3_cold.clone());
    b.add_manifest_row(ManifestRow {
        task: "T875".into(),
        slug: "cold-report".into(),
        version_uid: "v1".to_string(),
        parent_version_uid: None,
        mime: "text/markdown".into(),
        sha256: sha_cold,
        byte_size: doc3_cold.len() as u64,
        cold: true,
    });

    // Doc 4: unauthorized secret doc (for allowed_ids isolation test!)
    let doc4_secret =
        b"# Secret Internal Doc\n\nContains atlas-unique-finding and secret-only-token-9999.\n"
            .to_vec();
    b.add_version(
        "SECRET",
        "private",
        "v1",
        None,
        "application/json",
        doc4_secret,
    );

    let host_refs = vec![
        RefEdgeRow {
            from_id: "T875/beta".to_string(),
            to_id: "T875/alpha".to_string(),
            kind: "depends".into(),
        },
        RefEdgeRow {
            from_id: "SECRET/private".to_string(),
            to_id: "T875/alpha".to_string(),
            kind: "depends".into(),
        },
        RefEdgeRow {
            from_id: "T875/alpha".to_string(),
            to_id: "SECRET/private".to_string(),
            kind: "mentions".into(),
        },
    ];
    for e in &host_refs {
        b.add_ref_edge(e.from_id.clone(), e.to_id.clone(), e.kind.as_str());
    }

    let (tables, _) = b.build_tables().expect("build tables");
    let (flat, _) = b.build_flat().expect("build flat");
    (tables, flat, host_refs, sha1_v1, sha1_v2)
}

fn fragment_fixture(text: &str) -> (IndexWeb, PackReader) {
    let mut builder = PackBuilder::new(PackOptions::live());
    builder.add_version(
        "T875",
        "alpha",
        "v1",
        None,
        "text/markdown",
        text.as_bytes().to_vec(),
    );
    let (tables, _) = builder.build_tables().unwrap();
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    (web, PackReader::from_tables(tables).unwrap())
}

#[test]
fn t903_documented_heading_escapes_preserve_structural_addresses() {
    let text = "# Top\n## First\nA\n## c0\nB\n## s1\nC\n## b0\nD\n";
    let (web, mut reader) = fragment_fixture(text);
    let mut read = |fragment: &str| {
        let addr = format!("T875/alpha#{fragment}");
        let res = read_address(
            &web,
            &mut reader,
            &addr,
            4096,
            None,
            None,
            &Limits::default(),
        );
        assert_eq!(res.stop_reason, StopReason::Complete, "{addr}");
        res.bytes
    };
    for (id, structural, heading) in [
        ("c0", text, "## c0\nB\n"),
        ("s1", "## First\nA\n", "## s1\nC\n"),
        ("b0", "# Top\n", "## b0\nD\n"),
    ] {
        assert_eq!(read(id), structural.as_bytes());
        assert_eq!(read(&format!("h-{id}")), heading.as_bytes());
        assert!(
            include_str!("INDEX_SCHEMA.md")
                .lines()
                .any(|line| line.contains(&format!("`#{id}`"))
                    && line.contains(&format!("`#h-{id}`"))),
            "missing documented escape for #{id}"
        );
    }
}

#[test]
fn t903_heading_escape_skips_section_ids_and_reports_missing_headings() {
    let read = |text: &str, fragment: &str| {
        let (web, mut reader) = fragment_fixture(text);
        let addr = format!("T875/alpha#{fragment}");
        let limits = Limits::default();
        let res = read_address(&web, &mut reader, &addr, 4096, None, None, &limits);
        (res.stop_reason, String::from_utf8(res.bytes).unwrap())
    };
    let found = |text: &str| (StopReason::Complete, text.to_string());

    for heading in ["# s0\nB\n", "### s0\nB\n"] {
        let text = format!("Intro\n{heading}## Next\nC\n");
        let end = if heading.starts_with("# ") {
            "## Next\nC\n"
        } else {
            ""
        };
        assert_eq!(read(&text, "h-s0"), found(&format!("{heading}{end}")));
        assert_eq!(read(&text, "s0"), found(&format!("Intro\n{heading}")));
    }
    let text = "Intro\n## a\nA\n# h-a\nB\n";
    assert_eq!(read(text, "h-h-a"), found("# h-a\nB\n"));

    // No such heading: never the opening text instead.
    assert_eq!(read("Intro\n## Next\nC\n", "h-s0").0, StopReason::NotFound);
    // Without an opening text or a ninth section, the plain form reaches the heading.
    assert_eq!(read("## s0\nA\n", "s0"), found("## s0\nA\n"));
    assert_eq!(read("## s9\nA\n", "s9"), found("## s9\nA\n"));
    // A chunk address never falls back to a heading.
    assert_eq!(read("## c5\nA\n", "c5").0, StopReason::NotFound);
    assert_eq!(read("## c5\nA\n", "h-c5"), found("## c5\nA\n"));
}

#[test]
fn t903_maps_reject_another_pack_before_listing_documents() {
    let (web, _) = fragment_fixture("Private contents.");
    let (_, reader) = fragment_fixture("Same id in another pack.");
    assert_ne!(web.pack_digest, reader.pack_digest());
    let map = corpus_map(&web, &reader, 4096, true, None);
    let ent = entry(&web, &reader, 4096, true, None);
    let page = list(&web, &reader, &ListFilter::default(), None, 4096, None);
    assert_eq!(
        [map.stop_reason, ent.stop_reason, page.stop_reason],
        [StopReason::Error; 3]
    );
    for error in [map.error, ent.error, page.error] {
        assert!(error.unwrap().contains("pack_digest mismatch"));
    }
    assert!(map.documents.is_empty() && map.kind_counts.is_empty());
    assert!(ent.entry_points.is_empty() && ent.recent.is_empty() && ent.kind_counts.is_empty());
    assert!(page.items.is_empty() && page.next_cursor.is_none());
    assert_eq!(
        (map.total_documents, ent.total_versions, page.total_matching),
        (0, 0, 0)
    );
    assert_eq!(reader.blocks_decoded(), 0);
}

#[test]
fn t902_c_titles_are_not_chunk_numbers() {
    let expected = "## cache policy\nBody.\n";
    let (web, mut reader) = fragment_fixture(&format!("Intro.\n{expected}## c9999\nTail.\n"));
    for title in ["cache policy", "cache-policy", "h-cache-policy"] {
        let addr = format!("T875/alpha@v1#{title}");
        let res = read_address(
            &web,
            &mut reader,
            &addr,
            4096,
            None,
            None,
            &Limits::default(),
        );
        assert_eq!(res.stop_reason, StopReason::Complete, "{addr}");
        assert_eq!(res.bytes, expected.as_bytes());
    }
    let missing = read_address(
        &web,
        &mut reader,
        "T875/alpha#c9999",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(missing.stop_reason, StopReason::NotFound);
}

#[test]
fn t902_numbered_sections_follow_literal_h2_boundaries() {
    // The expected bytes are fixed independently of the LMD scanner.
    let first = "## Notes\nOne.\n# Still here\n~~~\n";
    let second = "## Notes\nInside a fence.\n~~~\n";
    for intro in ["", "Preamble.\n"] {
        let (web, mut reader) = fragment_fixture(&format!("{intro}{first}{second}## End\n"));
        for (id, expected) in [("s1", first), ("s2", second), ("h-notes~2", second)] {
            let addr = format!("T875/alpha#{id}");
            let res = read_address(
                &web,
                &mut reader,
                &addr,
                4096,
                None,
                None,
                &Limits::default(),
            );
            assert_eq!(res.stop_reason, StopReason::Complete, "{addr}");
            assert_eq!(res.bytes, expected.as_bytes(), "{addr}");
            assert_eq!(res.sha256, Some(sha256_bytes(expected.as_bytes())));
        }
    }
}

#[test]
fn t902_outline_and_links_reject_another_pack() {
    let (tables, _, refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &refs, None, &Limits::default()).unwrap();
    let (_, reader) = fragment_fixture("Same document id, different pack.");
    assert_ne!(web.pack_digest, reader.pack_digest());
    let out = outline(&web, &reader, "T875/alpha", None, None, 4096, None);
    let forward = links(&web, &reader, "T875/alpha", None, None, 4096, None);
    let reverse = backlinks(&web, &reader, "T875/alpha", None, None, 4096, None);
    assert_eq!(
        [out.stop_reason, forward.stop_reason, reverse.stop_reason],
        [StopReason::Error; 3]
    );
    for error in [out.error, forward.error, reverse.error] {
        assert!(error.unwrap().contains("pack_digest mismatch"));
    }
    assert!(out.entries.is_empty() && forward.items.is_empty() && reverse.items.is_empty());
    assert_eq!(reader.blocks_decoded(), 0);
}

#[test]
fn index_web_rebuild_equals_stored_rows_and_pack_digest() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let stored =
        IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).expect("build web");
    let expected_digest = pack_digest(&tables);
    assert_eq!(stored.pack_digest, expected_digest);
    assert!(!stored.documents.is_empty());
    assert!(!stored.versions.is_empty());
    assert!(!stored.composition.is_empty());
    assert!(!stored.blocks.is_empty());
    assert_eq!(stored.refs.len(), 3);
    assert!(
        stored
            .ident_refs
            .iter()
            .any(|ir| ir.kind == "uuid" && ir.value_hex == "123e4567-e89b-12d3-a456-426614174000")
    );
    assert!(stored.table_byte_sizes().total_bytes > 0);

    // Drop tables, reopen purely from flat bytes, rebuild IndexWeb -> MUST equal stored rows!
    drop(tables);
    let reopened =
        PackTables::from_flat_bytes(&flat, &CodecRegistry::default(), &Limits::default())
            .expect("reopen flat");
    let rebuilt =
        IndexWeb::rebuild(&reopened, &host_refs, None, &Limits::default()).expect("rebuild web");
    assert_eq!(
        rebuilt, stored,
        "rebuilt IndexWeb must equal stored rows exactly"
    );
}

#[test]
fn atlas_calls_cold_superseded_budget_cursors_and_no_none_on_budget_stop() {
    let (tables, flat, host_refs, _sha1_v1, sha1_v2) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();

    // 1. lookup(id) returns cited answer; tiny budget reports BudgetLimit (never NotFound/Complete!)
    let lk = lookup(
        &web,
        &mut reader,
        "T875/alpha",
        512,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(lk.stop_reason, StopReason::Complete);
    assert_eq!(lk.sha256, Some(sha1_v2));
    assert!(!lk.superseded);
    assert!(lk.citation.unwrap().starts_with("ltxp://T875/alpha@v2#"));
    assert_eq!(
        lk.tokens_used,
        estimate_tokens(lk.body.len())
            + estimate_tokens(
                "ltxp://T875/alpha@v2#00000000".len() + "T875/alpha".len() + "v2".len()
            )
    );

    let lk_tiny = lookup(
        &web,
        &mut reader,
        "T875/alpha",
        2,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(
        lk_tiny.stop_reason,
        StopReason::BudgetLimit,
        "tiny budget must report BudgetLimit, never Complete/NotFound"
    );
    assert!(lk_tiny.truncated);

    // 2. entry(budget) excludes cold by default, includes cold when asked, reports BudgetLimit on tiny budget
    let ent_default = entry(&web, &reader, 4096, false, None);
    assert_eq!(ent_default.stop_reason, StopReason::Complete);
    assert_eq!(ent_default.total_documents, 3); // alpha, beta, private (cold excluded!)
    let ent_cold = entry(&web, &reader, 4096, true, None);
    assert_eq!(ent_cold.total_documents, 4);
    let ent_tiny = entry(&web, &reader, 1, false, None);
    assert_eq!(ent_tiny.stop_reason, StopReason::BudgetLimit);

    // 3. list() marks superseded, excludes cold unless asked, paginates with cursor under budget
    let ls_in_force = list(&web, &reader, &ListFilter::default(), None, 4096, None);
    assert_eq!(ls_in_force.stop_reason, StopReason::Complete);
    assert!(ls_in_force.items.iter().all(|i| !i.superseded && !i.cold));

    let ls_all = list(
        &web,
        &reader,
        &ListFilter {
            kind_or_area: Some("T875".to_string()),
            include_cold: true,
            include_superseded: true,
        },
        None,
        4096,
        None,
    );
    assert!(
        ls_all
            .items
            .iter()
            .any(|i| i.superseded && i.version_uid == "v1")
    );
    assert!(
        ls_all
            .items
            .iter()
            .any(|i| i.cold && i.doc_id == "T875/cold-report")
    );

    // Paginate with small budget (1 item per page): MUST report BudgetLimit + next_cursor until complete
    let mut collected = Vec::new();
    let mut cur: Option<String> = None;
    let mut saw_budget_limit = false;
    loop {
        let page = list(
            &web,
            &reader,
            &ListFilter::default(),
            cur.as_deref(),
            20,
            None,
        );
        if page.stop_reason == StopReason::BudgetLimit {
            saw_budget_limit = true;
        }
        collected.extend(page.items);
        if page.next_cursor.is_none() {
            assert_eq!(page.stop_reason, StopReason::Complete);
            break;
        }
        cur = page.next_cursor;
    }
    assert!(saw_budget_limit);
    assert_eq!(collected.len(), ls_in_force.items.len());

    // 4. outline(doc, since_version) detects changed chunks with ZERO block decodes!
    reader.reset_decode_cache();
    let out = outline(&web, &reader, "T875/alpha", Some("v1"), None, 4096, None);
    assert_eq!(out.stop_reason, StopReason::Complete);
    assert_eq!(reader.blocks_decoded(), 0);
    assert!(
        out.changed_count >= 1,
        "v2 changed at least one chunk since v1"
    );
    assert!(out.total_entries >= 2);
    assert!(
        out.entries.iter().any(|e| !e.changed_since),
        "shared intro chunk unchanged"
    );
    assert!(
        out.entries.iter().any(|e| e.changed_since),
        "updated details chunk changed"
    );

    // 5. read_address: single changed chunk `#cN`, pinned version `@v1`, and byte range `#b0..12`
    let changed_entry = out.entries.iter().find(|e| e.changed_since).unwrap();
    let chunk_read = read_address(
        &web,
        &mut reader,
        &changed_entry.address,
        512,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(chunk_read.stop_reason, StopReason::Complete);
    assert!(
        String::from_utf8_lossy(&chunk_read.bytes).contains("atlas-unique-finding"),
        "changed chunk must contain v2 updated phrase"
    );

    let v1_read = read_address(
        &web,
        &mut reader,
        "T875/alpha@v1",
        512,
        None,
        None,
        &Limits::default(),
    );
    assert!(v1_read.superseded);
    assert!(String::from_utf8_lossy(&v1_read.bytes).contains("Original v1 body"));

    let br_read = read_address(
        &web,
        &mut reader,
        "T875/alpha@v2#b0..12",
        512,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(br_read.bytes, b"# Spec Alpha");

    // 6. search_atlas: excludes cold by default, reports BudgetLimit on tiny budget (never Complete!)
    let sr = search_atlas(
        &web,
        &mut reader,
        b"atlas-unique-finding",
        &SearchOptions::default(),
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(sr.stop_reason, StopReason::Complete);
    assert!(sr.hits.iter().all(|h| !h.cold && !h.superseded));
    assert!(sr.hits.iter().any(|h| h.doc_id == "T875/alpha"));

    let sr_tiny = search_atlas(
        &web,
        &mut reader,
        b"atlas-unique-finding",
        &SearchOptions {
            budget_tokens: 1,
            ..Default::default()
        },
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(sr_tiny.stop_reason, StopReason::BudgetLimit);
    assert!(sr_tiny.next_cursor.is_some());

    // 7. links & backlinks
    let bl = backlinks(
        &web,
        &reader,
        "T875/alpha",
        Some("depends"),
        None,
        512,
        None,
    );
    assert_eq!(bl.total_matching, 2); // beta + private
    let lk_out = links(&web, &reader, "T875/beta", None, None, 512, None);
    assert_eq!(lk_out.total_matching, 1);
    assert_eq!(lk_out.items[0].to_id, "T875/alpha");
}

#[test]
fn atlas_strict_allowed_ids_isolation() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();

    // Only allow T875/alpha and T875/beta — SECRET/private MUST NEVER influence any result or count!
    let mut allowed: HashSet<String> = HashSet::new();
    allowed.insert("T875/alpha".to_string());
    allowed.insert("T875/beta".to_string());

    // lookup on unauthorized id -> NotFound
    assert_eq!(
        lookup(
            &web,
            &mut reader,
            "SECRET/private",
            512,
            Some(&allowed),
            None,
            &Limits::default()
        )
        .stop_reason,
        StopReason::NotFound
    );

    // entry counts MUST exclude SECRET/private AND its application/json kind AND its links to alpha!
    let ent = entry(&web, &reader, 4096, true, Some(&allowed));
    assert_eq!(ent.total_documents, 2);
    assert!(ent.kind_counts.iter().all(|k| k.kind != "application/json"));
    let alpha_ep = ent
        .entry_points
        .iter()
        .find(|e| e.doc_id == "T875/alpha")
        .unwrap();
    assert_eq!(
        alpha_ep.links_in, 1,
        "unauthorized edge SECRET/private -> T875/alpha must not affect links_in count"
    );
    assert_eq!(
        alpha_ep.links_out, 0,
        "unauthorized edge T875/alpha -> SECRET/private must not affect links_out count"
    );

    // list total_matching and items exclude unauthorized id
    let ls = list(
        &web,
        &reader,
        &ListFilter {
            kind_or_area: None,
            include_cold: true,
            include_superseded: true,
        },
        None,
        4096,
        Some(&allowed),
    );
    assert!(ls.items.iter().all(|i| i.doc_id != "SECRET/private"));
    assert_eq!(ls.total_matching, 3); // alpha v1, alpha v2, beta v1

    // outline & read_address on unauthorized id -> NotFound
    assert_eq!(
        outline(
            &web,
            &reader,
            "SECRET/private",
            None,
            None,
            512,
            Some(&allowed)
        )
        .stop_reason,
        StopReason::NotFound
    );
    assert_eq!(
        read_address(
            &web,
            &mut reader,
            "SECRET/private",
            512,
            Some(&allowed),
            None,
            &Limits::default()
        )
        .stop_reason,
        StopReason::NotFound
    );

    // search_atlas for a secret-only phrase returns 0 hits & total_matching == 0
    let sr_secret = search_atlas(
        &web,
        &mut reader,
        b"secret-only-token-9999",
        &SearchOptions::default(),
        Some(&allowed),
        None,
        &Limits::default(),
    );
    assert_eq!(sr_secret.total_matching, 0);
    assert!(sr_secret.hits.is_empty());

    // search_atlas for shared phrase excludes SECRET/private from both hits and total_matching
    let sr_shared = search_atlas(
        &web,
        &mut reader,
        b"atlas-unique-finding",
        &SearchOptions::default(),
        Some(&allowed),
        None,
        &Limits::default(),
    );
    assert_eq!(sr_shared.total_matching, 2);
    assert!(sr_shared.hits.iter().all(|h| h.doc_id != "SECRET/private"));

    // links & backlinks exclude unauthorized edges from both items and total_matching!
    let bl = backlinks(&web, &reader, "T875/alpha", None, None, 512, Some(&allowed));
    assert_eq!(bl.total_matching, 1);
    assert_eq!(bl.items[0].from_id, "T875/beta");
    let lk = links(&web, &reader, "T875/alpha", None, None, 512, Some(&allowed));
    assert_eq!(lk.total_matching, 0);
    assert!(lk.items.is_empty());
}

#[test]
fn index_web_default_profile_outline_matches_full_and_shrinks_composition() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let reader = PackReader::from_flat(&flat).unwrap();
    let web_default = IndexWeb::rebuild_with_options(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexBuildOptions {
            profile: IndexProfile::Default,
            strict: true,
        },
    )
    .expect("default rebuild");
    let web_full = IndexWeb::rebuild_with_options(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexBuildOptions {
            profile: IndexProfile::Full,
            strict: true,
        },
    )
    .expect("full rebuild");

    assert!(web_default.complete);
    assert!(web_full.complete);
    assert!(
        web_default.composition.len() < web_full.composition.len(),
        "Default profile must materialize HEAD-only composition ({} < {})",
        web_default.composition.len(),
        web_full.composition.len()
    );
    assert!(
        !web_default.version_changes.is_empty(),
        "Default profile must populate compact version_changes deltas"
    );
    assert!(
        web_default.table_byte_sizes().total_bytes < web_full.table_byte_sizes().total_bytes,
        "Default profile logical index must be smaller than Full profile"
    );

    // outline(doc, Some("v1")) must return identical changed_since markers under Default & Full!
    let out_def = outline(
        &web_default,
        &reader,
        "T875/alpha",
        Some("v1"),
        None,
        4096,
        None,
    );
    let out_full = outline(
        &web_full,
        &reader,
        "T875/alpha",
        Some("v1"),
        None,
        4096,
        None,
    );
    assert_eq!(out_def.stop_reason, StopReason::Complete);
    assert_eq!(out_def.entries, out_full.entries);
    assert_eq!(out_def.changed_count, out_full.changed_count);
    assert!(out_def.changed_count >= 1);
}

/// T876 AC2 fix 1: Unknown or unresolvable `#fragment` (`#h-...`, `#^...`, out-of-range `#cN`,
/// invalid `#b...`) MUST return `StopReason::NotFound` and empty bytes — NEVER the whole document.
#[test]
fn atlas_unknown_fragment_returns_not_found_never_whole_doc() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();

    for bad_addr in [
        "T875/alpha@v2#h-nonexistent",
        "T875/alpha@v2#^missing-block",
        "T875/alpha@v2#s9999",
        "T875/alpha@v2#b9999",
        "T875/alpha@v2#c9999",
        "T875/alpha@v2#cnotanumber",
        "T875/alpha@v2#b100..50",
        "T875/alpha@v2#b999999..1000005",
        "T875/alpha@v2#bfoo..bar",
        "T875/alpha@v2#unknown",
    ] {
        let res = read_address(
            &web,
            &mut reader,
            bad_addr,
            4096,
            None,
            None,
            &Limits::default(),
        );
        assert_eq!(
            res.stop_reason,
            StopReason::NotFound,
            "address {bad_addr} must return NotFound, got {:?}",
            res.stop_reason
        );
        assert!(
            res.bytes.is_empty(),
            "address {bad_addr} must return empty bytes, never whole doc"
        );
    }
}

/// T876 AC2 fix 2: Failed underlying pack reads (`Corrupt`, `ExternalNeeded`, etc.) in `lookup`
/// and `read_address` MUST return `StopReason::Error` with `error: Some(...)` — NEVER `Complete`.
#[test]
fn atlas_failed_read_returns_error_never_empty_complete() {
    let (mut tables, _flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    // Corrupt every block's compressed payload so decompression / block SHA-256 fails!
    for blk in &mut tables.blocks {
        if let Some(last) = blk.data.last_mut() {
            *last ^= 0xFF;
        }
    }
    let mut corrupt_reader = PackReader::from_tables(tables).unwrap();

    let lk = lookup(
        &web,
        &mut corrupt_reader,
        "T875/alpha",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(lk.stop_reason, StopReason::Error);
    assert!(lk.error.is_some());
    assert!(lk.body.is_empty());

    let ra = read_address(
        &web,
        &mut corrupt_reader,
        "T875/alpha@v2",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(ra.stop_reason, StopReason::Error);
    assert!(ra.error.is_some());
    assert!(ra.bytes.is_empty());
}

/// T876 AC2 fix 3: `search_atlas` MUST return `StopReason::Error` when `reader.search` or hit
/// reads fail — NEVER swallow errors into 0 hits marked `Complete`.
#[test]
fn atlas_search_reader_failure_returns_error_never_empty_complete() {
    let (mut tables, _flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    for blk in &mut tables.blocks {
        if let Some(last) = blk.data.last_mut() {
            *last ^= 0xFF;
        }
    }
    let mut corrupt_reader = PackReader::from_tables(tables).unwrap();

    let sr = search_atlas(
        &web,
        &mut corrupt_reader,
        b"atlas-unique-finding",
        &SearchOptions::default(),
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(sr.stop_reason, StopReason::Error);
    assert!(sr.error.is_some());
}

/// T876 AC2 fix 4: `IndexWeb::rebuild` MUST NOT silently skip unreadable objects — it records
/// them explicitly in `skipped` with `complete == false` (surfaced via `index_complete == false`
/// on Atlas results), and `IndexWeb::rebuild_strict` fails immediately with an error.
#[test]
fn index_web_rebuild_surfaces_skipped_objects_and_strict_fails() {
    let mut b = PackBuilder::new(PackOptions::live());
    b.add_version(
        "T875",
        "local-doc",
        "v1",
        None,
        "text/markdown",
        b"Local packed content.\n".to_vec(),
    );
    let ext_body = b"External-only payload requiring Source to read.\n".to_vec();
    let ext_sha = b.add_external_object("blob", b"ext-doc-1".to_vec(), ext_body.clone());
    b.add_manifest_row(ManifestRow {
        task: "T875".into(),
        slug: "ext-doc".into(),
        version_uid: "v1".to_string(),
        parent_version_uid: None,
        mime: "text/markdown".into(),
        sha256: ext_sha,
        byte_size: ext_body.len() as u64,
        cold: false,
    });
    let (tables, _) = b.build_tables().unwrap();

    // Non-strict rebuild without Source: records skipped object explicitly, marks complete=false!
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    assert!(
        !web.complete,
        "rebuild with skipped object must set complete=false"
    );
    assert_eq!(web.skipped.len(), 1);
    assert_eq!(web.skipped[0].object_sha256, ext_sha);

    let mut reader = PackReader::from_tables(tables.clone()).unwrap();
    // Every Atlas result surfaces index_complete == false!
    let ent = entry(&web, &reader, 4096, false, None);
    assert!(!ent.index_complete);
    let ls = list(&web, &reader, &ListFilter::default(), None, 4096, None);
    assert!(!ls.index_complete);
    let out = outline(&web, &reader, "T875/local-doc", None, None, 4096, None);
    assert!(!out.index_complete);

    let lk_ext = lookup(
        &web,
        &mut reader,
        "T875/ext-doc",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(lk_ext.stop_reason, StopReason::Error);
    assert!(!lk_ext.index_complete);
    assert!(lk_ext.error.is_some());

    // Strict rebuild without Source MUST return Err!
    let strict_res = IndexWeb::rebuild_strict(
        &tables,
        &[],
        None,
        &Limits::default(),
        IndexProfile::Default,
    );
    assert!(
        matches!(strict_res, Err(PackError::ExternalSourceMissing { .. })),
        "rebuild_strict must fail when an object is unreadable, got {:?}",
        strict_res.err()
    );
}

/// T876 AC2 fix 5: `outline` with an unknown `since_version` MUST return `StopReason::NotFound`
/// (with an explicit error), NEVER `StopReason::Complete` with `changed_count == 0`. Under
/// `IndexProfile::Minimal` (no `version_changes` / historical composition), diffing against a
/// historical version returns `StopReason::Error`, NEVER silent 0 changed.
#[test]
fn atlas_outline_unknown_since_version_returns_not_found_never_zero_changed() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let reader = PackReader::from_flat(&flat).unwrap();
    let web_def = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    // Unknown since_version -> StopReason::NotFound + explicit error
    let out_unknown = outline(
        &web_def,
        &reader,
        "T875/alpha",
        Some("v999-nonexistent"),
        None,
        4096,
        None,
    );
    assert_eq!(out_unknown.stop_reason, StopReason::NotFound);
    assert!(out_unknown.error.is_some());
    assert!(out_unknown.entries.is_empty());
    assert_eq!(out_unknown.changed_count, 0);

    // Same version (diff head against itself) genuinely returns Complete with 0 changed
    let out_same = outline(
        &web_def,
        &reader,
        "T875/alpha",
        Some("v2"),
        None,
        4096,
        None,
    );
    assert_eq!(out_same.stop_reason, StopReason::Complete);
    assert!(out_same.error.is_none());
    assert_eq!(out_same.changed_count, 0);

    // Minimal profile lacks version_changes and historical composition -> Error, never 0 changed!
    let web_min = IndexWeb::rebuild_strict(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexProfile::Minimal,
    )
    .unwrap();
    let out_min = outline(
        &web_min,
        &reader,
        "T875/alpha",
        Some("v1"),
        None,
        4096,
        None,
    );
    assert_eq!(out_min.stop_reason, StopReason::Error);
    assert!(out_min.error.is_some());
}

/// T876 AC2 fix 6: A bare slug shared by two tasks MUST return `StopReason::Ambiguous` with
/// explicit candidates across `lookup`, `outline`, and `read_address` — NEVER silently return
/// the first task's document as `Complete`.
#[test]
fn atlas_ambiguous_bare_slug_returns_ambiguous_across_lookup_outline_and_read() {
    let mut b = PackBuilder::new(PackOptions::live());
    b.add_version(
        "TASK_A",
        "shared-spec",
        "v1",
        None,
        "text/markdown",
        b"# Task A shared spec body\n".to_vec(),
    );
    b.add_version(
        "TASK_B",
        "shared-spec",
        "v1",
        None,
        "text/markdown",
        b"# Task B shared spec body\n".to_vec(),
    );
    let (tables, _) = b.build_tables().unwrap();
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_tables(tables).unwrap();

    // Bare slug across all three entry points -> StopReason::Ambiguous with BOTH candidates!
    let lk = lookup(
        &web,
        &mut reader,
        "shared-spec",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(lk.stop_reason, StopReason::Ambiguous);
    assert_eq!(
        lk.ambiguous_candidates,
        vec![
            "TASK_A/shared-spec".to_string(),
            "TASK_B/shared-spec".to_string()
        ]
    );
    assert!(lk.body.is_empty());

    let out = outline(&web, &reader, "shared-spec", None, None, 4096, None);
    assert_eq!(out.stop_reason, StopReason::Ambiguous);
    assert_eq!(
        out.ambiguous_candidates,
        vec![
            "TASK_A/shared-spec".to_string(),
            "TASK_B/shared-spec".to_string()
        ]
    );

    let ra = read_address(
        &web,
        &mut reader,
        "shared-spec",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(ra.stop_reason, StopReason::Ambiguous);
    assert_eq!(
        ra.ambiguous_candidates,
        vec![
            "TASK_A/shared-spec".to_string(),
            "TASK_B/shared-spec".to_string()
        ]
    );

    let ra_ver = read_address(
        &web,
        &mut reader,
        "shared-spec@v1",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(ra_ver.stop_reason, StopReason::Ambiguous);
    assert_eq!(
        ra_ver.ambiguous_candidates,
        vec![
            "TASK_A/shared-spec@v1".to_string(),
            "TASK_B/shared-spec@v1".to_string()
        ]
    );

    // Qualified `<task>/<slug>` resolves cleanly as Complete
    let lk_q = lookup(
        &web,
        &mut reader,
        "TASK_B/shared-spec",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(lk_q.stop_reason, StopReason::Complete);
    assert_eq!(lk_q.body, b"# Task B shared spec body\n");

    // When `allowed_ids` permits only TASK_A/shared-spec, bare slug resolves uniquely without leaking TASK_B!
    let mut only_a = HashSet::new();
    only_a.insert("TASK_A/shared-spec".to_string());
    let lk_a = lookup(
        &web,
        &mut reader,
        "shared-spec",
        4096,
        Some(&only_a),
        None,
        &Limits::default(),
    );
    assert_eq!(lk_a.stop_reason, StopReason::Complete);
    assert_eq!(lk_a.body, b"# Task A shared spec body\n");
}

/// T876 AC2 fix 7: A corrupt/failing `object_row` lookup in the historical `#cN` fallback MUST
/// return `StopReason::Error` with an explicit message — NEVER `StopReason::NotFound`.
#[test]
fn atlas_corrupt_object_row_in_historical_chunk_fallback_returns_error_never_not_found() {
    let (tables, flat, host_refs, sha1_v1, _) = build_atlas_fixture();
    // Default profile indexes HEAD only in composition, so `T875/alpha@v1#c0` uses the fallback!
    let web = IndexWeb::rebuild_strict(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexProfile::Default,
    )
    .unwrap();
    assert!(
        !web.composition.iter().any(|c| c.object_sha256 == sha1_v1),
        "v1 must not be in Default composition so #c0 exercises the historical fallback"
    );

    // 1. Healthy historical fallback succeeds for #c0 and returns NotFound for out-of-range #c999
    let mut healthy = PackReader::from_flat_owned(flat.clone()).unwrap();
    let ok_res = read_address(
        &web,
        &mut healthy,
        "T875/alpha@v1#c0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(ok_res.stop_reason, StopReason::Complete);
    assert!(!ok_res.bytes.is_empty());

    let oob_res = read_address(
        &web,
        &mut healthy,
        "T875/alpha@v1#c999",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(oob_res.stop_reason, StopReason::NotFound);

    // 2. Failing `object_row` page decode (e.g. corrupt/limit failure on paged object table)
    //    MUST return StopReason::Error, NEVER StopReason::NotFound!
    let mut failing_page = PackReader::from_flat_owned(flat).unwrap();
    failing_page.reset_decode_cache();
    failing_page.limits.max_total_alloc = 1;
    let err_res = read_address(
        &web,
        &mut failing_page,
        "T875/alpha@v1#c0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(
        err_res.stop_reason,
        StopReason::Error,
        "failing object_row in historical #cN fallback must return Error, got {:?}",
        err_res.stop_reason
    );
    assert!(err_res.error.is_some());
    assert!(err_res.bytes.is_empty());
}

/// T875 / T876: Real written, decoded, full-column compact in-pack `IndexWeb` round-trip.
/// Writes the encoded index into a real flat pack (`meta["index_web/1"]`), reads it back via
/// `IndexWeb::decode_compact`, verifies 100% struct equality (zero dropped columns across all
/// 9 tables), and verifies every Atlas map call produces identical answers from the decoded index.
#[test]
fn index_web_compact_in_pack_roundtrip_full_columns_and_answers_all_queries() {
    let (tables, _flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild_strict(
        &tables,
        &host_refs,
        None,
        &Limits::default(),
        IndexProfile::Default,
    )
    .unwrap();

    // 1. Standalone compact round-trip (pack_object_shas = None)
    let standalone_bytes = web.encode_compact(None).expect("encode standalone compact");
    let decoded_standalone = IndexWeb::decode_compact(
        &standalone_bytes,
        &web.pack_digest,
        None,
        &Limits::default(),
    )
    .expect("decode standalone compact");
    assert_eq!(
        decoded_standalone, web,
        "standalone compact decode must preserve every single column of all 9 tables"
    );

    // 2. Real in-pack storage via library path: attach_index_web -> flat pack -> PackReader::load_index_web!
    let pack_shas: Vec<[u8; 32]> = tables.objects.iter().map(|o| o.sha256).collect();
    let embedded_bytes = web
        .encode_compact(Some(&pack_shas))
        .expect("encode in-pack compact");
    assert!(embedded_bytes.len() <= standalone_bytes.len());

    let mut tables_with_idx = tables.clone();
    tables_with_idx
        .attach_index_web(&web)
        .expect("attach digest-bound index_web/1");
    assert_eq!(
        tables_with_idx.pack_digest(),
        web.pack_digest,
        "pack_digest must remain invariant when index_web/1 is embedded"
    );
    assert_eq!(
        tables_with_idx
            .load_index_web(&Limits::default())
            .expect("load_index_web from PackTables"),
        Some(web.clone())
    );
    let flat_with_idx = tables_with_idx
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .expect("write flat pack with embedded index_web/1");

    let mut reader = PackReader::from_flat_owned(flat_with_idx).expect("open flat pack");
    assert_eq!(reader.pack_digest(), web.pack_digest);
    let decoded = reader
        .load_index_web()
        .expect("load embedded index_web/1")
        .expect("index_web/1 present in pack meta");
    assert_eq!(
        decoded, web,
        "in-pack decoded IndexWeb must equal original across every column"
    );

    // 3. Answer every Atlas query from the decoded in-pack IndexWeb and assert exact equality!
    assert_eq!(
        entry(&decoded, &reader, 4096, false, None),
        entry(&web, &reader, 4096, false, None)
    );
    assert_eq!(
        list(&decoded, &reader, &ListFilter::default(), None, 4096, None),
        list(&web, &reader, &ListFilter::default(), None, 4096, None)
    );
    assert_eq!(
        outline(
            &decoded,
            &reader,
            "T875/alpha",
            Some("v1"),
            None,
            4096,
            None
        ),
        outline(&web, &reader, "T875/alpha", Some("v1"), None, 4096, None)
    );
    assert_eq!(
        backlinks(&decoded, &reader, "T875/alpha", None, None, 4096, None),
        backlinks(&web, &reader, "T875/alpha", None, None, 4096, None)
    );
    assert_eq!(
        links(&decoded, &reader, "T875/beta", None, None, 4096, None),
        links(&web, &reader, "T875/beta", None, None, 4096, None)
    );
    assert_eq!(
        corpus_map(&decoded, &reader, 4096, false, None),
        corpus_map(&web, &reader, 4096, false, None)
    );

    let mut reader_ref = PackReader::from_tables(tables).unwrap();
    assert_eq!(
        lookup(
            &decoded,
            &mut reader,
            "T875/alpha",
            4096,
            None,
            None,
            &Limits::default()
        ),
        lookup(
            &web,
            &mut reader_ref,
            "T875/alpha",
            4096,
            None,
            None,
            &Limits::default()
        )
    );
    assert_eq!(
        read_address(
            &decoded,
            &mut reader,
            "T875/alpha@v2#c0",
            4096,
            None,
            None,
            &Limits::default()
        ),
        read_address(
            &web,
            &mut reader_ref,
            "T875/alpha@v2#c0",
            4096,
            None,
            None,
            &Limits::default()
        )
    );
    assert_eq!(
        search_atlas(
            &decoded,
            &mut reader,
            b"atlas-unique-finding",
            &SearchOptions::default(),
            None,
            None,
            &Limits::default()
        ),
        search_atlas(
            &web,
            &mut reader_ref,
            b"atlas-unique-finding",
            &SearchOptions::default(),
            None,
            None,
            &Limits::default()
        )
    );
}

/// T876 AC1: Whole-corpus map fits a stated budget and degrades cleanly by level:
/// `Sections` -> `Documents` -> `Summary`, honoring `include_cold` and `allowed_ids`.
#[test]
fn atlas_corpus_map_fits_budget_and_degrades_by_level() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let reader = PackReader::from_flat(&flat).unwrap();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    // 1. Generous budget -> Sections level (all visible docs + all chunk sections)
    let m_sec = corpus_map(&web, &reader, 4096, false, None);
    assert_eq!(m_sec.level, MapLevel::Sections);
    assert!(!m_sec.degraded);
    assert_eq!(m_sec.stop_reason, StopReason::Complete);
    assert_eq!(m_sec.total_documents, 3); // cold excluded by default
    assert!(m_sec.tokens_used <= 4096);
    assert!(m_sec.documents.iter().any(|d| !d.sections.is_empty()));

    // 2. Budget strictly between docs-only cost and sections cost -> degrades to Documents level
    let docs_budget = m_sec.tokens_used - 1;
    let m_doc = corpus_map(&web, &reader, docs_budget, false, None);
    assert_eq!(m_doc.level, MapLevel::Documents);
    assert!(m_doc.degraded);
    assert_eq!(m_doc.stop_reason, StopReason::Complete);
    assert_eq!(m_doc.documents.len(), 3);
    assert!(m_doc.documents.iter().all(|d| d.sections.is_empty()));
    assert!(m_doc.tokens_used <= docs_budget);

    // 3. Tight budget strictly below docs-only cost -> degrades to Summary level inside budget
    let summary_budget = m_doc.tokens_used.saturating_sub(1).max(16);
    let m_sum = corpus_map(&web, &reader, summary_budget, false, None);
    assert_eq!(m_sum.level, MapLevel::Summary);
    assert!(m_sum.degraded);
    assert!(m_sum.tokens_used <= summary_budget);

    // 4. Cold inclusion increases document count from 3 to 4
    let m_cold = corpus_map(&web, &reader, 4096, true, None);
    assert_eq!(m_cold.total_documents, 4);
}

/// T876 AC2: `read_address` returns exact bytes and exact SHA-256 for any document, section
/// (`#cN`, `#sN`), heading (`#h-<slug>`), or block (`#^<block_id>`, `#b<idx>`, `#b<start>..<end>`)
/// address, and returns `NotFound` for nonexistent fragments.
#[test]
fn atlas_read_address_resolves_document_section_heading_and_block_with_sha256() {
    let body_str = "# Architecture Overview\n\n## Storage Engine\nPacked chunks live in solid blocks. ^storage-note\n\n## Query Layer\nIndexWeb resolves addresses deterministically.\n";
    let body_bytes = body_str.as_bytes().to_vec();
    let doc_sha = sha256_bytes(&body_bytes);

    let mut b = PackBuilder::new(PackOptions::live());
    b.add_version(
        "T876",
        "arch",
        "v1",
        None,
        "text/markdown",
        body_bytes.clone(),
    );
    let (tables, _) = b.build_tables().unwrap();
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_tables(tables).unwrap();

    // 1. Document address
    let r_doc = read_address(
        &web,
        &mut reader,
        "T876/arch@v1",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_doc.stop_reason, StopReason::Complete);
    assert_eq!(r_doc.bytes, body_bytes);
    assert_eq!(r_doc.sha256, Some(doc_sha));
    assert_eq!(r_doc.doc_sha256, Some(doc_sha));

    // 2. Section address (`#c0` chunk and `#s0` LMD section)
    let r_chunk = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#c0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_chunk.stop_reason, StopReason::Complete);
    assert!(!r_chunk.bytes.is_empty());
    assert_eq!(r_chunk.sha256, Some(sha256_bytes(&r_chunk.bytes)));
    assert_eq!(r_chunk.doc_sha256, Some(doc_sha));

    let r_sec = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#s0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_sec.stop_reason, StopReason::Complete);
    assert!(!r_sec.bytes.is_empty());
    assert_eq!(r_sec.sha256, Some(sha256_bytes(&r_sec.bytes)));

    // 3. Heading address (`#h-storage-engine` and `#h-query-layer`)
    let r_h1 = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#h-storage-engine",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_h1.stop_reason, StopReason::Complete);
    assert_eq!(
        std::str::from_utf8(&r_h1.bytes).unwrap(),
        "## Storage Engine\nPacked chunks live in solid blocks. ^storage-note\n\n"
    );
    assert_eq!(r_h1.sha256, Some(sha256_bytes(&r_h1.bytes)));
    assert_eq!(r_h1.doc_sha256, Some(doc_sha));

    let r_h2 = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#h-query-layer",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_h2.stop_reason, StopReason::Complete);
    assert_eq!(
        std::str::from_utf8(&r_h2.bytes).unwrap(),
        "## Query Layer\nIndexWeb resolves addresses deterministically.\n"
    );
    assert_eq!(r_h2.sha256, Some(sha256_bytes(&r_h2.bytes)));

    // 4. Block address (`#^storage-note`, `#b0` top-level block, `#b0..23` byte range)
    let r_bid = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#^storage-note",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_bid.stop_reason, StopReason::Complete);
    assert!(
        std::str::from_utf8(&r_bid.bytes)
            .unwrap()
            .contains("Packed chunks live in solid blocks.")
    );
    assert_eq!(r_bid.sha256, Some(sha256_bytes(&r_bid.bytes)));

    let r_b0 = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#b0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_b0.stop_reason, StopReason::Complete);
    assert_eq!(
        std::str::from_utf8(&r_b0.bytes).unwrap(),
        "# Architecture Overview\n"
    );
    assert_eq!(r_b0.sha256, Some(sha256_bytes(&r_b0.bytes)));

    let scanned = crate::lmd::scan(body_str);
    let blk_addr = format!("T876/arch@v1#{}", scanned.blocks[0].id);
    let r_bid_hash = read_address(
        &web,
        &mut reader,
        &blk_addr,
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_bid_hash.stop_reason, StopReason::Complete);
    assert_eq!(r_bid_hash.bytes, r_b0.bytes);
    assert_eq!(r_bid_hash.sha256, r_b0.sha256);

    let r_br = read_address(
        &web,
        &mut reader,
        "T876/arch@v1#b0..23",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(r_br.stop_reason, StopReason::Complete);
    assert_eq!(r_br.bytes, b"# Architecture Overview");
    assert_eq!(r_br.sha256, Some(sha256_bytes(b"# Architecture Overview")));
}

/// Fault A regression test (fails before fix):
/// - `pack_digest` must cover what the index indexes so embedding `index_web/1` does not
///   invalidate its own stamped digest.
/// - `repack_flat` must drop or rebuild `index_web/1` (never copy a stale index whose object
///   ordinals now point to different documents).
/// - Looking up every document after build + repack must return the exact right bytes.
#[test]
fn repack_flat_does_not_corrupt_in_pack_index_and_lookup_matches_every_document() {
    let mut b_opts = PackOptions::live();
    b_opts.embed_index_web = Some(IndexProfile::Default);
    let mut b = PackBuilder::new(b_opts);
    let mut expected_bodies: Vec<(String, String, Vec<u8>)> = Vec::new();
    for i in 0..10usize {
        let slug = format!("doc-{i}");
        let body = format!("# Document {i}\nOriginal v1 content for T1/{slug}.\n").into_bytes();
        b.add_version(
            "T1",
            slug.clone(),
            "v1",
            None,
            "text/markdown",
            body.clone(),
        );
        expected_bodies.push((format!("T1/{slug}"), "v1".to_string(), body));
    }
    let (tables_with_idx, _) = b.build_tables().expect("build initial tables with index");
    let (flat_with_idx, _) = b.build_flat().expect("build initial flat pack with index");
    let initial_reader = PackReader::from_flat(&flat_with_idx).expect("open initial flat");
    let web = initial_reader
        .load_index_web()
        .expect("load initial embedded index")
        .expect("builder with embed_index_web must embed index_web/1");

    // Stamped digest must match the pack that actually holds the index.
    assert_eq!(
        pack_digest(&tables_with_idx),
        web.pack_digest,
        "stamped pack_digest must match the pack that holds index_web/1"
    );
    assert_eq!(initial_reader.pack_digest(), web.pack_digest);

    // Repack with a new version of T1/doc-0 plus a new document T1/doc-10 so object ordinals shift.
    let doc0_v2 = b"# Document 0\nUpdated v2 content for T1/doc-0 after repack.\n".to_vec();
    let doc10_v1 = b"# Document 10\nNewly added document T1/doc-10 after repack.\n".to_vec();
    expected_bodies[0] = ("T1/doc-0".to_string(), "v2".to_string(), doc0_v2.clone());
    expected_bodies.push(("T1/doc-10".to_string(), "v1".to_string(), doc10_v1.clone()));

    let loose = vec![
        LooseObject {
            bytes: doc0_v2,
            aliases: vec![ManifestAlias {
                task: "T1".to_string(),
                slug: "doc-0".to_string(),
                version_uid: "v2".to_string(),
                parent_version_uid: Some("v1".to_string()),
                mime: "text/markdown".to_string(),
                cold: false,
            }],
        },
        LooseObject {
            bytes: doc10_v1,
            aliases: vec![ManifestAlias {
                task: "T1".to_string(),
                slug: "doc-10".to_string(),
                version_uid: "v1".to_string(),
                parent_version_uid: None,
                mime: "text/markdown".to_string(),
                cold: false,
            }],
        },
    ];

    // 1. Repack with default options (embed_index_web = None) MUST drop the stale index_web/1!
    let (repacked_dropped, _) = repack_flat(
        &flat_with_idx,
        &loose,
        PackOptions::live(),
        CodecRegistry::default(),
        None,
        &Limits::default(),
    )
    .expect("repack_flat drop");
    let mut dropped_reader =
        PackReader::from_flat_owned(repacked_dropped.clone()).expect("open dropped repack");
    assert!(
        dropped_reader.meta_get(INDEX_WEB_META_KEY).is_none(),
        "repack_flat with embed_index_web=None must drop stale index_web/1"
    );
    assert_eq!(
        dropped_reader.load_index_web().expect("load_index_web"),
        None
    );

    // Passing the old pack's IndexWeb to lookup/read_address/search_atlas on the new pack MUST error!
    let stale_lk = lookup(
        &web,
        &mut dropped_reader,
        "T1/doc-7",
        8192,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(stale_lk.stop_reason, StopReason::Error);
    assert!(stale_lk.error.is_some());
    assert!(stale_lk.body.is_empty());

    let stale_ra = read_address(
        &web,
        &mut dropped_reader,
        "T1/doc-7",
        8192,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(stale_ra.stop_reason, StopReason::Error);
    assert!(stale_ra.error.is_some());

    let stale_sr = search_atlas(
        &web,
        &mut dropped_reader,
        b"Document 7",
        &SearchOptions::default(),
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(stale_sr.stop_reason, StopReason::Error);
    assert!(stale_sr.error.is_some());

    // Manually transplanting the old index_web/1 into the repacked pack MUST be refused by every reader!
    let mut tampered_tables = PackTables::from_flat_bytes(
        &repacked_dropped,
        &CodecRegistry::default(),
        &Limits::default(),
    )
    .expect("open repacked tables");
    assert!(matches!(
        tampered_tables.attach_index_web(&web),
        Err(PackError::IndexDigestMismatch { .. })
    ));
    let old_blob = initial_reader
        .meta_get(INDEX_WEB_META_KEY)
        .expect("old blob")
        .to_vec();
    tampered_tables
        .meta
        .push((INDEX_WEB_META_KEY.to_string(), old_blob.clone()));
    assert!(matches!(
        tampered_tables.load_index_web(&Limits::default()),
        Err(PackError::IndexDigestMismatch { .. })
    ));
    let tampered_flat = tampered_tables
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .expect("serialize tampered flat");
    let tampered_reader = PackReader::from_flat_owned(tampered_flat).expect("open tampered flat");
    assert!(matches!(
        tampered_reader.load_index_web(),
        Err(PackError::IndexDigestMismatch { .. })
    ));
    assert!(matches!(
        IndexWeb::decode_compact(
            &old_blob,
            &tampered_reader.pack_digest(),
            Some(&tampered_reader.list_objects()),
            &Limits::default()
        ),
        Err(PackError::IndexDigestMismatch { .. })
    ));

    // 2. Repack with embed_index_web = Some(Default) MUST rebuild a freshly bound index_web/1!
    let mut repack_opts = PackOptions::live();
    repack_opts.embed_index_web = Some(IndexProfile::Default);
    let (repacked_flat, _) = repack_flat(
        &flat_with_idx,
        &loose,
        repack_opts,
        CodecRegistry::default(),
        None,
        &Limits::default(),
    )
    .expect("repack_flat rebuild");

    let mut repacked_reader =
        PackReader::from_flat_owned(repacked_flat).expect("open repacked flat");
    let repacked_web = repacked_reader
        .load_index_web()
        .expect("load freshly rebuilt embedded index_web/1")
        .expect("repack with embed_index_web=Some must embed fresh index_web/1");
    assert_eq!(repacked_web.pack_digest, repacked_reader.pack_digest());
    assert_ne!(repacked_web.pack_digest, web.pack_digest);

    for (doc_id, expected_ver, expected_body) in &expected_bodies {
        let lk = lookup(
            &repacked_web,
            &mut repacked_reader,
            doc_id,
            8192,
            None,
            None,
            &Limits::default(),
        );
        assert_eq!(
            lk.stop_reason,
            StopReason::Complete,
            "lookup {doc_id} after repack failed: {:?}",
            lk.error
        );
        assert_eq!(
            lk.version_uid.as_deref(),
            Some(expected_ver.as_str()),
            "lookup {doc_id} returned wrong version"
        );
        assert_eq!(
            lk.body, *expected_body,
            "lookup {doc_id} returned wrong document bytes after repack"
        );
    }
}

/// Fault B regression test (fails before fix):
/// `read_address` on LMD section IDs must follow `crate::lmd::scan(text).sections` rules
/// (LF-only splitting, `~n` duplicate suffixes, `# ` headings inside `## ` sections, `## ` lines
/// inside code fences, and Unicode `\p{L}\p{N}` slugging).
#[test]
fn atlas_read_address_matches_lmd_sections_including_duplicates_h1_fences_and_lf_rules() {
    let tricky_doc = concat!(
        "# Top Title\n\n",
        "Preamble text.\n\n",
        "## Notes\nFirst notes body.\n\n",
        "## Notes\nSecond duplicate notes body.\n\n",
        "## Notes\nThird duplicate notes body.\n\n",
        "## Before H1\nText before an H1.\n\n",
        "# Mid-Document H1\nStill inside h-before-h1 per lmd::sections().\n\n",
        "## Fenced Example\n```markdown\n## Inside Fence\nCode body.\n```\n\n",
        "## Cafe\u{0301} & Lone\rCR\nUnicode combining mark and lone CR in heading.\n",
    );
    let direct_h2_doc = "## Direct Start\nNo s0 preamble here.\n\n## Second\nTail.\n";

    let mut b = PackBuilder::new(PackOptions::live());
    b.add_version(
        "T876",
        "tricky",
        "v1",
        None,
        "text/markdown",
        tricky_doc.as_bytes().to_vec(),
    );
    b.add_version(
        "T876",
        "direct",
        "v1",
        None,
        "text/markdown",
        direct_h2_doc.as_bytes().to_vec(),
    );
    let (tables, _) = b.build_tables().unwrap();
    let web = IndexWeb::rebuild(&tables, &[], None, &Limits::default()).unwrap();
    let mut reader = PackReader::from_tables(tables).unwrap();

    for (doc_id, text) in [("T876/tricky", tricky_doc), ("T876/direct", direct_h2_doc)] {
        let scanned = crate::lmd::scan(text);
        assert!(!scanned.sections.is_empty());
        for sec in &scanned.sections {
            let addr = format!("{doc_id}#{}", sec.id);
            let res = read_address(
                &web,
                &mut reader,
                &addr,
                65_536,
                None,
                None,
                &Limits::default(),
            );
            let expected = &text.as_bytes()[sec.span.clone()];
            assert_eq!(
                res.stop_reason,
                StopReason::Complete,
                "section {addr} must return Complete, got {:?}",
                res.stop_reason
            );
            assert_eq!(
                res.bytes, expected,
                "section {addr} bytes must match lmd::scan().sections span exactly"
            );
            assert_eq!(
                res.sha256,
                Some(sha256_bytes(expected)),
                "section {addr} sha256 mismatch"
            );
        }
    }

    // Document starting directly with `## ` has no `s0` preamble section.
    let missing_s0 = read_address(
        &web,
        &mut reader,
        "T876/direct#s0",
        4096,
        None,
        None,
        &Limits::default(),
    );
    assert_eq!(missing_s0.stop_reason, StopReason::NotFound);
}

/// Fault F regression test (fails before fix):
/// A tiny hostile compact index blob (~162 bytes compressed) that clones a 4 KiB doc_id across
/// tens of thousands of `refs` edges must be charged against `Limits::max_total_alloc` and
/// rejected with `PackError::AllocationLimitExceeded`.
#[test]
fn index_web_decode_compact_rejects_hostile_ref_amplification_bomb() {
    use crate::pack::error::{encode_len_prefixed, encode_varint_u32, encode_varint_u64};
    use std::io::Cursor;

    let mut payload = Vec::new();
    // 0. skipped = 0
    encode_varint_u32(0, &mut payload);
    // 1. extra_shas = 1, str_dict = 1 ("x")
    encode_varint_u32(1, &mut payload);
    payload.extend_from_slice(&[0x11; 32]);
    encode_varint_u32(1, &mut payload);
    encode_len_prefixed(b"x", &mut payload);
    // 2. documents = 1 with a 4096-byte doc_id
    let big_doc_id = vec![b'a'; 4096];
    encode_varint_u32(1, &mut payload);
    encode_len_prefixed(&big_doc_id, &mut payload);
    encode_varint_u32(0, &mut payload); // task idx
    payload.push(1); // non-canonical slug
    encode_len_prefixed(b"s", &mut payload);
    encode_varint_u32(0, &mut payload); // kind idx
    encode_varint_u32(0, &mut payload); // mime idx
    encode_len_prefixed(b"v1", &mut payload);
    encode_varint_u32(0, &mut payload); // head_sha idx
    encode_varint_u64(1, &mut payload); // head_size
    encode_varint_u32(1, &mut payload); // version_count
    payload.push(0); // cold
    encode_varint_u32(0, &mut payload); // links_in
    encode_varint_u32(0, &mut payload); // links_out
    encode_varint_u32(0, &mut payload); // updated_rank
    // extra_docs = 0
    encode_varint_u32(0, &mut payload);
    // 3. versions = 0
    encode_varint_u32(0, &mut payload);
    // 4. composition = 0
    encode_varint_u32(0, &mut payload);
    // 5. version_changes = 0
    encode_varint_u32(0, &mut payload);
    // 6. blocks = 0
    encode_varint_u32(0, &mut payload);
    // 7. refs = 80_000 edges cloning big_doc_id twice per edge (~655 MB of String clones!)
    let n_refs = 80_000u32;
    encode_varint_u32(n_refs, &mut payload);
    for _ in 0..n_refs {
        encode_varint_u32(0, &mut payload); // from delta = 0 -> doc 0
        encode_varint_u32(0, &mut payload); // to = doc 0
        encode_varint_u32(0, &mut payload); // kind = str 0
    }
    // 8. identifiers = 0, 9. ident_refs = 0, 10. search_index = 0
    encode_varint_u32(0, &mut payload);
    encode_varint_u32(0, &mut payload);
    encode_varint_u32(0, &mut payload);

    let compressed = zstd::encode_all(Cursor::new(&payload), 19).expect("compress hostile bomb");
    let digest = [0x42u8; 32];
    let mut blob = Vec::with_capacity(46 + compressed.len());
    blob.extend_from_slice(b"LTXIDX1\0");
    blob.extend_from_slice(&digest);
    blob.push(1); // Default profile
    blob.push(1); // complete = true
    blob.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    blob.extend_from_slice(&compressed);

    assert!(
        blob.len() < 512,
        "hostile index bomb should compress under 512 bytes, got {}",
        blob.len()
    );

    let tight_limits = Limits {
        max_total_alloc: 4 * 1024 * 1024,
        ..Limits::default()
    };
    let res_tight = IndexWeb::decode_compact(&blob, &digest, None, &tight_limits);
    assert!(
        matches!(res_tight, Err(PackError::AllocationLimitExceeded(_))),
        "hostile ref bomb must be rejected under tight max_total_alloc, got {:?}",
        res_tight.err()
    );

    let res_default = IndexWeb::decode_compact(&blob, &digest, None, &Limits::default());
    assert!(
        matches!(res_default, Err(PackError::AllocationLimitExceeded(_))),
        "hostile 655 MB ref bomb must be rejected under Limits::default(), got {:?}",
        res_default.err()
    );
}

/// Fault G regression test (fails before fix):
/// `links` and `backlinks` of a nonexistent (or unauthorized) document must return
/// `StopReason::NotFound`, never `StopReason::Complete` with 0 items.
#[test]
fn atlas_links_and_backlinks_of_nonexistent_document_return_not_found() {
    let (tables, flat, host_refs, _, _) = build_atlas_fixture();
    let reader = PackReader::from_flat(&flat).unwrap();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    let missing_out = links(
        &web,
        &reader,
        "T875/nonexistent-doc",
        None,
        None,
        4096,
        None,
    );
    assert_eq!(missing_out.stop_reason, StopReason::NotFound);
    assert_eq!(missing_out.total_matching, 0);
    assert!(missing_out.items.is_empty());

    let missing_in = backlinks(
        &web,
        &reader,
        "T875/nonexistent-doc",
        None,
        None,
        4096,
        None,
    );
    assert_eq!(missing_in.stop_reason, StopReason::NotFound);
    assert_eq!(missing_in.total_matching, 0);
    assert!(missing_in.items.is_empty());

    // Unauthorized document must also return NotFound (never Complete with 0)
    let mut allowed = HashSet::new();
    allowed.insert("T875/alpha".to_string());
    let unauth_out = links(
        &web,
        &reader,
        "SECRET/private",
        None,
        None,
        4096,
        Some(&allowed),
    );
    assert_eq!(unauth_out.stop_reason, StopReason::NotFound);
    let unauth_in = backlinks(
        &web,
        &reader,
        "SECRET/private",
        None,
        None,
        4096,
        Some(&allowed),
    );
    assert_eq!(unauth_in.stop_reason, StopReason::NotFound);
}
