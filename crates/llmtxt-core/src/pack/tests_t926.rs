//! Short addresses, format version 3 and the order `Sequence` (T926).

use super::error::{encode_len_prefixed, encode_varint_u32, encode_varint_u64};
use super::tests::build_synthetic_zip;
use super::tests_security::{PropRng, gen_prop_case};
use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

/// Two texts whose SHA-256 start with the same four bytes, and no more.
const TWINS: [&[u8]; 2] = [b"69235", b"95303"];

fn short_options() -> PackOptions {
    PackOptions {
        short_addresses: true,
        ..PackOptions::live()
    }
}

/// The codec of every test here, fast and the same in every feature set.
fn codecs() -> CodecRegistry {
    CodecRegistry::with_defaults(1, 1, false)
}

/// The flat pack of `tables`, with other bytes in place of the encoded tables. Every digest is
/// right, as in a pack that somebody made on purpose.
fn seal(tables: &PackTables, tables_raw: &[u8], version: u32) -> Vec<u8> {
    let packed = codecs()
        .get(CODEC_ZSTD_1)
        .and_then(|codec| codec.compress(tables_raw))
        .unwrap();
    let mut out = FLAT_HEADER_MAGIC.to_vec();
    out.extend_from_slice(&version.to_le_bytes());
    let mut index = Vec::new();
    encode_varint_u32(tables.blocks.len() as u32, &mut index);
    for block in &tables.blocks {
        encode_varint_u32(block.id, &mut index);
        encode_len_prefixed(block.method.as_bytes(), &mut index);
        encode_varint_u64(out.len() as u64, &mut index);
        encode_varint_u64(block.data.len() as u64, &mut index);
        encode_varint_u32(block.raw_len, &mut index);
        index.extend_from_slice(&block.sha256);
        out.extend_from_slice(&block.data);
    }
    encode_len_prefixed(CODEC_ZSTD_1.as_bytes(), &mut index);
    encode_varint_u64(out.len() as u64, &mut index);
    encode_varint_u64(packed.len() as u64, &mut index);
    encode_varint_u64(tables_raw.len() as u64, &mut index);
    index.extend_from_slice(&sha256_bytes(tables_raw));
    out.extend_from_slice(&packed);
    let place = out.len() as u64;
    out.extend_from_slice(&index);
    out.extend_from_slice(&place.to_le_bytes());
    out.extend_from_slice(&(index.len() as u64).to_le_bytes());
    out.extend_from_slice(&sha256_bytes(&index));
    out.extend_from_slice(FLAT_FOOTER_MAGIC);
    out
}

#[test]
fn addresses_with_the_same_first_bytes_are_told_apart() {
    let [a, b] = TWINS.map(sha256_bytes);
    assert_eq!(a[..4], b[..4]);
    assert_ne!(a[4], b[4]);

    let mut builder = PackBuilder::new(short_options());
    for text in TWINS {
        builder.add_object(text.to_vec());
    }
    let (tables, _) = builder.build_tables().unwrap();
    assert_eq!(tables.address_len, 5);
    let (flat, _) = builder.build_flat().unwrap();
    for mut reader in [
        PackReader::from_flat(&flat).unwrap(),
        PackReader::from_tables(tables).unwrap(),
    ] {
        assert!(reader.has_short_addresses());
        assert_eq!(reader.get(&a, None).unwrap(), TWINS[0]);
        assert_eq!(reader.get(&b, None).unwrap(), TWINS[1]);
    }
}

