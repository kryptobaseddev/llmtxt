//! Synthetic tests for T868: logical manifest, typed `ReadOutcome` + `read_range`,
//! two-tier head-first history layout + 1,000-edit chain + pure `repack`, read-only
//! `CLEODOC1` importer, and optional rebuildable SQL-row index tables.

use super::*;
use std::collections::HashMap;

struct SimpleFakeSource {
    blobs: HashMap<(String, Vec<u8>), Vec<u8>>,
}

impl SimpleFakeSource {
    fn new() -> Self {
        Self {
            blobs: HashMap::new(),
        }
    }
    fn insert(&mut self, kind: &str, locator: Vec<u8>, data: Vec<u8>) {
        self.blobs.insert((kind.to_string(), locator), data);
    }
}

impl Source for SimpleFakeSource {
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError> {
        self.blobs
            .get(&(kind.to_string(), locator.to_vec()))
            .cloned()
            .ok_or_else(|| SourceError::NotFound(format!("{kind}:{}", hex::encode(locator))))
    }
}

/// Private test-only helper to synthesize valid `CLEODOC1` byte buffers for importer testing.
/// The library crate itself NEVER exposes any writer for `CLEODOC1`.
fn build_synthetic_cleodoc1(
    task: &str,
    entries: &[(&str, &str, &str, &[u8], Option<&str>)],
    version_tag: &[u8; 8],
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut body_frames: HashMap<[u8; 32], (u64, u64)> = HashMap::new();
    let mut json_entries = Vec::new();

    for &(slug, version, mime, body, filter) in entries {
        let sha = sha256_bytes(body);
        let (off, len) = *body_frames.entry(sha).or_insert_with(|| {
            let offset = out.len() as u64;
            let frame = zstd::encode_all(std::io::Cursor::new(body), 3).unwrap();
            let flen = frame.len() as u64;
            out.extend_from_slice(&frame);
            (offset, flen)
        });
        json_entries.push(serde_json::json!({
            "slug": slug,
            "version": version,
            "mime": mime,
            "sha256": hex::encode(sha),
            "size": body.len() as u64,
            "offset": off,
            "length": len,
            "filter": filter,
        }));
    }

    let dir_json = serde_json::to_vec(&serde_json::json!({
        "task": task,
        "entries": json_entries,
    }))
    .unwrap();
    let z = zstd::encode_all(std::io::Cursor::new(&dir_json), 3).unwrap();
    let z_sha = sha256_bytes(&z);

    // Skippable frame: u32le 0x184d2a50, u32le(Z.len + 44), Z, u32le Z.len, SHA-256(Z), tag
    out.extend_from_slice(&CLEODOC_SKIPPABLE_MAGIC.to_le_bytes());
    out.extend_from_slice(&((z.len() as u32) + 44).to_le_bytes());
    out.extend_from_slice(&z);
    out.extend_from_slice(&(z.len() as u32).to_le_bytes());
    out.extend_from_slice(&z_sha);
    out.extend_from_slice(version_tag);
    out
}

#[test]
fn manifest_aliases_dedup_and_zero_block_listing() {
    let shared_body =
        b"# Shared Design Note\n\nThis exact body is named by three distinct logical aliases.\n"
            .to_vec();
    let other_body = b"{\"status\":\"active\",\"items\":[1,2,3]}".to_vec();

    let (flat, tables_copy, sha_shared, sha_other) = {
        let mut builder = PackBuilder::new(PackOptions::live());
        let s1 = builder.add_version(
            "T868",
            "architecture",
            "ver-001",
            None,
            "text/markdown",
            shared_body.clone(),
        );
        // Second alias pointing to the exact same body bytes (e.g. copied into another slug)
        let s2 = builder.add_version(
            "T868",
            "architecture-mirror",
            "ver-002",
            Some("ver-001".to_string()),
            "text/markdown",
            shared_body.clone(),
        );
        // Third alias added via ManifestRow directly
        builder.add_manifest_row(ManifestRow {
            task: "T900".into(),
            slug: "snapshot".into(),
            version_uid: "ver-003".to_string(),
            parent_version_uid: Some("ver-002".to_string()),
            mime: "text/markdown".into(),
            sha256: s1,
            byte_size: shared_body.len() as u64,
            cold: false,
        });
        let s_other = builder.add_version(
            "T868",
            "config",
            "cfg-001",
            None,
            "application/json",
            other_body.clone(),
        );
        assert_eq!(s1, s2);

        let (tables, stats) = builder.build_tables().expect("build_tables");
        assert_eq!(
            stats.total_objects, 2,
            "shared body across 3 aliases must be deduplicated and stored once"
        );
        assert_eq!(tables.manifest.len(), 4);
        let (flat, _) = builder.build_flat().expect("build_flat");
        (flat, tables, s1, s_other)
    };
    // Builder dropped — restart & restore from flat bytes AND from PackTables rows alone!
    for mut reader in [
        PackReader::from_flat(&flat).expect("reopen from flat"),
        PackReader::from_tables(tables_copy).expect("reopen from tables"),
    ] {
        assert_eq!(reader.list_manifest().len(), 4);
        assert_eq!(reader.find_manifest("T868", "architecture").len(), 1);
        assert_eq!(
            reader
                .find_version("ver-002")
                .unwrap()
                .parent_version_uid
                .as_deref(),
            Some("ver-001")
        );
        assert_eq!(
            reader.blocks_decoded(),
            0,
            "listing and querying manifest must NEVER decompress any block"
        );

        assert_eq!(
            reader.read(&sha_shared, None, &Limits::default()),
            ReadOutcome::Found(shared_body.clone())
        );
        assert_eq!(
            reader.read(&sha_other, None, &Limits::default()),
            ReadOutcome::Found(other_body.clone())
        );
    }
}

