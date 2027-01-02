//! Synthetic-only unit and adversarial corruption tests for LTXP v2 (`src/pack`).
//! Never references any external corpus.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::collections::HashMap;
use std::io::Write;

/// In-memory fake [`Source`] for testing external references, borrowing, missing, and corrupted blobs.
struct FakeSource {
    blobs: HashMap<(String, Vec<u8>), Vec<u8>>,
}

impl FakeSource {
    fn new() -> Self {
        Self {
            blobs: HashMap::new(),
        }
    }

    fn insert(&mut self, kind: &str, locator: Vec<u8>, data: Vec<u8>) {
        self.blobs.insert((kind.to_string(), locator), data);
    }
}

impl Source for FakeSource {
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError> {
        self.blobs
            .get(&(kind.to_string(), locator.to_vec()))
            .cloned()
            .ok_or_else(|| SourceError::NotFound(format!("{kind}:{}", hex::encode(locator))))
    }
}

/// Build a minimal valid ZIP archive containing one or more DEFLATE-compressed entries.
pub(super) fn build_synthetic_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = Vec::new();
    let mut cd = Vec::new();

    for &(name, plain) in entries {
        let lfh_offset = zip.len() as u32;
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(plain).unwrap();
        let comp = enc.finish().unwrap();
        let crc = crc32_ieee(plain);

        // Local file header (30 bytes + name)
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&8u16.to_le_bytes()); // method = DEFLATE
        zip.extend_from_slice(&0u16.to_le_bytes()); // mod time
        zip.extend_from_slice(&0u16.to_le_bytes()); // mod date
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(name.as_bytes());
        zip.extend_from_slice(&comp);

        // Central directory entry (46 bytes + name)
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }

    let cd_offset = zip.len() as u32;
    let cd_size = cd.len() as u32;
    zip.extend_from_slice(&cd);

    // End of Central Directory (22 bytes)
    zip.extend_from_slice(b"PK\x05\x06");
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    zip.extend_from_slice(&cd_size.to_le_bytes());
    zip.extend_from_slice(&cd_offset.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[test]
fn roundtrip_varied_objects_duplicates_and_multiblock() {
    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4096; // force multi-block + object larger than a block!
    let mut builder = PackBuilder::new(opts);

    let empty = Vec::new();
    let one_byte = vec![0xFF];
    let binary: Vec<u8> = (0..=255u8).cycle().take(1500).collect();
    let doc_a = format!(
        "# Architecture Overview\n\nThis document describes the synthetic engine.\n\nUUID: 123e4567-e89b-12d3-a456-426614174000\nCommit: {}\nDigest: {}\n",
        "a1b2c3d4e5".repeat(4),
        "0123456789abcdef".repeat(4),
    )
    .into_bytes();
    let sha_a = builder.add_object(doc_a.clone());
    // Reference doc_a by its SHA-256 to exercise `objref/1`!
    let doc_b = format!(
        "# Follow-up Spec\n\nReferences parent object {}.\n\n{}\n",
        hex::encode(sha_a),
        "Repeated synthetic paragraph about deterministic block packing and verification.\n"
            .repeat(120)
    )
    .into_bytes();
    // Large JSON object (> 4096 bytes)
    let mut json_big = String::from("{");
    for i in 0..80 {
        if i > 0 {
            json_big.push(',');
        }
        json_big.push_str(&format!(
            "\"item_{i:03}\":{{\"status\":\"verified\",\"hash\":\"{:064x}\",\"note\":\"synthetic entry number {i}\"}}",
            i + 1
        ));
    }
    json_big.push('}');
    let json_bytes = json_big.into_bytes();

    let s_empty = builder.add_object(empty.clone());
    let s_one = builder.add_object(one_byte.clone());
    let s_bin = builder.add_object(binary.clone());
    let s_b = builder.add_object(doc_b.clone());
    let s_json = builder.add_object(json_bytes.clone());
    // Duplicate insertion — MUST be stored once!
    let s_dup = builder.add_object(doc_a.clone());
    assert_eq!(s_dup, sha_a);

    let (flat, stats) = builder.build_flat().expect("build_flat");
    assert_eq!(
        stats.total_objects, 6,
        "duplicate object must be stored once"
    );
    assert!(stats.num_blocks >= 2, "expected multiple blocks");

    // Verify flat-file roundtrip
    let mut reader = PackReader::from_flat(&flat).expect("open flat");
    assert_eq!(reader.get(&s_empty, None).unwrap(), empty);
    assert_eq!(reader.get(&s_one, None).unwrap(), one_byte);
    assert_eq!(reader.get(&s_bin, None).unwrap(), binary);
    assert_eq!(reader.get(&sha_a, None).unwrap(), doc_a);
    assert_eq!(reader.get(&s_b, None).unwrap(), doc_b);
    assert_eq!(reader.get(&s_json, None).unwrap(), json_bytes);

    // Verify `objref/1` was recorded on doc_b!
    let row_b = reader.object_row(&s_b).unwrap();
    assert!(row_b.stages.iter().any(|s| s == STAGE_OBJREF_1));

    // Verify PackTables roundtrip equivalence
    let (tables, _) = builder.build_tables().expect("build_tables");
    let mut table_reader = PackReader::from_tables(tables).expect("open tables");
    let all = table_reader.unpack_all(None).expect("unpack_all");
    assert_eq!(all.len(), 6);

    // Verify exact search (including across chunk boundaries and identifier tokens!)
    let hits_uuid = reader
        .search(b"123e4567-e89b-12d3-a456-426614174000", None)
        .unwrap();
    assert_eq!(hits_uuid, vec![sha_a]);
    let hits_objref = reader.search(hex::encode(sha_a).as_bytes(), None).unwrap();
    assert_eq!(hits_objref, vec![s_b]);
    let hits_json = reader.search(b"synthetic entry number 42", None).unwrap();
    assert_eq!(hits_json, vec![s_json]);
    let hits_none = reader
        .search(b"definitely-not-present-anywhere", None)
        .unwrap();
    assert!(hits_none.is_empty());
}

#[test]
fn external_source_borrowing_missing_and_corrupt() {
    let ext_doc = format!(
        "# Shared External Specification\n\n{}\n\n## Unique External Tail\nexternal-sentinel-marker-9911\n",
        "This shared paragraph lives in the external read-only git repository and is borrowed for free.\n".repeat(20)
    )
    .into_bytes();
    let local_doc = format!(
        "# Derived Local Draft\n\n{}\n\n## Local Delta\nlocal-only-phrase-7744\n",
        "This shared paragraph lives in the external read-only git repository and is borrowed for free.\n".repeat(20)
    )
    .into_bytes();

    let mut source = FakeSource::new();
    let loc = b"fake-git-oid-0000001".to_vec();
    source.insert("git", loc.clone(), ext_doc.clone());

    let mut builder = PackBuilder::new(PackOptions::live());
    let sha_ext = builder.add_external_object("git", loc.clone(), ext_doc.clone());
    let sha_loc = builder.add_object(local_doc.clone());

    let (flat, stats) = builder.build_flat().expect("build_flat external");
    assert_eq!(stats.external_objects, 1);
    assert_eq!(stats.packed_objects, 1);
    assert!(
        stats.borrowed_external_chunks > 0,
        "local object should borrow shared paragraph from external object"
    );

    // 1. Happy path with working Source
    let mut reader = PackReader::from_flat(&flat).unwrap();
    assert_eq!(reader.get(&sha_ext, Some(&source)).unwrap(), ext_doc);
    assert_eq!(reader.get(&sha_loc, Some(&source)).unwrap(), local_doc);

    // Exact search covers BOTH external and packed objects!
    assert_eq!(
        reader
            .search(b"external-sentinel-marker-9911", Some(&source))
            .unwrap(),
        vec![sha_ext]
    );
    assert_eq!(
        reader
            .search(b"local-only-phrase-7744", Some(&source))
            .unwrap(),
        vec![sha_loc]
    );
    let mut both = vec![sha_ext, sha_loc];
    both.sort_unstable();
    assert_eq!(
        reader.search(b"borrowed for free.", Some(&source)).unwrap(),
        both
    );

    // 2. Missing Source -> ExternalSourceMissing
    let mut reader_no_src = PackReader::from_flat(&flat).unwrap();
    assert!(matches!(
        reader_no_src.get(&sha_ext, None),
        Err(PackError::ExternalSourceMissing { .. })
    ));

    // 3. Empty Source -> ExternalSourceError(NotFound)
    let empty_src = FakeSource::new();
    let mut reader_empty_src = PackReader::from_flat(&flat).unwrap();
    assert!(matches!(
        reader_empty_src.get(&sha_ext, Some(&empty_src)),
        Err(PackError::ExternalSourceError(SourceError::NotFound(_)))
    ));

    // 4. Corrupted external bytes -> ExternalDigestMismatch!
    let mut bad_src = FakeSource::new();
    let mut tampered = ext_doc.clone();
    tampered[0] ^= 0x01;
    bad_src.insert("git", loc, tampered);
    let mut reader_bad = PackReader::from_flat(&flat).unwrap();
    assert!(matches!(
        reader_bad.get(&sha_ext, Some(&bad_src)),
        Err(PackError::ExternalDigestMismatch { .. })
    ));
}

#[test]
fn nested_b64_zip_deflate_unwrap_roundtrip() {
    // Inner ZIP -> Base64 inside JSON -> Outer ZIP -> Base64 inside outer JSON (depth 2!)
    let inner_payload = "Synthetic inner manifest entry with repeated structure.\n".repeat(40);
    let inner_zip = build_synthetic_zip(&[("inner.txt", inner_payload.as_bytes())]);
    let inner_json = format!(
        "{{\"nested\":true,\"archiveBase64\":\"{}\"}}",
        B64.encode(&inner_zip)
    );
    let outer_zip = build_synthetic_zip(&[("manifest.json", inner_json.as_bytes())]);
    let outer_json = format!(
        "{{\"outer\":true,\"archiveBase64\":\"{}\"}}",
        B64.encode(&outer_zip)
    )
    .into_bytes();

    let mut builder = PackBuilder::new(PackOptions::live());
    let sha = builder.add_object(outer_json.clone());
    let (flat, _) = builder.build_flat().expect("build nested unwrap");

    let mut reader = PackReader::from_flat(&flat).expect("open nested");
    assert_eq!(reader.get(&sha, None).unwrap(), outer_json);
    assert_eq!(reader.search(b"\"outer\":true", None).unwrap(), vec![sha]);
    // If pack-zlib or pack-preflate is enabled, verify unwrap stages actually engaged!
    #[cfg(any(feature = "pack-zlib", feature = "pack-preflate"))]
    {
        let row = reader.object_row(&sha).unwrap();
        assert!(row.stages.iter().any(|s| s == STAGE_B64_1));
        assert!(row.stages.iter().any(|s| s == STAGE_ZIP_1));
        assert!(row.stages.iter().any(|s| s == STAGE_DEFLATE_1));
    }
}

#[test]
fn deterministic_output_independent_of_insertion_order() {
    let docs: Vec<Vec<u8>> = (0..12)
        .map(|i| {
            format!(
                "# Doc {i}\n\nShared header text for determinism check.\nUnique body line {i}.\n"
            )
            .into_bytes()
        })
        .collect();

    let mut b1 = PackBuilder::new(PackOptions::live());
    for d in &docs {
        b1.add_object(d.clone());
    }
    let (flat1, _) = b1.build_flat().unwrap();

    let mut b2 = PackBuilder::new(PackOptions::live());
    for d in docs.iter().rev() {
        b2.add_object(d.clone());
    }
    let (flat2, _) = b2.build_flat().unwrap();

    assert_eq!(flat1, flat2, "pack bytes must be 100% deterministic");
}

#[test]
fn corruption_every_prefix_truncation_and_bitflips() {
    for short_addresses in [false, true] {
        corruption_of_every_part(short_addresses);
    }
}

fn corruption_of_every_part(short_addresses: bool) {
    let mut opts = PackOptions::live();
    opts.pack_search = SearchIndexConfig::disabled(); // keep pack small for exhaustive prefix test
    opts.short_addresses = short_addresses;
    let mut b = PackBuilder::new(opts);
    let s1 = b.add_object(b"Synthetic document alpha for corruption testing.".to_vec());
    let s2 = b.add_object(b"Synthetic document beta with shared prefix alpha.".to_vec());
    let (flat, _) = b.build_flat().unwrap();
    assert!(flat.len() < 2048);

    // 1. Truncation at EVERY single byte prefix 0..flat.len() MUST return Err (zero panics)!
    for len in 0..flat.len() {
        let res = PackReader::from_flat(&flat[..len]);
        assert!(
            res.is_err(),
            "truncation at prefix {len}/{} unexpectedly succeeded",
            flat.len()
        );
    }

    // 2. Bad header magic
    let mut bad_hdr = flat.clone();
    bad_hdr[0] ^= 0xFF;
    assert!(matches!(
        PackReader::from_flat(&bad_hdr),
        Err(PackError::BadMagic)
    ));

    // 3. Bad version
    let mut bad_ver = flat.clone();
    bad_ver[8] ^= 0x04;
    assert!(matches!(
        PackReader::from_flat(&bad_ver),
        Err(PackError::UnsupportedVersion(_))
    ));
    // Version 2 and 3 differ by one bit, but the tables do not fit the other one.
    bad_ver[8] = flat[8] ^ 0x01;
    assert!(matches!(
        PackReader::from_flat(&bad_ver),
        Err(PackError::CorruptData(_))
    ));
    assert!(matches!(
        PackTables::from_flat_bytes(&bad_ver, &CodecRegistry::default(), &Limits::default()),
        Err(PackError::CorruptData(_))
    ));

    // 4. Bad footer magic
    let mut bad_ftr = flat.clone();
    let last = bad_ftr.len() - 1;
    bad_ftr[last] ^= 0x01;
    assert!(matches!(
        PackReader::from_flat(&bad_ftr),
        Err(PackError::BadMagic)
    ));

    // 5. Flipped byte in footer digest -> FooterDigestMismatch
    let mut bad_fd = flat.clone();
    let fd_pos = bad_fd.len() - 20;
    bad_fd[fd_pos] ^= 0x01;
    assert!(matches!(
        PackReader::from_flat(&bad_fd),
        Err(PackError::FooterDigestMismatch)
    ));

    // 6. Flipped byte in index -> FooterDigestMismatch
    let fstart = flat.len() - FLAT_FOOTER_LEN;
    let index_off = u64::from_le_bytes(flat[fstart..fstart + 8].try_into().unwrap()) as usize;
    let mut bad_idx = flat.clone();
    bad_idx[index_off] ^= 0x01;
    assert!(matches!(
        PackReader::from_flat(&bad_idx),
        Err(PackError::FooterDigestMismatch)
    ));

    // 7. Flipped byte in tables section -> error on open!
    let mut bad_tbl = flat.clone();
    let tbl_pos = index_off - 4;
    bad_tbl[tbl_pos] ^= 0x01;
    assert!(PackReader::from_flat(&bad_tbl).is_err());

    // 8. Flipped byte in block payload -> error on read (BlockDigestMismatch or CodecFailed)!
    let mut bad_blk = flat.clone();
    bad_blk[12] ^= 0xFF;
    let mut r = PackReader::from_flat(&bad_blk).unwrap();
    assert!(r.get(&s1, None).is_err());
    assert!(r.get(&s2, None).is_err());

    // 9. Every bit of the pack: an error, or the exact bytes.
    for bit in 0..flat.len() * 8 {
        let mut bad = flat.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        if let Ok(mut r) = PackReader::from_flat(&bad) {
            for sha in [&s1, &s2] {
                if let Ok(bytes) = r.get(sha, None) {
                    assert_eq!(sha256_bytes(&bytes), *sha, "bit {bit}");
                }
            }
            // zstd ignores some bits. Then everything has to be exact.
            if let Ok(all) = r.unpack_all(None) {
                let mut found: Vec<_> = all.iter().map(|(_, bytes)| sha256_bytes(bytes)).collect();
                found.sort_unstable();
                let mut wanted = [s1, s2];
                wanted.sort_unstable();
                assert_eq!(found, wanted, "bit {bit}");
            }
        }
    }
}

#[test]
fn unknown_stage_unknown_codec_and_lying_ordinals_fail() {
    let mut b = PackBuilder::new(PackOptions::live());
    let sha = b.add_object(b"Hello pluggable stages and codecs.".to_vec());
    let (tables, _) = b.build_tables().unwrap();

    // 1. Unknown stage id -> UnknownStage on affected object, never guesses!
    let mut t_stage = tables.clone();
    t_stage.objects[0].stages.push("future-stage/99".into());
    let mut r_stage = PackReader::from_tables(t_stage).unwrap();
    assert!(matches!(
        r_stage.get(&sha, None),
        Err(PackError::UnknownStage(ref s)) if s == "future-stage/99"
    ));

    // 2. Unknown codec id -> UnknownCodec, never guesses!
    let mut t_codec = tables.clone();
    t_codec.blocks[0].method = "quantum-zip/9".into();
    let mut r_codec = PackReader::from_tables(t_codec).unwrap();
    assert!(matches!(
        r_codec.get(&sha, None),
        Err(PackError::UnknownCodec(ref c)) if c == "quantum-zip/9"
    ));

    // 3. Out-of-range block ordinal -> OutOfRangeOrdinal!
    let mut t_ord = tables.clone();
    t_ord.chunks[0].block_id = 9999;
    assert!(matches!(
        PackReader::from_tables(t_ord),
        Err(PackError::OutOfRangeOrdinal(_))
    ));

    // 4. Lying block raw_len exceeding Limits -> AllocationLimitExceeded!
    let mut t_lie = tables.clone();
    t_lie.blocks[0].raw_len = u32::MAX;
    let small_limits = Limits {
        max_block_raw_len: 1024 * 1024,
        ..Default::default()
    };
    let mut r_lie = PackReader::from_tables_with(
        t_lie,
        CodecRegistry::default(),
        StageRegistry::default(),
        small_limits,
    )
    .unwrap();
    assert!(matches!(
        r_lie.get(&sha, None),
        Err(PackError::AllocationLimitExceeded(_))
    ));

    // 5. Out-of-range borrowed external ordinal -> OutOfRangeOrdinal (zero panic)!
    let mut t_ext_ord = tables;
    t_ext_ord.objects[0]
        .slice_chunks
        .push(vec![crate::pack::chunk::ChunkRef::BorrowedExternal {
            ext_obj_idx: 42,
            offset: 0,
            len: 8,
        }]);
    assert!(matches!(
        PackReader::from_tables(t_ext_ord),
        Err(PackError::OutOfRangeOrdinal(_))
    ));
}

/// Fake git [`Source`] whose pinned base commit (`meta["git_base_commit"]`) is unreachable,
/// simulating a rebased/pruned repository while raw 20-byte OIDs (`0x00`) may still be served.
struct UnreachablePinnedCommitSource {
    expected_commit: String,
    raw_oid_blobs: HashMap<Vec<u8>, Vec<u8>>,
}

impl Source for UnreachablePinnedCommitSource {
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError> {
        if kind != "git" {
            return Err(SourceError::NotFound(format!(
                "unsupported source kind: {kind}"
            )));
        }
        match locator.first().copied() {
            Some(0x01) => Err(SourceError::Unreachable(format!(
                "pinned git commit {} is not reachable in repository",
                self.expected_commit
            ))),
            Some(0x00) => self
                .raw_oid_blobs
                .get(&locator[1..])
                .cloned()
                .ok_or_else(|| SourceError::NotFound(hex::encode(&locator[1..]))),
            _ => Err(SourceError::NotFound("invalid git locator".into())),
        }
    }
}

/// Named test requested by Cleo Docs: "explicit independent restore failure".
///
/// A project-conditional pack opened without its [`Source`], with a `Source` returning
/// missing, with a `Source` returning wrong bytes, or with an unreachable pinned commit
/// MUST fail per affected object with a clear error, never return corrupted data, and
/// MUST still serve every self-contained object in the same pack bit-for-bit.
#[test]
fn explicit_independent_restore_failure() {
    let self_a = b"# Self-Contained Note A\n\nIndependent baseline document with UUID 123e4567-e89b-12d3-a456-426614174000.\n".to_vec();
    let self_b =
        b"{\"self_contained\":true,\"entries\":[1,2,3,4,5],\"note\":\"always restorable offline\"}"
            .to_vec();

    let shared_ext_para =
        "Shared paragraph stored inside the pinned external git tree for free chunk borrowing.\n"
            .repeat(16);
    let ext_tree_doc = format!(
        "# External Tree-Indexed Doc\n\n{shared_ext_para}\n## Tail\next-tree-unique-marker\n"
    )
    .into_bytes();
    let ext_oid_doc =
        b"# External Raw-OID Doc\n\nStandalone external blob referenced by raw 20-byte OID.\n"
            .to_vec();
    let borrowed_local_doc = format!(
        "# Local Doc Borrowing External Chunk\n\n{shared_ext_para}\n## Local Addition\nborrowed-local-delta\n"
    )
    .into_bytes();

    let pinned_commit = "deadbeefcafebabe0123456789abcdef01234567";
    let tree_locator = vec![0x01, 0x07]; // tag 0x01 = tree_idx 7 under git_base_commit
    let raw_oid_bytes = [0xABu8; 20];
    let mut raw_oid_locator = Vec::with_capacity(21);
    raw_oid_locator.push(0x00); // tag 0x00 = raw 20-byte git OID
    raw_oid_locator.extend_from_slice(&raw_oid_bytes);

    let mut builder = PackBuilder::new(PackOptions::live());
    builder.add_meta("git_base_commit", pinned_commit.as_bytes().to_vec());
    let sha_self_a = builder.add_object(self_a.clone());
    let sha_self_b = builder.add_object(self_b.clone());
    let sha_ext_tree =
        builder.add_external_object("git", tree_locator.clone(), ext_tree_doc.clone());
    let sha_ext_oid =
        builder.add_external_object("git", raw_oid_locator.clone(), ext_oid_doc.clone());
    let sha_borrowed = builder.add_object(borrowed_local_doc.clone());

    let (flat, stats) = builder
        .build_flat()
        .expect("build project-conditional pack");
    assert_eq!(stats.external_objects, 2);
    assert_eq!(stats.packed_objects, 3);
    assert!(
        stats.borrowed_external_chunks > 0,
        "borrowed_local_doc should borrow from ext_tree_doc"
    );

    // Control: with a working Source, every single object restores bit-for-bit.
    let mut good_src = FakeSource::new();
    good_src.insert("git", tree_locator.clone(), ext_tree_doc.clone());
    good_src.insert("git", raw_oid_locator.clone(), ext_oid_doc.clone());
    let mut r_good = PackReader::from_flat(&flat).unwrap();
    assert_eq!(r_good.get(&sha_self_a, Some(&good_src)).unwrap(), self_a);
    assert_eq!(r_good.get(&sha_self_b, Some(&good_src)).unwrap(), self_b);
    assert_eq!(
        r_good.get(&sha_ext_tree, Some(&good_src)).unwrap(),
        ext_tree_doc
    );
    assert_eq!(
        r_good.get(&sha_ext_oid, Some(&good_src)).unwrap(),
        ext_oid_doc
    );
    assert_eq!(
        r_good.get(&sha_borrowed, Some(&good_src)).unwrap(),
        borrowed_local_doc
    );

    // 1. Opened WITHOUT any Source: self-contained objects MUST succeed; external & borrowed MUST fail.
    let mut r_no_src = PackReader::from_flat(&flat).unwrap();
    assert_eq!(r_no_src.get(&sha_self_a, None).unwrap(), self_a);
    assert_eq!(r_no_src.get(&sha_self_b, None).unwrap(), self_b);
    assert_eq!(
        r_no_src.get_many(&[sha_self_a, sha_self_b], None).unwrap(),
        vec![(sha_self_a, self_a.clone()), (sha_self_b, self_b.clone())]
    );
    assert!(matches!(
        r_no_src.get(&sha_ext_tree, None),
        Err(PackError::ExternalSourceMissing { ref kind }) if kind == "git"
    ));
    assert!(matches!(
        r_no_src.get(&sha_ext_oid, None),
        Err(PackError::ExternalSourceMissing { ref kind }) if kind == "git"
    ));
    assert!(matches!(
        r_no_src.get(&sha_borrowed, None),
        Err(PackError::ExternalSourceMissing { ref kind }) if kind == "git"
    ));

    // 2. Source returning missing (NotFound): self-contained objects still succeed; external & borrowed fail.
    let missing_src = FakeSource::new();
    let mut r_missing = PackReader::from_flat(&flat).unwrap();
    assert_eq!(
        r_missing.get(&sha_self_a, Some(&missing_src)).unwrap(),
        self_a
    );
    assert_eq!(
        r_missing.get(&sha_self_b, Some(&missing_src)).unwrap(),
        self_b
    );
    assert!(matches!(
        r_missing.get(&sha_ext_tree, Some(&missing_src)),
        Err(PackError::ExternalSourceError(SourceError::NotFound(_)))
    ));
    assert!(matches!(
        r_missing.get(&sha_ext_oid, Some(&missing_src)),
        Err(PackError::ExternalSourceError(SourceError::NotFound(_)))
    ));
    assert!(matches!(
        r_missing.get(&sha_borrowed, Some(&missing_src)),
        Err(PackError::ExternalSourceError(SourceError::NotFound(_)))
    ));

    // 3. Source returning wrong bytes: fails with ExternalDigestMismatch, never caches/returns bad data,
    //    while self-contained objects still serve cleanly.
    let mut wrong_src = FakeSource::new();
    let mut bad_tree = ext_tree_doc.clone();
    bad_tree[0] ^= 0xFF;
    let mut bad_oid = ext_oid_doc.clone();
    bad_oid[0] ^= 0xFF;
    wrong_src.insert("git", tree_locator.clone(), bad_tree);
    wrong_src.insert("git", raw_oid_locator.clone(), bad_oid);

    let mut r_wrong = PackReader::from_flat(&flat).unwrap();
    assert_eq!(r_wrong.get(&sha_self_a, Some(&wrong_src)).unwrap(), self_a);
    assert_eq!(r_wrong.get(&sha_self_b, Some(&wrong_src)).unwrap(), self_b);
    assert!(matches!(
        r_wrong.get(&sha_ext_tree, Some(&wrong_src)),
        Err(PackError::ExternalDigestMismatch { .. })
    ));
    // Repeat call MUST still fail (proving rejected bytes were never cached).
    assert!(matches!(
        r_wrong.get(&sha_ext_tree, Some(&wrong_src)),
        Err(PackError::ExternalDigestMismatch { .. })
    ));
    assert!(matches!(
        r_wrong.get(&sha_ext_oid, Some(&wrong_src)),
        Err(PackError::ExternalDigestMismatch { .. })
    ));
    assert!(matches!(
        r_wrong.get(&sha_borrowed, Some(&wrong_src)),
        Err(PackError::ExternalDigestMismatch { .. })
    ));

    // 4. Unreachable pinned commit (`git_base_commit`): tree-indexed external & borrowing local objects
    //    fail clearly with SourceError::Unreachable, while self-contained AND raw-OID objects still serve!
    let mut raw_map = HashMap::new();
    raw_map.insert(raw_oid_bytes.to_vec(), ext_oid_doc.clone());
    let unreachable_src = UnreachablePinnedCommitSource {
        expected_commit: pinned_commit.to_string(),
        raw_oid_blobs: raw_map,
    };

    let mut r_unreach = PackReader::from_flat(&flat).unwrap();
    assert_eq!(
        r_unreach.meta_get("git_base_commit"),
        Some(pinned_commit.as_bytes())
    );
    assert_eq!(
        r_unreach.get(&sha_self_a, Some(&unreachable_src)).unwrap(),
        self_a
    );
    assert_eq!(
        r_unreach.get(&sha_self_b, Some(&unreachable_src)).unwrap(),
        self_b
    );
    assert_eq!(
        r_unreach.get(&sha_ext_oid, Some(&unreachable_src)).unwrap(),
        ext_oid_doc
    );
    match r_unreach.get(&sha_ext_tree, Some(&unreachable_src)) {
        Err(PackError::ExternalSourceError(SourceError::Unreachable(msg))) => {
            assert!(
                msg.contains(pinned_commit),
                "error should name unreachable commit: {msg}"
            );
        }
        other => panic!("expected Unreachable for unreachable pinned commit, got {other:?}"),
    }
    assert!(matches!(
        r_unreach.get(&sha_borrowed, Some(&unreachable_src)),
        Err(PackError::ExternalSourceError(SourceError::Unreachable(_)))
    ));
}

#[test]
#[cfg(any(feature = "pack-zlib", feature = "pack-preflate"))]
fn a_small_pack_with_an_archive_keeps_the_search_index() {
    let text = "a file that a search would have to unpack\n".repeat(40);
    let zip = B64.encode(build_synthetic_zip(&[("notes.txt", text.as_bytes())]));
    let mut builder = PackBuilder::new(PackOptions::live());
    builder.add_object(format!("{{\"archiveBase64\":\"{zip}\"}}").into_bytes());
    let (tables, _) = builder.build_tables().expect("build tables");
    assert!(tables.objects[0].unwrap_tree.is_some());
    assert!(!tables.search_index.is_empty());
}