#[test]
fn an_absent_address_with_the_first_bytes_of_another_is_not_found() {
    let [here, absent] = TWINS.map(sha256_bytes);
    let mut builder = PackBuilder::new(short_options());
    builder.add_version("t", "d", "1", None, "a", TWINS[0].to_vec());
    // A row without its body keeps the full address, and is not taken for the other object.
    builder.add_manifest_row(ManifestRow {
        task: "t".into(),
        slug: "d".into(),
        version_uid: "2".into(),
        parent_version_uid: None,
        mime: "a".into(),
        sha256: absent,
        byte_size: 5,
        cold: false,
    });
    let (flat, _) = builder.build_flat().unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();
    let limits = Limits::default();
    assert_eq!(reader.address_len, 4);
    assert_eq!(
        reader.get(&absent, None),
        Err(PackError::ObjectNotFound(absent))
    );
    assert_eq!(
        reader.get_many(&[here, absent], None),
        Err(PackError::ObjectNotFound(absent))
    );
    assert_eq!(reader.read(&absent, None, &limits), ReadOutcome::Absent);
    for (start, len) in [(0, 2), (0, 0), (9, 1)] {
        let found = reader.read_range(&absent, start, len, None, &limits);
        assert_eq!(found, ReadOutcome::Absent);
    }
    let range = |reader: &mut PackReader, start, len| match reader
        .read_range(&here, start, len, None, &limits)
    {
        ReadOutcome::Found(bytes) => bytes,
        other => panic!("{other:?}"),
    };
    assert_eq!(range(&mut reader, 1, 3), b"923");
    assert_eq!(range(&mut reader, 3, usize::from(u16::MAX)), b"35");
    assert!(range(&mut reader, 9, 1).is_empty());

    // What the pack lists is no SHA-256, and only `get_listed` takes it for an address.
    let listed = reader.list_objects()[0];
    assert_eq!((&listed[..4], &listed[4..]), (&here[..4], &[0; 28][..]));
    assert_eq!(reader.find_version("1").unwrap().sha256, listed);
    assert_eq!(reader.find_version("2").unwrap().sha256, absent);
    assert!(reader.get(&listed, None).is_err());
    assert_eq!(
        reader.get_listed(&listed, None).unwrap(),
        (here, TWINS[0].to_vec())
    );
    for full in [here, absent] {
        assert!(reader.get_listed(&full, None).is_err());
        assert!(reader.object_row(&full).is_err());
    }
    assert_eq!(reader.object_row(&listed).unwrap().sha256, listed);
    assert_eq!(reader.search(b"692", None).unwrap(), [listed]);
    assert_eq!(reader.unpack_all(None).unwrap()[0].0, here);
}

/// Everything a pack answers, by content, so that packs with and without short addresses can
/// be compared.
fn check_reader(reader: &mut PackReader, rows: &[ObjectRow], bodies: &[Vec<u8>]) {
    let listed = reader.list_objects();
    assert_eq!(listed.len(), rows.len());
    for (address, row) in listed.iter().zip(rows) {
        assert_eq!(reader.object_row(address).unwrap(), *row);
    }
    let all = reader.unpack_all(None).unwrap();
    for ((sha, bytes), address) in all.iter().zip(&listed) {
        assert_eq!(sha256_bytes(bytes), *sha);
        assert_eq!(reader.get_listed(address, None).unwrap().0, *sha);
    }
    for body in bodies {
        assert_eq!(reader.get(&sha256_bytes(body), None).unwrap(), *body);
    }
    for literal in [&b"rand="[..], b"UUID", b"\"", b"absent phrase"] {
        let mut wanted: Vec<[u8; 32]> = all
            .iter()
            .zip(&listed)
            .filter(|((_, bytes), _)| memchr::memmem::find(bytes, literal).is_some())
            .map(|(_, address)| *address)
            .collect();
        wanted.sort_unstable();
        assert_eq!(reader.search(literal, None).unwrap(), wanted);
    }
}