#[test]
fn typed_read_outcomes_limits_and_byte_range() {
    // 1. Build a multi-block object (~24 KB across >= 5 blocks) + an external object
    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4096;
    let mut builder = PackBuilder::new(opts);

    let mut big_doc = String::new();
    for i in 0..300u32 {
        big_doc.push_str(&format!(
            "## Section {i:03}\n\nParagraph {i:03} with unique synthetic payload token_{i:03}_{:08x} for byte-range verification.\n\n",
            i.wrapping_mul(2654435761u32)
        ));
    }
    let big_bytes = big_doc.into_bytes();
    assert!(big_bytes.len() > 30_000);
    let sha_big = builder.add_object(big_bytes.clone());

    let ext_bytes = b"External body requiring a generic Source for restore.".to_vec();
    let ext_loc = b"opaque-locator-1".to_vec();
    let sha_ext = builder.add_external_object("blob", ext_loc.clone(), ext_bytes.clone());

    let (tables, stats) = builder.build_tables().expect("build multi-block");
    assert!(
        stats.num_blocks >= 2,
        "expected >= 2 blocks, got {}",
        stats.num_blocks
    );

    let mut reader = PackReader::from_tables(tables.clone()).expect("open");

    // Found
    assert_eq!(
        reader.read(&sha_big, None, &Limits::default()),
        ReadOutcome::Found(big_bytes.clone())
    );
    // Absent
    assert_eq!(
        reader.read(&[0xEEu8; 32], None, &Limits::default()),
        ReadOutcome::Absent
    );
    // ExternalNeeded (missing Source)
    assert!(matches!(
        reader.read(&sha_ext, None, &Limits::default()),
        ReadOutcome::ExternalNeeded { ref kind, .. } if kind == "blob"
    ));
    // ExternalNeeded (Source returns NotFound)
    let empty_src = SimpleFakeSource::new();
    assert!(matches!(
        reader.read(&sha_ext, Some(&empty_src), &Limits::default()),
        ReadOutcome::ExternalNeeded { .. }
    ));
    // Corrupt (Source returns tampered bytes)
    let mut bad_src = SimpleFakeSource::new();
    let mut bad_ext = ext_bytes.clone();
    bad_ext[0] ^= 0xFF;
    bad_src.insert("blob", ext_loc.clone(), bad_ext);
    assert!(matches!(
        reader.read(&sha_ext, Some(&bad_src), &Limits::default()),
        ReadOutcome::Corrupt(_)
    ));

    // Hard limit enforcement: max_object_len too small -> Corrupt
    let tiny_limits = Limits {
        max_object_len: 128,
        ..Default::default()
    };
    assert!(matches!(
        reader.read(&sha_big, None, &tiny_limits),
        ReadOutcome::Corrupt(_)
    ));

    // Hard limit enforcement: max_blocks_per_read = 1 on multi-block full read -> Corrupt
    let one_blk_limits = Limits {
        max_blocks_per_read: 1,
        ..Default::default()
    };
    reader.reset_decode_cache();
    assert!(matches!(
        reader.read(&sha_big, None, &one_blk_limits),
        ReadOutcome::Corrupt(_)
    ));

    // Byte-range read on a multi-block object MUST decode ONLY 1 block (passes with max_blocks_per_read=1)!
    reader.reset_decode_cache();
    let needle = b"Paragraph 150 with unique synthetic payload";
    let mid = big_bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("needle present in big_bytes");
    let slice_len = needle.len();
    assert_eq!(
        reader.read_range(&sha_big, mid, slice_len, None, &one_blk_limits),
        ReadOutcome::Found(big_bytes[mid..mid + slice_len].to_vec())
    );
    assert_eq!(
        reader.blocks_decoded(),
        1,
        "byte-range read inside one block must decode only 1 block, not the whole object"
    );

    // Edge ranges: empty len, past EOF, cross-boundary range
    assert_eq!(
        reader.read_range(&sha_big, 10, 0, None, &Limits::default()),
        ReadOutcome::Found(Vec::new())
    );
    assert_eq!(
        reader.read_range(
            &sha_big,
            big_bytes.len() + 100,
            50,
            None,
            &Limits::default()
        ),
        ReadOutcome::Found(Vec::new())
    );
    assert_eq!(
        reader.read_range(&sha_big, 0, big_bytes.len(), None, &Limits::default()),
        ReadOutcome::Found(big_bytes.clone())
    );

    // Incomplete: unknown stage id and unknown block codec id
    let mut t_stage = tables.clone();
    t_stage.objects[0].stages.push("unknown-stage/9".into());
    let mut r_stage = PackReader::from_tables(t_stage).unwrap();
    assert!(matches!(
        r_stage.read(&sha_big, None, &Limits::default()),
        ReadOutcome::Incomplete(_)
    ));

    let mut t_codec = tables.clone();
    t_codec.blocks[0].method = "unknown-codec/9".into();
    let mut r_codec = PackReader::from_tables(t_codec).unwrap();
    assert!(matches!(
        r_codec.read(&sha_big, None, &Limits::default()),
        ReadOutcome::Incomplete(_)
    ));

    // Corrupt: flipped byte inside block data
    let mut t_corrupt = tables;
    t_corrupt.blocks[0].data[0] ^= 0xFF;
    let mut r_corrupt = PackReader::from_tables(t_corrupt).unwrap();
    assert!(matches!(
        r_corrupt.read(&sha_big, None, &Limits::default()),
        ReadOutcome::Corrupt(_)
    ));
}

