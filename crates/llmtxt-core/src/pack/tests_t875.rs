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
    let ent_default = entry(&web, 4096, false, None);
    assert_eq!(ent_default.stop_reason, StopReason::Complete);
    assert_eq!(ent_default.total_documents, 3); // alpha, beta, private (cold excluded!)
    let ent_cold = entry(&web, 4096, true, None);
    assert_eq!(ent_cold.total_documents, 4);
    let ent_tiny = entry(&web, 1, false, None);
    assert_eq!(ent_tiny.stop_reason, StopReason::BudgetLimit);

    // 3. list() marks superseded, excludes cold unless asked, paginates with cursor under budget
    let ls_in_force = list(&web, &ListFilter::default(), None, 4096, None);
    assert_eq!(ls_in_force.stop_reason, StopReason::Complete);
    assert!(ls_in_force.items.iter().all(|i| !i.superseded && !i.cold));

    let ls_all = list(
        &web,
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
        let page = list(&web, &ListFilter::default(), cur.as_deref(), 20, None);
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
    let out = outline(&web, "T875/alpha", Some("v1"), None, 4096, None);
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
    let bl = backlinks(&web, "T875/alpha", Some("depends"), None, 512, None);
    assert_eq!(bl.total_matching, 2); // beta + private
    let lk_out = links(&web, "T875/beta", None, None, 512, None);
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
    let ent = entry(&web, 4096, true, Some(&allowed));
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
        outline(&web, "SECRET/private", None, None, 512, Some(&allowed)).stop_reason,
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
    let bl = backlinks(&web, "T875/alpha", None, None, 512, Some(&allowed));
    assert_eq!(bl.total_matching, 1);
    assert_eq!(bl.items[0].from_id, "T875/beta");
    let lk = links(&web, "T875/alpha", None, None, 512, Some(&allowed));
    assert_eq!(lk.total_matching, 0);
    assert!(lk.items.is_empty());
}

#[test]
fn index_web_default_profile_outline_matches_full_and_shrinks_composition() {
    let (tables, _flat, host_refs, _, _) = build_atlas_fixture();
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
    let out_def = outline(&web_default, "T875/alpha", Some("v1"), None, 4096, None);
    let out_full = outline(&web_full, "T875/alpha", Some("v1"), None, 4096, None);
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

    // Every Atlas result surfaces index_complete == false!
    let ent = entry(&web, 4096, false, None);
    assert!(!ent.index_complete);
    let ls = list(&web, &ListFilter::default(), None, 4096, None);
    assert!(!ls.index_complete);
    let out = outline(&web, "T875/local-doc", None, None, 4096, None);
    assert!(!out.index_complete);

    let mut reader = PackReader::from_tables(tables.clone()).unwrap();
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
    let (tables, _flat, host_refs, _, _) = build_atlas_fixture();
    let web_def = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    // Unknown since_version -> StopReason::NotFound + explicit error
    let out_unknown = outline(
        &web_def,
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
    let out_same = outline(&web_def, "T875/alpha", Some("v2"), None, 4096, None);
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
    let out_min = outline(&web_min, "T875/alpha", Some("v1"), None, 4096, None);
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

    let out = outline(&web, "shared-spec", None, None, 4096, None);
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
    let decoded_standalone = IndexWeb::decode_compact(&standalone_bytes, None, &Limits::default())
        .expect("decode standalone compact");
    assert_eq!(
        decoded_standalone, web,
        "standalone compact decode must preserve every single column of all 9 tables"
    );

    // 2. Real in-pack storage: embed compact IndexWeb inside pack meta["index_web/1"], write flat pack,
    //    open with PackReader::from_flat_owned, extract meta, decode with pack's object SHAs!
    let pack_shas: Vec<[u8; 32]> = tables.objects.iter().map(|o| o.sha256).collect();
    let embedded_bytes = web
        .encode_compact(Some(&pack_shas))
        .expect("encode in-pack compact");
    assert!(embedded_bytes.len() <= standalone_bytes.len());

    let mut tables_with_idx = tables.clone();
    tables_with_idx
        .meta
        .push((INDEX_WEB_META_KEY.to_string(), embedded_bytes));
    let flat_with_idx = tables_with_idx
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .expect("write flat pack with embedded index_web/1");

    let mut reader = PackReader::from_flat_owned(flat_with_idx).expect("open flat pack");
    let stored_blob = reader
        .meta_get(INDEX_WEB_META_KEY)
        .expect("index_web/1 present in pack meta");
    let reader_shas = reader.list_objects();
    let decoded = IndexWeb::decode_compact(stored_blob, Some(&reader_shas), &Limits::default())
        .expect("decode embedded index_web/1");
    assert_eq!(
        decoded, web,
        "in-pack decoded IndexWeb must equal original across every column"
    );

    // 3. Answer every Atlas query from the decoded in-pack IndexWeb and assert exact equality!
    assert_eq!(
        entry(&decoded, 4096, false, None),
        entry(&web, 4096, false, None)
    );
    assert_eq!(
        list(&decoded, &ListFilter::default(), None, 4096, None),
        list(&web, &ListFilter::default(), None, 4096, None)
    );
    assert_eq!(
        outline(&decoded, "T875/alpha", Some("v1"), None, 4096, None),
        outline(&web, "T875/alpha", Some("v1"), None, 4096, None)
    );
    assert_eq!(
        backlinks(&decoded, "T875/alpha", None, None, 4096, None),
        backlinks(&web, "T875/alpha", None, None, 4096, None)
    );
    assert_eq!(
        links(&decoded, "T875/beta", None, None, 4096, None),
        links(&web, "T875/beta", None, None, 4096, None)
    );
    assert_eq!(
        corpus_map(&decoded, 4096, false, None),
        corpus_map(&web, 4096, false, None)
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
    let (tables, _flat, host_refs, _, _) = build_atlas_fixture();
    let web = IndexWeb::rebuild(&tables, &host_refs, None, &Limits::default()).unwrap();

    // 1. Generous budget -> Sections level (all visible docs + all chunk sections)
    let m_sec = corpus_map(&web, 4096, false, None);
    assert_eq!(m_sec.level, MapLevel::Sections);
    assert!(!m_sec.degraded);
    assert_eq!(m_sec.stop_reason, StopReason::Complete);
    assert_eq!(m_sec.total_documents, 3); // cold excluded by default
    assert!(m_sec.tokens_used <= 4096);
    assert!(m_sec.documents.iter().any(|d| !d.sections.is_empty()));

    // 2. Budget strictly between docs-only cost and sections cost -> degrades to Documents level
    let docs_budget = m_sec.tokens_used - 1;
    let m_doc = corpus_map(&web, docs_budget, false, None);
    assert_eq!(m_doc.level, MapLevel::Documents);
    assert!(m_doc.degraded);
    assert_eq!(m_doc.stop_reason, StopReason::Complete);
    assert_eq!(m_doc.documents.len(), 3);
    assert!(m_doc.documents.iter().all(|d| d.sections.is_empty()));
    assert!(m_doc.tokens_used <= docs_budget);

    // 3. Tight budget strictly below docs-only cost -> degrades to Summary level inside budget
    let summary_budget = m_doc.tokens_used.saturating_sub(1).max(16);
    let m_sum = corpus_map(&web, summary_budget, false, None);
    assert_eq!(m_sum.level, MapLevel::Summary);
    assert!(m_sum.degraded);
    assert!(m_sum.tokens_used <= summary_budget);

    // 4. Cold inclusion increases document count from 3 to 4
    let m_cold = corpus_map(&web, 4096, true, None);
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