#[test]
fn short_and_full_packs_hold_the_same_in_every_layout() {
    // More than one page of objects, and enough small ones for chunks that follow each other.
    let many: Vec<_> = (0..40).flat_map(|i| gen_prop_case(900 + i)).collect();
    let cases = (0..12).map(gen_prop_case).chain([many]);
    for (case, mut specs) in cases.enumerate() {
        // Its length does not follow from its chunks, so it is stored.
        let inner = format!("{case}: a file that a search has to unpack\n").repeat(40);
        let zip = B64.encode(build_synthetic_zip(&[("notes.txt", inner.as_bytes())]));
        specs[0].bytes = format!("{{\"archiveBase64\":\"{zip}\"}}").into_bytes();
        let bodies: Vec<Vec<u8>> = specs.iter().map(|spec| spec.bytes.clone()).collect();
        for layout in [
            PackLayout::HeadsFirst,
            PackLayout::Families,
            PackLayout::Sequence,
        ] {
            let build = |short_addresses: bool| {
                let options = PackOptions {
                    layout,
                    short_addresses,
                    block_target_bytes: 4096 << (case % 3 * 5),
                    enable_ids: case % 4 != 3,
                    ..PackOptions::live()
                };
                let mut builder = PackBuilder::with_codecs(options.clone(), codecs());
                for (i, spec) in specs.iter().enumerate() {
                    let body = spec.bytes.clone();
                    if let Some((task, slug, _, _)) = &spec.manifest {
                        // Several documents, whose names do not rise from one task to the next.
                        let (task, slug) = (format!("{task}{}", i % 2), format!("{slug}{}", i % 5));
                        let parent = i.checked_sub(10).map(|i| format!("{i:04}"));
                        builder.add_version(task, slug, format!("{i:04}"), parent, "a", body);
                    } else {
                        builder.add_object(body);
                    }
                }
                let (tables, _) = builder.build_tables().unwrap();
                let (flat, _) = builder.build_flat().unwrap();
                (options, tables, flat)
            };
            let full = build(false);
            let short = build(true);
            assert!(short.2.len() < full.2.len());
            for (options, tables, flat) in [&full, &short] {
                #[cfg(any(feature = "pack-zlib", feature = "pack-preflate"))]
                assert!(tables.objects.iter().any(|row| row.unwrap_tree.is_some()));
                let version = u32::from_le_bytes(flat[8..12].try_into().unwrap());
                let wanted = if options.short_addresses { 3 } else { 2 };
                assert_eq!(version, wanted);
                // What version 3 leaves out comes back as the builder had it.
                let mut decoded =
                    PackTables::from_flat_bytes(flat, &codecs(), &Limits::default()).unwrap();
                decoded.meta.sort();
                let mut built = tables.clone();
                built.meta.sort();
                assert_eq!(decoded, built);
                let blob = tables.encode_tables_blob();
                let blocks = tables.blocks.clone();
                let again = PackTables::decode_tables_blob(&blob, blocks, &Limits::default());
                assert_eq!(again.unwrap().objects, tables.objects);

                let mut from_flat = PackReader::from_flat(flat).unwrap();
                let mut from_rows = PackReader::from_tables(tables.clone()).unwrap();
                assert_eq!(from_flat.pack_digest(), from_rows.pack_digest());
                check_reader(&mut from_flat, &tables.objects, &bodies);
                check_reader(&mut from_rows, &tables.objects, &bodies);
                // Repacking goes both ways and gives the bytes of a direct build.
                for (options, _, wanted) in [&full, &short] {
                    let limits = Limits::default();
                    let (packed, _) =
                        repack_flat(flat, &[], options.clone(), codecs(), None, &limits).unwrap();
                    assert!(packed == *wanted, "case {case} {layout:?}");
                }
            }
        }
    }
}