/// Build a synthetic ~100 KB Markdown document split into 200 distinct paragraphs,
/// plus a helper to produce the `step`-th small single-line edit.
fn make_synthetic_100k_paragraphs() -> Vec<String> {
    let mut paras = Vec::with_capacity(200);
    for p in 0..200u32 {
        let mut s = format!("## Section {p:03}\n\n");
        for line in 0..6u32 {
            let h = p
                .wrapping_mul(31)
                .wrapping_add(line)
                .wrapping_mul(2654435761);
            s.push_str(&format!(
                "Synthetic paragraph {p:03} line {line}: deterministic prose segment {:08x} describing module state and invariants.\n",
                h
            ));
        }
        s.push('\n');
        paras.push(s);
    }
    paras
}

fn render_paragraphs(paras: &[String]) -> Vec<u8> {
    let total: usize = paras.iter().map(|s| s.len()).sum();
    let mut out = Vec::with_capacity(total);
    for p in paras {
        out.extend_from_slice(p.as_bytes());
    }
    out
}

#[test]
fn history_1000_edits_chain_measurement_and_pure_repack() {
    let mut paras = make_synthetic_100k_paragraphs();
    let base_bytes = render_paragraphs(&paras);
    assert!(
        base_bytes.len() >= 100_000,
        "synthetic doc should be >= 100 KB, got {} B",
        base_bytes.len()
    );

    // Pre-generate 1,000 sequential small edits (each changing 1 line inside a rotating paragraph)
    let mut versions: Vec<(String, Option<String>, Vec<u8>)> = Vec::with_capacity(1000);
    for step in 1..=1000usize {
        if step > 1 {
            let target_p = (step * 7) % paras.len();
            paras[target_p] = format!(
                "## Section {target_p:03}\n\nEdited at revision {step:04}: updated invariant summary rev_{step:04}_ok.\nSynthetic tail for section {target_p:03} preserved across saves.\n\n"
            );
        }
        let ver = format!("v{step:04}");
        let parent = if step == 1 {
            None
        } else {
            Some(format!("v{:04}", step - 1))
        };
        versions.push((ver, parent, render_paragraphs(&paras)));
    }

    // Measure packs at 1 save, 100 saves, and 1,000 saves (pure standalone zstd/1!)
    let measure_at = |count: usize| -> (usize, usize, usize, PackTables, Vec<u8>, [u8; 32]) {
        let mut opts = PackOptions::live();
        opts.pack_search = SearchIndexConfig::disabled(); // isolate pure history + manifest cost
        let mut b = PackBuilder::new(opts);
        let mut head_sha = [0u8; 32];
        for (ver, parent, body) in versions.iter().take(count) {
            head_sha = b.add_version(
                "T868",
                "main-doc",
                ver.clone(),
                parent.clone(),
                "text/markdown",
                body.clone(),
            );
        }
        let (tables, stats) = b.build_tables().expect("build history tables");
        let (flat, _) = b.build_flat().expect("build history flat");

        // Drop builder, reopen from flat bytes alone, measure cold HEAD read blocks decoded!
        let mut reader = PackReader::from_flat(&flat).expect("reopen history flat");
        reader.reset_decode_cache();
        assert_eq!(
            reader.read(&head_sha, None, &Limits::default()),
            ReadOutcome::Found(versions[count - 1].2.clone())
        );
        let head_blocks = reader.blocks_decoded();
        (
            flat.len(),
            stats.num_blocks,
            head_blocks,
            tables,
            flat,
            head_sha,
        )
    };

    let (size_1, blks_1, head_blks_1, _, _, _) = measure_at(1);
    let (size_100, blks_100, head_blks_100, tables_100, flat_100, _) = measure_at(100);
    let (size_1000, blks_1000, head_blks_1000, tables_1000, flat_1000, sha_1000) = measure_at(1000);

    let marginal_100 = (size_100.saturating_sub(size_1)) as f64 / 99.0;
    let marginal_1000 = (size_1000.saturating_sub(size_1)) as f64 / 999.0;
    println!(
        "[T868-MEASURE-TEMPLATED] doc_raw={}B | 1_save={}B (total_blks={}, head_blks={}) | 100_saves={}B (total_blks={}, head_blks={}, {:.1} B/save) | 1000_saves={}B (total_blks={}, head_blks={}, {:.1} B/save)",
        base_bytes.len(),
        size_1,
        blks_1,
        head_blks_1,
        size_100,
        blks_100,
        head_blks_100,
        marginal_100,
        size_1000,
        blks_1000,
        head_blks_1000,
        marginal_1000,
    );

    // Requirement 3(a): head read decodes bounded O(1) blocks regardless of history length!
    assert_eq!(head_blks_1, 1);
    assert_eq!(head_blks_100, 1);
    assert_eq!(head_blks_1000, 1);

    // Requirement 3(c): marginal stored cost per save is new bytes + small constant!
    assert!(
        marginal_1000 < 250.0,
        "marginal cost per save too high: {marginal_1000:.1} B/save"
    );

    // Requirement 3(b): restart & restore older versions + head from BOTH flat bytes and PackTables!
    for mut reader in [
        PackReader::from_flat(&flat_1000).expect("reopen 1000 flat"),
        PackReader::from_tables(tables_1000).expect("reopen 1000 tables"),
    ] {
        assert_eq!(reader.list_manifest().len(), 1000);
        assert_eq!(reader.blocks_decoded(), 0);
        for &idx in &[0usize, 1, 49, 249, 499, 749, 998, 999] {
            let (ref ver, _, ref expected_body) = versions[idx];
            let sha = reader.find_version(ver).expect("manifest entry").sha256;
            assert_eq!(
                reader.read(&sha, None, &Limits::default()),
                ReadOutcome::Found(expected_body.clone())
            );
        }
        assert_eq!(
            reader.read(&sha_1000, None, &Limits::default()),
            ReadOutcome::Found(versions[999].2.clone())
        );
    }

    // Pure `repack` & `repack_flat`: consolidate 100-save pack + 25 loose saves into a new pack!
    let loose_25: Vec<LooseObject> = versions[100..125]
        .iter()
        .map(|(ver, parent, body)| LooseObject {
            bytes: body.clone(),
            aliases: vec![ManifestAlias {
                task: "T868".to_string(),
                slug: "main-doc".to_string(),
                version_uid: ver.clone(),
                parent_version_uid: parent.clone(),
                mime: "text/markdown".to_string(),
                cold: false,
            }],
        })
        .collect();

    let mut repack_opts = PackOptions::live();
    repack_opts.pack_search = SearchIndexConfig::disabled();
    let (repacked_tables, _) = repack(
        &tables_100,
        &loose_25,
        repack_opts.clone(),
        CodecRegistry::default(),
        None,
    )
    .expect("pure repack");
    let (repacked_flat, _) = repack_flat(
        &flat_100,
        &loose_25,
        repack_opts,
        CodecRegistry::default(),
        None,
        &Limits::default(),
    )
    .expect("pure repack_flat");

    // Drop everything and reopen from repacked bytes & rows alone!
    for mut reader in [
        PackReader::from_tables(repacked_tables).expect("open repacked tables"),
        PackReader::from_flat(&repacked_flat).expect("open repacked flat"),
    ] {
        assert_eq!(reader.list_manifest().len(), 125);
        reader.reset_decode_cache();
        let head_125 = reader.find_version("v0125").unwrap().sha256;
        assert_eq!(
            reader.read(&head_125, None, &Limits::default()),
            ReadOutcome::Found(versions[124].2.clone())
        );
        assert_eq!(
            reader.blocks_decoded(),
            1,
            "repacked head read must decode 1 block"
        );
        // Verify every single one of the 125 versions restores bit-for-bit!
        for (ver, _, expected_body) in versions.iter().take(125) {
            let sha = reader.find_version(ver).expect("repacked version").sha256;
            assert_eq!(
                reader.read(&sha, None, &Limits::default()),
                ReadOutcome::Found(expected_body.clone())
            );
        }
    }
}