#[test]
fn a_row_with_another_length_than_its_body_is_refused() {
    let builder = |short_addresses: bool, byte_size: u64| {
        let mut builder = PackBuilder::new(PackOptions {
            short_addresses,
            ..PackOptions::live()
        });
        let row = |version_uid: &str, sha256, byte_size| ManifestRow {
            task: "t".into(),
            slug: "d".into(),
            version_uid: version_uid.into(),
            parent_version_uid: None,
            mime: "a".into(),
            sha256,
            byte_size,
            cold: false,
        };
        let sha256 = builder.add_object(b"four".to_vec());
        builder.add_manifest_row(row("1", sha256, byte_size));
        // Nobody can tell the length of a body that is not here, so it is kept.
        builder.add_manifest_row(row("2", [7; 32], 99));
        builder
    };
    let sizes = |reader: &PackReader| -> Vec<u64> {
        let rows = reader.list_manifest().iter();
        rows.map(|row| row.byte_size).collect()
    };
    let (right, _) = builder(true, 4).build_flat().unwrap();
    assert_eq!(sizes(&PackReader::from_flat(&right).unwrap()), [4, 99]);
    assert!(matches!(
        builder(true, 5).build_flat(),
        Err(PackError::CorruptData(_))
    ));

    // Version 2 keeps what the host said. Repacking such a pack with short addresses does not.
    let (wrong, _) = builder(false, 5).build_flat().unwrap();
    assert_eq!(sizes(&PackReader::from_flat(&wrong).unwrap()), [5, 99]);
    let limits = Limits::default();
    assert!(matches!(
        repack_flat(&wrong, &[], short_options(), codecs(), None, &limits),
        Err(PackError::CorruptData(_))
    ));
    let (mut rows, _) = builder(true, 4).build_tables().unwrap();
    rows.manifest[0].byte_size = 5;
    assert!(PackReader::from_tables(rows).is_err());
}

#[test]
fn a_wrong_length_in_a_hostile_pack_ends_in_an_error() {
    let (mut tables, wanted) = varied_pack();
    let right = PackReader::from_flat(&seal(&tables, &tables.encode_tables_blob(), 3)).unwrap();
    let object = tables.objects.iter().position(|o| o.raw_len == 10).unwrap();
    let listed = tables.objects[object].sha256;
    let ChunkRef::Local(chunk) = tables.objects[object].slice_chunks[0][0] else {
        panic!("no local chunk");
    };
    let size = |reader: &PackReader| {
        let rows = reader.list_manifest().iter();
        rows.filter(|row| row.sha256 == listed)
            .map(|row| row.byte_size)
            .collect::<Vec<_>>()
    };
    assert_eq!(size(&right), [10]);

    tables.chunks[chunk as usize].decoded_len = 11;
    let flat = seal(&tables, &tables.encode_tables_blob(), 3);
    let mut reader = PackReader::from_flat(&flat).unwrap();
    assert_eq!(size(&reader), [11]);
    assert!(matches!(
        reader.get_listed(&listed, None),
        Err(PackError::CorruptData(_))
    ));
    let asked = wanted.iter().find(|sha| sha[..4] == listed[..4]).unwrap();
    assert!(reader.get(asked, None).is_err());
    assert!(reader.unpack_all(None).is_err());

    // More than any object may have is refused before something is listed.
    tables.chunks[chunk as usize].decoded_len = 40 << 20;
    tables.objects[object].slice_chunks = vec![vec![ChunkRef::Local(chunk); 2]];
    let flat = seal(&tables, &tables.encode_tables_blob(), 3);
    assert!(matches!(
        PackReader::from_flat(&flat),
        Err(PackError::AllocationLimitExceeded("object raw_len"))
    ));
}

#[test]
fn manifest_rows_that_point_before_the_first_or_past_the_last_are_refused() {
    // One row: task 0, document 0, version "v", no parent, mime 0, object 0, not cold.
    let mut builder = PackBuilder::with_codecs(short_options(), codecs());
    builder.add_version("t", "d", "v", None, "a", b"text".to_vec());
    let (tables, _) = builder.build_tables().unwrap();
    let raw = tables.encode_tables_blob();
    let row = [0, 0, 1, b'v', 0, 0, 1, 0, 0];
    let start = raw.len() - 3 - row.len(); // no references and no index after it
    assert_eq!(raw[start..start + row.len()], row);
    let open = |place: usize, value: u8| {
        let mut bad = raw.clone();
        bad[start + place] = value;
        PackReader::from_flat(&seal(&tables, &bad, 3)).err()
    };
    assert_eq!(open(4, 0), None);
    for step in [1, 2] {
        // One before, one after.
        for place in [1, 7] {
            let error = open(place, step);
            assert!(matches!(error, Some(PackError::OutOfRangeOrdinal(_))));
        }
    }
    // There is no row before the first one that could be its parent.
    assert!(matches!(open(4, 2), Some(PackError::CorruptData(_))));
}