#[test]
fn cleodoc1_readonly_importer_valid_and_rejections() {
    let body_a = b"# Task Spec\n\nImported from Cleo task pack v1.\n".to_vec();
    let body_b = b"{\"kind\":\"report\",\"ok\":true}".to_vec();

    // Two distinct aliases share body_a (one frame in the CLEODOC1 file)!
    let valid_buf = build_synthetic_cleodoc1(
        "T868",
        &[
            ("spec", "v1", "text/markdown", &body_a, None),
            (
                "spec-alias",
                "v1-copy",
                "text/markdown",
                &body_a,
                Some("none"),
            ),
            ("report", "v1", "application/json", &body_b, Some("zstd")),
        ],
        CLEODOC_VERSION_1,
    );

    let (tables, stats) =
        import_cleodoc1_to_tables(&valid_buf, PackOptions::live(), CodecRegistry::default())
            .expect("import_cleodoc1_to_tables");
    assert_eq!(stats.total_objects, 2, "shared CLEODOC1 body stored once");
    assert_eq!(tables.manifest.len(), 3);

    let (flat, _) =
        import_cleodoc1_to_flat(&valid_buf, PackOptions::live(), CodecRegistry::default())
            .expect("import_cleodoc1_to_flat");

    // Drop source buffer, reopen from imported bytes & tables alone!
    for mut reader in [
        PackReader::from_flat(&flat).unwrap(),
        PackReader::from_tables(tables).unwrap(),
    ] {
        assert_eq!(reader.list_manifest().len(), 3);
        let m_spec = reader.find_manifest("T868", "spec")[0].clone();
        let m_alias = reader.find_manifest("T868", "spec-alias")[0].clone();
        let m_rep = reader.find_manifest("T868", "report")[0].clone();
        assert_eq!(m_spec.sha256, m_alias.sha256);
        assert_eq!(
            reader.read(&m_spec.sha256, None, &Limits::default()),
            ReadOutcome::Found(body_a.clone())
        );
        assert_eq!(
            reader.read(&m_rep.sha256, None, &Limits::default()),
            ReadOutcome::Found(body_b.clone())
        );
    }

    // Reject unknown version CLEODOC2
    let v2_buf = build_synthetic_cleodoc1(
        "T868",
        &[("spec", "v1", "text/markdown", &body_a, None)],
        b"CLEODOC2",
    );
    assert!(matches!(
        parse_cleodoc1(&v2_buf, &Limits::default()),
        Err(PackError::UnsupportedVersion(2))
    ));

    // Reject bad magic
    let mut bad_magic = valid_buf.clone();
    let n = bad_magic.len();
    bad_magic[n - 8..n].copy_from_slice(b"NOTCLEO!");
    assert!(matches!(
        parse_cleodoc1(&bad_magic, &Limits::default()),
        Err(PackError::BadMagic)
    ));

    // Reject corrupted SHA-256(Z)
    let mut bad_sha = valid_buf.clone();
    bad_sha[n - 20] ^= 0x01;
    assert!(matches!(
        parse_cleodoc1(&bad_sha, &Limits::default()),
        Err(PackError::FooterDigestMismatch)
    ));

    // Reject unknown filter
    let bad_filter = build_synthetic_cleodoc1(
        "T868",
        &[("spec", "v1", "text/markdown", &body_a, Some("brotli"))],
        CLEODOC_VERSION_1,
    );
    assert!(matches!(
        parse_cleodoc1(&bad_filter, &Limits::default()),
        Err(PackError::UnknownStage(_))
    ));

    // Reject body digest mismatch (tampered payload inside frame)
    let mut bad_body_dir = serde_json::to_vec(&serde_json::json!({
        "task": "T868",
        "entries": [{
            "slug": "spec",
            "version": "v1",
            "mime": "text/markdown",
            "sha256": "0".repeat(64),
            "size": body_a.len() as u64,
            "offset": 0u64,
            "length": zstd::encode_all(std::io::Cursor::new(&body_a), 3).unwrap().len() as u64,
            "filter": null,
        }]
    }))
    .unwrap();
    let mut tampered = zstd::encode_all(std::io::Cursor::new(&body_a), 3).unwrap();
    let z = zstd::encode_all(std::io::Cursor::new(&bad_body_dir), 3).unwrap();
    bad_body_dir.clear();
    tampered.extend_from_slice(&CLEODOC_SKIPPABLE_MAGIC.to_le_bytes());
    tampered.extend_from_slice(&((z.len() as u32) + 44).to_le_bytes());
    tampered.extend_from_slice(&z);
    tampered.extend_from_slice(&(z.len() as u32).to_le_bytes());
    tampered.extend_from_slice(&sha256_bytes(&z));
    tampered.extend_from_slice(CLEODOC_VERSION_1);
    assert!(matches!(
        parse_cleodoc1(&tampered, &Limits::default()),
        Err(PackError::ObjectDigestMismatch { .. })
    ));
}