/// What version 3 works out when it opens a pack counts towards the memory limit like what
/// version 2 reads.
#[test]
fn lengths_and_parents_that_are_not_stored_count_towards_the_memory_limit() {
    let peak = |parents: bool| {
        let mut builder = PackBuilder::with_codecs(short_options(), codecs());
        let uid = |i: usize| format!("{i:0500}");
        for i in 0..2_000usize {
            let parent = i.checked_sub(1).filter(|_| parents).map(uid);
            builder.add_version("t", "d", uid(i), parent, "a", i.to_string().into_bytes());
        }
        let (tables, _) = builder.build_tables().unwrap();
        let codecs = codecs();
        let peak = tables.flat_open_peak_alloc_bytes(CODEC_ZSTD_1, &codecs);
        (peak.unwrap(), tables)
    };
    let ((with, _), (without, _)) = (peak(true), peak(false));
    // Almost 1,999 names of 500 bytes. The peak of the other pack lies a little elsewhere.
    assert!(with > without + 900_000, "{with} {without}");

    let mut many = peak(false).1;
    many.manifest.clear();
    let row = many.objects[0].clone();
    many.objects = (0..50_000u32)
        .map(|id| {
            let mut sha256 = [0; 32];
            sha256[..4].copy_from_slice(&id.to_le_bytes());
            ObjectRow {
                id,
                sha256,
                ..row.clone()
            }
        })
        .collect();
    let codecs = codecs();
    let peak = many.flat_open_peak_alloc_bytes(CODEC_ZSTD_1, &codecs);
    // The map of addresses, the addresses and the lengths, for each object.
    let wanted = many.encode_tables_blob().len() + 50_000 * (48 + 32 + 4);
    assert!(peak.unwrap() >= wanted);
}

#[test]
fn a_mention_of_another_object_survives_and_is_found() {
    let target = b"the target".to_vec();
    let target_sha = sha256_bytes(&target);
    let mention = format!("see {} there", hex::encode(target_sha)).into_bytes();
    let mention_sha = sha256_bytes(&mention);
    let mut builder = PackBuilder::new(short_options());
    builder.add_object(target);
    builder.add_object(mention.clone());
    // Text that looks like the address as the pack lists it is no mention of the object.
    let listed = format!("{}{}", hex::encode(&target_sha[..4]), "0".repeat(56));
    builder.add_object(format!("see {listed} there").into_bytes());
    let (tables, _) = builder.build_tables().unwrap();
    assert!(tables.objects.iter().all(|row| {
        let stages = &row.stages;
        !stages.iter().any(|stage| stage == STAGE_OBJREF_1)
    }));
    let stored = tables.identifiers.clone();
    let mut reader = PackReader::from_tables(tables).unwrap();
    assert_eq!(reader.get(&mention_sha, None).unwrap(), mention);
    let edges = reader.rebuild_sha256_ref_graph(None).unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].from_id, hex::encode(mention_sha));
    assert_eq!(edges[0].to_id, hex::encode(target_sha));
    let rebuilt = reader.rebuild_identifier_index(None).unwrap();
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].entries, stored[0].entries);
}

#[test]
fn what_needs_full_addresses_is_refused() {
    let mut external = PackBuilder::new(short_options());
    external.add_external_object("blob", b"1".to_vec(), b"elsewhere".to_vec());
    assert!(matches!(
        external.build_flat(),
        Err(PackError::Unsupported(_))
    ));

    let mut web = PackBuilder::new(PackOptions {
        embed_index_web: Some(IndexProfile::Default),
        ..short_options()
    });
    web.add_object(b"text".to_vec());
    assert!(matches!(web.build_tables(), Err(PackError::Unsupported(_))));

    let mut plain = PackBuilder::new(short_options());
    plain.add_object(b"text".to_vec());
    let (tables, _) = plain.build_tables().unwrap();
    assert!(matches!(
        IndexWeb::rebuild(&tables, &[], None, &Limits::default()),
        Err(PackError::Unsupported(_))
    ));
}

#[test]
fn sequence_keeps_the_order_of_the_versions() {
    // More than two pages of objects, so that a page starts amid chunks that follow each other.
    let texts: Vec<Vec<u8>> = (0..600u32)
        .map(|i| format!("record {:08x}", i.wrapping_mul(0x9E37_79B9)).into_bytes())
        .collect();
    let build = |order: &mut dyn Iterator<Item = usize>| {
        let mut builder = PackBuilder::new(PackOptions {
            layout: PackLayout::Sequence,
            ..short_options()
        });
        let alone = builder.add_object(b"no row".to_vec());
        for i in order {
            let text = texts[i].clone();
            builder.add_version("t", format!("d{}", i % 7), i.to_string(), None, "a", text);
        }
        let (tables, _) = builder.build_tables().unwrap();
        let (flat, _) = builder.build_flat().unwrap();
        let mut reader = PackReader::from_flat(&flat).unwrap();
        let all = reader.unpack_all(None).unwrap();
        assert_eq!(all[0].0, alone);
        // One chunk each, in the same order.
        for (i, row) in tables.objects.iter().enumerate() {
            assert_eq!(row.slice_chunks, [[ChunkRef::Local(i as u32)]]);
        }
        all.into_iter().skip(1).map(|(_, bytes)| bytes).collect()
    };
    let forward: Vec<Vec<u8>> = build(&mut (0..600));
    assert_eq!(forward, texts);
    let mut backward: Vec<Vec<u8>> = build(&mut (0..600).rev());
    backward.reverse();
    assert_eq!(backward, texts);
}

/// Open a pack that may be hostile and ask it for everything. Whatever it gives has to be what
/// was asked for.
fn use_everything(flat: &[u8], wanted: &[[u8; 32]]) -> bool {
    let limits = Limits {
        max_decode_bytes: 1 << 24,
        max_total_alloc: 1 << 24,
        ..Limits::default()
    };
    let tables = PackTables::from_flat_bytes(flat, &codecs(), &limits);
    if let Ok(tables) = tables {
        let _ = PackReader::from_tables_with(tables, codecs(), StageRegistry::default(), limits);
    }
    let opened = PackReader::from_flat_with(flat, codecs(), StageRegistry::default(), limits);
    let Ok(mut reader) = opened else {
        return false;
    };
    for sha in wanted {
        if let Ok(bytes) = reader.get(sha, None) {
            assert_eq!(sha256_bytes(&bytes), *sha);
        }
        if let ReadOutcome::Found(bytes) = reader.read(sha, None, &limits) {
            assert_eq!(sha256_bytes(&bytes), *sha);
        }
        let _ = reader.read_range(sha, 1, 9, None, &limits);
    }
    for address in reader.list_objects() {
        let _ = reader.object_row(&address);
        if let Ok((sha, bytes)) = reader.get_listed(&address, None) {
            assert_eq!(sha256_bytes(&bytes), sha);
        }
    }
    let _ = reader.for_each_object(None, |sha, bytes| {
        assert_eq!(sha256_bytes(&bytes), sha);
        Ok(())
    });
    let _ = reader.search(b"text", None);
    let _ = reader.load_index_web();
    true
}