/// Numbers that do not repeat, so that no chunk is stored twice.
fn unique_lines(size: usize) -> Vec<u8> {
    let mut out = String::new();
    let mut state = 1u64;
    while out.len() < size {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        out.push_str(&format!("{state:x}\n"));
    }
    out.into_bytes()
}

#[test]
fn a_small_pack_is_searched_without_an_index() {
    for (size, indexed) in [(1_000, false), (2 << 20, true)] {
        let mut builder = PackBuilder::new(PackOptions::live());
        let needle = builder.add_object(b"# Note\n\nfind-this-phrase here\n".to_vec());
        builder.add_object(unique_lines(size));
        let (tables, _) = builder.build_tables().expect("build tables");
        assert_eq!(!tables.search_index.is_empty(), indexed, "{size}");
        let mut reader = PackReader::from_tables(tables).expect("open");
        assert_eq!(reader.search(b"find-this-phrase", None).unwrap(), [needle]);
        assert!(reader.search(b"not in any file", None).unwrap().is_empty());
    }
}

#[test]
fn many_versions_or_borrowed_text_keep_the_search_index() {
    let base = String::from_utf8(unique_lines(60_000)).unwrap();
    let mut versions = PackBuilder::new(PackOptions::live());
    for i in 0..40 {
        versions.add_object(format!("{base}save {i}\n").into_bytes());
    }
    let (tables, _) = versions.build_tables().expect("build versions");
    let different: u32 = tables.chunks.iter().map(|chunk| chunk.decoded_len).sum();
    assert!(different < 1 << 20, "{different}");
    assert!(!tables.search_index.is_empty());
    let mut reader = PackReader::from_tables(tables).expect("open");
    assert!(reader.search(b"not in any file", None).unwrap().is_empty());
    assert_eq!(reader.search(b"save 39", None).unwrap().len(), 1);

    let mut borrowing = PackBuilder::new(PackOptions::live());
    borrowing.add_external_object("blob", b"1".to_vec(), base.clone().into_bytes());
    borrowing.add_object(format!("{base}own text\n").into_bytes());
    let (tables, stats) = borrowing.build_tables().expect("build borrowing");
    assert!(stats.borrowed_external_chunks > 0);
    assert!(tables.search_index.iter().any(|row| row.scope == "pack"));
}