/// A small pack with every kind of entry: one chunk, several chunks, an empty body, shared
/// chunks and two stage lists.
fn varied_pack() -> (PackTables, Vec<[u8; 32]>) {
    let mut builder = PackBuilder::with_codecs(
        PackOptions {
            block_target_bytes: 4096,
            ..short_options()
        },
        codecs(),
    );
    let mut rng = PropRng::new(1);
    let mut section = |i: usize| {
        let words: String = (0..30)
            .map(|_| format!("text{} ", rng.next_u64()))
            .collect();
        format!("## Part {i}\n\n{words}\n")
    };
    let long = (0..9).map(&mut section).collect::<String>();
    let mut wanted = Vec::new();
    for (i, text) in [
        String::new(),
        "short text".to_string(),
        format!("text with an id {}", "ab12".repeat(10)),
        long.clone(),
        long.replace("Part 4", "Part four"),
        "another text".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let body = text.into_bytes();
        wanted.push(builder.add_version("t", "d", i.to_string(), None, "a", body));
    }
    let (tables, _) = builder.build_tables().unwrap();
    assert!(tables.blocks.len() > 1);
    assert!(tables.objects.iter().any(|o| o.slice_chunks[0].len() > 1));
    (tables, wanted)
}

#[test]
fn hostile_short_tables_give_an_error_or_what_was_asked_for() {
    let (tables, wanted) = varied_pack();
    let raw = tables.encode_tables_blob();
    assert!(use_everything(&seal(&tables, &raw, 3), &wanted));
    // The tables may end before the manifest, as in version 2, and nowhere else.
    let cut = |len: &usize| use_everything(&seal(&tables, &raw[..*len], 3), &wanted);
    assert_eq!((0..raw.len()).filter(cut).count(), 1);
    let mut rng = PropRng::new(926);
    let mut opened = 0;
    for place in 0..raw.len() {
        for value in [raw[place] ^ 1, 0xFF] {
            let mut bad = raw.clone();
            bad[place] = value;
            opened += usize::from(use_everything(&seal(&tables, &bad, 3), &wanted));
            // And a byte more somewhere.
            bad.insert(rng.range(bad.len()), rng.range(256) as u8);
            opened += usize::from(use_everything(&seal(&tables, &bad, 3), &wanted));
        }
    }
    assert!(opened > 50, "{opened}");
}

#[test]
fn hostile_short_tables_are_refused_with_a_reason() {
    let (tables, wanted) = varied_pack();
    let raw = tables.encode_tables_blob();
    let open = |raw: &[u8], version| PackReader::from_flat(&seal(&tables, raw, version)).err();
    assert_eq!(open(&raw, 3), None);
    // The header and the tables have to agree.
    assert!(matches!(open(&raw, 2), Some(PackError::CorruptData(_))));
    let mut full = tables.clone();
    full.address_len = 32;
    let full = full.encode_tables_blob();
    assert!(matches!(open(&full, 3), Some(PackError::CorruptData(_))));
    assert_eq!(open(&raw, 4), Some(PackError::UnsupportedVersion(4)),);
    // The address length has to be 4 to 31.
    for len in [0, 3, 32, 33, 255] {
        let mut bad = raw.clone();
        bad[5] = len;
        assert!(matches!(open(&bad, 3), Some(PackError::CorruptData(_))));
    }

    // An object behind an equal address could never be read.
    let mut double = tables.clone();
    double.objects[1].sha256 = double.objects[0].sha256;
    let error = open(&double.encode_tables_blob(), 3);
    assert!(matches!(error, Some(PackError::CorruptData(_))));
    assert!(PackReader::from_tables(double).is_err());
    // Rows that claim to be short, but are not.
    let mut long = tables.clone();
    long.objects[0].sha256 = wanted[0];
    assert!(PackReader::from_tables(long).is_err());

    // An object behind the address of another one.
    let mut swapped = tables.clone();
    let (first, last) = (swapped.objects[1].sha256, swapped.objects[5].sha256);
    (swapped.objects[1].sha256, swapped.objects[5].sha256) = (last, first);
    let flat = seal(&swapped, &swapped.encode_tables_blob(), 3);
    let mut reader = PackReader::from_flat(&flat).unwrap();
    let is_mismatch = |error| matches!(error, Some(PackError::ObjectDigestMismatch { .. }));
    assert!(is_mismatch(reader.get_listed(&first, None).err()));
    assert!(is_mismatch(reader.unpack_all(None).err()));
    let asked = wanted.iter().find(|sha| sha[..4] == first[..4]).unwrap();
    assert!(is_mismatch(reader.get(asked, None).err()));

    // External objects, in flat packs and in rows.
    let mut external = tables.clone();
    external.references.push(ReferenceRow {
        obj_id: 0,
        kind: "blob".into(),
        locator: vec![1],
        group_id: 0,
    });
    let error = open(&external.encode_tables_blob(), 3);
    assert!(matches!(error, Some(PackError::CorruptData(_))));
    assert!(PackReader::from_tables(external).is_err());

    // More objects that follow each other than there are chunks.
    let mut beyond = tables.clone();
    let chunk = ChunkRef::Local(beyond.chunks.len() as u32);
    beyond.objects.last_mut().unwrap().slice_chunks = vec![vec![chunk]];
    let before = beyond.objects.len() - 2;
    beyond.objects[before].slice_chunks = vec![vec![ChunkRef::Local(chunk_count(&tables) - 1)]];
    let error = open(&beyond.encode_tables_blob(), 3);
    assert!(matches!(error, Some(PackError::OutOfRangeOrdinal(_))));
}