#[test]
fn a_small_pack_of_several_blocks_keeps_its_word_dictionary() {
    let base = String::from_utf8(unique_lines(20_000)).unwrap();
    let words = "release calendar meeting notes about the harbour road\n".repeat(40);
    let size = |wrt: bool| {
        let mut options = PackOptions::live();
        options.block_target_bytes = 4096;
        options.enable_wrt = wrt;
        let mut builder = PackBuilder::new(options);
        for i in 0..20 {
            builder.add_object(format!("{base}{words}save {i}\n").into_bytes());
        }
        let (tables, _) = builder.build_tables().expect("build tables");
        assert!(tables.blocks.len() > 1);
        tables.meta.iter().any(|(key, _)| key == "wrt_dict")
    };
    assert!(size(true));
    assert!(!size(false));
}

#[test]
fn a_codec_that_refuses_large_input_still_builds_a_small_pack() {
    struct Picky;
    impl BlockCodec for Picky {
        fn id(&self) -> &str {
            "picky/1"
        }
        fn compress(&self, raw: &[u8]) -> Result<Vec<u8>, PackError> {
            if raw.len() > 64 << 10 {
                return Err(PackError::CorruptData("too large for this codec".into()));
            }
            Ok(raw.to_vec())
        }
        fn decompress(&self, data: &[u8], _: usize, _: &Limits) -> Result<Vec<u8>, PackError> {
            Ok(data.to_vec())
        }
    }
    let mut codecs = CodecRegistry::default();
    codecs.register(Box::new(Picky));
    let mut options = PackOptions::live();
    options.block_codec = "picky/1".to_string();
    options.block_target_bytes = 32 << 10;
    let mut builder = PackBuilder::with_codecs(options, codecs);
    for i in 0..40 {
        let words = "release calendar meeting notes ".repeat(200);
        builder.add_object(format!("{i} {words}{}", "x".repeat(i)).into_bytes());
        builder.add_object(unique_lines(4_000 + i));
    }
    builder.build_tables().expect("build with a picky codec");
}

#[test]
fn a_small_pack_carries_a_word_dictionary_only_if_it_pays() {
    let pack = |wrt: bool, files: &[Vec<u8>]| {
        let mut options = PackOptions::live();
        options.enable_wrt = wrt;
        let mut builder = PackBuilder::new(options);
        for file in files {
            builder.add_object(file.clone());
        }
        let (tables, _) = builder.build_tables().expect("build tables");
        let dictionary = tables.meta.iter().any(|(key, _)| key == "wrt_dict");
        (
            dictionary,
            builder.build_flat().expect("build flat").0.len(),
        )
    };
    let note = |i: usize| format!("meeting {i} about the release calendar and the release notes\n");
    let few: Vec<Vec<u8>> = (0..40).map(|i| note(i).into_bytes()).collect();
    let (dictionary, size) = pack(true, &few);
    assert!(!dictionary);
    assert!(size <= pack(false, &few).1);
}

#[test]
fn every_mix_of_stages_restores_text_with_high_bytes() {
    let files = [
        "caf\u{e9} \u{1f600}\n",
        "release calendar r\u{e9}sum\u{e9} release calendar\n",
    ];
    for stages in 0..16 {
        let mut options = PackOptions::live();
        options.enable_chunk = stages & 1 != 0;
        options.enable_objref = stages & 2 != 0;
        options.enable_ids = stages & 4 != 0;
        options.enable_wrt = stages & 8 != 0;
        let mut builder = PackBuilder::new(options);
        let sent: Vec<_> = files
            .iter()
            .map(|text| (builder.add_object(text.as_bytes().to_vec()), *text))
            .collect();
        let (flat, _) = builder.build_flat().expect("build flat");
        let mut reader = PackReader::from_flat(&flat).expect("open");
        for (sha, text) in sent {
            let read = reader.read(&sha, None, &Limits::default());
            assert_eq!(
                read,
                ReadOutcome::Found(text.as_bytes().to_vec()),
                "{stages}"
            );
        }
    }
}

#[test]
fn optional_rebuildable_index_tables_and_restart_restore() {
    let doc_a =
        b"# Root Spec\n\nUUID: 123e4567-e89b-12d3-a456-426614174000\nunique-search-phrase-alpha\n"
            .to_vec();
    let mut opts = PackOptions::live();
    opts.enable_ids = false; // make identifiers optional at chunk decode too so we can drop & rebuild all 3!
    opts.enable_objref = false;
    let mut builder = PackBuilder::new(opts);
    builder.add_object(unique_lines(2 << 20)); // enough text for a search index
    let sha_a = builder.add_version("T868", "root", "v1", None, "text/markdown", doc_a.clone());
    let doc_b = format!(
        "# Child Note\n\nPulls in parent digest {}.\nunique-search-phrase-beta\n",
        hex::encode(sha_a)
    )
    .into_bytes();
    let sha_b = builder.add_version("T868", "child", "v1", None, "text/markdown", doc_b.clone());
    builder.add_ref_edge(hex::encode(sha_b), hex::encode(sha_a), "pull-in");

    let (mut tables, _) = builder.build_tables().expect("build tables");
    let (flat, _) = builder.build_flat().expect("build flat");
    assert!(!tables.search_index.is_empty());
    assert_eq!(tables.ref_graph.len(), 1);
    assert!(tables.identifiers.is_empty());

    // Restart & restore from flat bytes: verify search_index and ref_graph survived!
    let mut r_flat = PackReader::from_flat(&flat).expect("reopen flat");
    assert_eq!(r_flat.list_ref_graph().len(), 1);
    assert_eq!(r_flat.find_refs_from(&hex::encode(sha_b)).len(), 1);
    assert_eq!(r_flat.find_refs_to(&hex::encode(sha_a)).len(), 1);
    assert_eq!(
        r_flat.search(b"unique-search-phrase-alpha", None).unwrap(),
        vec![sha_a]
    );
    assert_eq!(
        r_flat.search(b"unique-search-phrase-beta", None).unwrap(),
        vec![sha_b]
    );

    // Save original search_index rows, then DROP optional index tables from PackTables!
    let orig_search = tables.search_index.clone();
    tables.search_index.clear();
    tables.ref_graph.clear();
    tables.identifiers.clear();

    // PackReader MUST still open, restore every object, AND answer exact search with empty index tables!
    let mut r_bare = PackReader::from_tables(tables).expect("open without optional indexes");
    assert_eq!(
        r_bare.read(&sha_a, None, &Limits::default()),
        ReadOutcome::Found(doc_a)
    );
    assert_eq!(
        r_bare.read(&sha_b, None, &Limits::default()),
        ReadOutcome::Found(doc_b)
    );
    assert_eq!(
        r_bare.search(b"unique-search-phrase-beta", None).unwrap(),
        vec![sha_b]
    );

    // Rebuild ALL THREE index tables directly from the pack alone!
    let rebuilt_search = r_bare
        .rebuild_search_index(
            SearchIndexConfig::default(),
            SearchIndexConfig::compact(),
            None,
        )
        .expect("rebuild_search_index");
    assert_eq!(
        rebuilt_search, orig_search,
        "rebuilt search_index rows must match original bit-for-bit"
    );

    let rebuilt_idents = r_bare
        .rebuild_identifier_index(None)
        .expect("rebuild_identifier_index");
    assert!(
        rebuilt_idents.iter().any(|r| r.kind == "uuid"),
        "rebuilt identifier index must recover UUID from doc_a"
    );

    let rebuilt_graph = r_bare
        .rebuild_sha256_ref_graph(None)
        .expect("rebuild_sha256_ref_graph");
    assert_eq!(
        rebuilt_graph,
        vec![RefEdgeRow {
            from_id: hex::encode(sha_b),
            to_id: hex::encode(sha_a),
            kind: "sha256".into(),
        }]
    );
}