fn chunk_count(tables: &PackTables) -> u32 {
    tables.chunks.len() as u32
}

/// A back-reference in the text of a chunk names an object by its number. Its full address is
/// not in the pack, so this may not give the short one with zeros.
#[test]
fn a_back_reference_in_a_short_pack_is_an_error() {
    let mut builder = PackBuilder::with_codecs(
        PackOptions {
            enable_wrt: false,
            ..short_options()
        },
        codecs(),
    );
    builder.add_object(b"plain".to_vec());
    let (mut tables, _) = builder.build_tables().unwrap();
    let raw = b"\xFA\x00lai";
    assert_eq!(tables.blocks[0].raw_len as usize, raw.len());
    tables.blocks[0].sha256 = sha256_bytes(raw);
    tables.blocks[0].data = ZstdCodec { level: 1 }.compress(raw).unwrap();
    let address = tables.objects[0].sha256;
    let mut reader = PackReader::from_tables(tables).unwrap();
    assert_eq!(
        reader.get_listed(&address, None),
        Err(PackError::OutOfRangeOrdinal("objref/1 ordinal"))
    );
}

/// Objects take few bytes in version 3, so a small file can hold many, each with a long stage
/// list or the same large body.
#[test]
fn many_hostile_objects_stay_within_the_limits() {
    let (mut tables, _) = varied_pack();
    let stages = vec![SharedStr::from("s".repeat(120)); 64];
    let row = tables.objects[1].clone();
    tables.manifest.clear();
    tables.objects = (0..100_000u32)
        .map(|id| {
            let mut sha256 = [0; 32];
            sha256[..4].copy_from_slice(&id.to_le_bytes());
            ObjectRow {
                id,
                sha256,
                stages: stages.clone(),
                ..row.clone()
            }
        })
        .collect();
    let flat = tables.to_flat_bytes(CODEC_ZSTD_1, &codecs()).unwrap();
    assert!(flat.len() < 1 << 20, "{}", flat.len());
    let limits = |max_total_alloc| Limits {
        max_total_alloc,
        max_decode_bytes: 1 << 26,
        ..Limits::default()
    };
    let open =
        |limits| PackReader::from_flat_with(&flat, codecs(), StageRegistry::default(), limits);
    assert!(matches!(
        open(limits(1 << 20)).err(),
        Some(PackError::AllocationLimitExceeded(_))
    ));
    // Opening keeps each list once. Going through all objects spends the decode budget.
    let mut reader = open(limits(1 << 25)).unwrap();
    assert!(matches!(
        reader.for_each_object(None, |_, _| Ok(())),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
    assert!(reader.cache_bytes() <= Limits::default().max_cache_bytes);
    assert!(matches!(
        PackTables::from_flat_bytes(&flat, &codecs(), &limits(1 << 25)),
        Err(PackError::TooLargeForEagerDecode(_))
    ));
}