#[test]
fn indexed_search_finds_everything_a_plain_scan_finds() {
    let mut state = 7u64;
    let mut random = |limit: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) as usize % limit
    };
    let words: Vec<String> = (0..300)
        .map(|_| {
            let length = 1 + random(10);
            (0..length)
                .map(|_| (b'a' + random(26) as u8) as char)
                .collect()
        })
        .collect();
    for _ in 0..12 {
        let mut options = PackOptions::live();
        options.block_target_bytes = 4096 << random(4);
        let mut builder = PackBuilder::new(options);
        let mut files = Vec::new();
        for i in 0..30 {
            let mut text = String::new();
            let size = 10 + random(3_000);
            while text.len() < size {
                text += &words[random(words.len())];
                text += [" ", " ", "-", "\n", "Ab"][random(5)];
            }
            // A value of its own, one inside a longer value, and one joined to other digits.
            let value = hex::encode(sha256_bytes(&[i / 2]));
            text += &format!("\n{value}\nff{} {}\n", &value[..40], &value[24..]);
            builder.add_object(text.clone().into_bytes());
            files.push(text);
        }
        // Packs this small carry no index of their own, so build it from the pack.
        let (mut tables, _) = builder.build_tables().expect("build");
        tables.search_index = PackReader::from_tables(tables.clone())
            .expect("open")
            .rebuild_search_index(
                SearchIndexConfig::default(),
                SearchIndexConfig::compact(),
                None,
            )
            .expect("index");
        assert_eq!(tables.search_index.len(), tables.blocks.len());
        let mut reader = PackReader::from_tables(tables).expect("open");
        for length in (1..40).chain([40, 64]) {
            let file = &files[random(files.len())];
            let from = random(file.len() - length);
            let value = file.len() - 66 - 64 - 2 + 1;
            for start in [from, value.min(file.len() - length)] {
                let literal = &file.as_bytes()[start..start + length];
                let found = reader.search(literal, None).expect("search");
                let wanted = files
                    .iter()
                    .filter(|file| file.as_bytes().windows(length).any(|part| part == literal));
                let wanted: std::collections::BTreeSet<_> =
                    wanted.map(|file| sha256_bytes(file.as_bytes())).collect();
                let literal = String::from_utf8_lossy(literal);
                assert!(
                    found.iter().eq(wanted.iter()),
                    "{length} bytes: {literal:?}"
                );
            }
        }
    }
}

#[test]
fn families_keep_the_versions_of_a_document_together() {
    let pack = |layout: PackLayout| {
        let mut options = PackOptions::live();
        options.layout = layout;
        options.block_target_bytes = 16 << 10;
        let mut builder = PackBuilder::new(options);
        let mut newest = Vec::new();
        for document in 0..6u8 {
            let text = unique_lines(9_000 + usize::from(document));
            let mut parent = None;
            for version in 0..8u8 {
                let mut bytes = format!("{document}\n").into_bytes();
                bytes.extend_from_slice(&text);
                // Different text in each version, so that it cannot be stored once.
                bytes.rotate_left(1_000 * usize::from(version) + usize::from(document));
                let name = version.to_string();
                let slug = document.to_string();
                let sha =
                    builder.add_version("t", slug, &name, parent.replace(name.clone()), "a", bytes);
                if version == 7 {
                    newest.push(sha);
                }
            }
        }
        let (flat, _) = builder.build_flat().expect("build");
        let mut reader = PackReader::from_flat(&flat).expect("open");
        let blocks = newest
            .iter()
            .map(|sha| reader.object_row(sha).unwrap().block);
        let last = blocks.max().unwrap();
        let count = reader.unpack_all(None).expect("exact").len();
        (last, count, reader.block_count())
    };
    let (heads, count, _) = pack(PackLayout::HeadsFirst);
    let (families, same, blocks) = pack(PackLayout::Families);
    assert_eq!((count, same), (48, 48));
    assert!(heads < families, "{heads} {families} of {blocks}");
    assert_eq!(PackOptions::live().layout, PackLayout::HeadsFirst);
    assert_eq!(PackOptions::archive().layout, PackLayout::Families);
}

/// The same versions as in the JavaScript test `gives the same bytes as the native engine`.
#[test]
fn fixed_input_gives_fixed_bytes() {
    let mut state = 1u64;
    let mut word = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        format!("{:x}", state >> 48)
    };
    let mut rows = Vec::new();
    for document in 0..8 {
        let mut lines: Vec<String> = (0..300)
            .map(|_| format!("{} {} é\n", word(), word()))
            .collect();
        for version in 0..5usize {
            lines[version * 7] = format!("changed {}\n", word());
            let parent = version.checked_sub(1).map(|v| v.to_string());
            rows.push((
                format!("d{document}"),
                version.to_string(),
                parent,
                lines.concat(),
            ));
        }
    }
    for (mut options, digest) in [
        (
            PackOptions::live(),
            "11611c79adf9c3f0af82d77f423b6ff00d0c7523a940930e4316a477a024cd19",
        ),
        (
            PackOptions::archive(),
            "a04fa8f46c84bd3fce32dbb6e8f27eb4fcfd03a3341f9d40b3e6c42c70523992",
        ),
        (
            PackOptions {
                layout: PackLayout::Sequence,
                short_addresses: true,
                block_target_bytes: 64 << 10,
                ..PackOptions::live()
            },
            "912e7db7bd400c2bf32ea4b0eb5998a9d0f4a062b92e79d3550eff7f860102b0",
        ),
    ] {
        // As in the WASM build: no archives are unpacked, and zstd is the only codec.
        options.enable_unwrap = false;
        options.block_codec = CODEC_ZSTD_1.to_string();
        options.meta_codec = CODEC_ZSTD_1.to_string();
        let mut builder = PackBuilder::new(options);
        for (slug, version, parent, text) in &rows {
            let bytes = text.clone().into_bytes();
            builder.add_version("t", slug, version, parent.clone(), "text/plain", bytes);
        }
        let (flat, _) = builder.build_flat().expect("build");
        assert_eq!(hex::encode(sha256_bytes(&flat)), digest);
    }
}
