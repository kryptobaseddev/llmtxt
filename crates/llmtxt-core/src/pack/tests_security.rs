//! Property tests (AC1) and hostile-pack allocation-bound security tests (AC2) for T853.
//!
//! Synthetic fixtures only; never references any external corpus.

use super::*;
use crate::pack::error::{encode_len_prefixed, encode_varint_u32, encode_varint_u64};
use crate::pack::unwrap::{StoredUnwrapTree, StoredZipNode};
use std::collections::HashMap;

struct PropRng(u64);

impl PropRng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, max: usize) -> usize {
        (self.next_u64() as usize) % max.max(1)
    }
    fn gen_bool(&mut self, pct: usize) -> bool {
        self.range(100) < pct
    }
}

struct PropFakeSource {
    blobs: HashMap<(String, Vec<u8>), Vec<u8>>,
}

impl PropFakeSource {
    fn new() -> Self {
        Self {
            blobs: HashMap::new(),
        }
    }
    fn insert(&mut self, kind: &str, loc: Vec<u8>, bytes: Vec<u8>) {
        self.blobs.insert((kind.to_string(), loc), bytes);
    }
}

impl Source for PropFakeSource {
    fn fetch(&self, kind: &str, locator: &[u8]) -> Result<Vec<u8>, SourceError> {
        self.blobs
            .get(&(kind.to_string(), locator.to_vec()))
            .cloned()
            .ok_or_else(|| SourceError::NotFound(format!("{kind}:{}", hex::encode(locator))))
    }
}

#[derive(Clone)]
struct PropObjSpec {
    bytes: Vec<u8>,
    external_loc: Option<Vec<u8>>,
    manifest: Option<(String, String, String, Option<String>)>,
}

fn gen_prop_case(seed: u64) -> Vec<PropObjSpec> {
    let mut rng = PropRng::new(seed);
    let shared_prefix = format!(
        "# Shared Header {seed:08x}\n\n{}\n\n",
        "Common prefix line shared across multiple objects in this property test case.\n".repeat(4)
    )
    .into_bytes();
    let count = 1 + rng.range(18);
    let mut specs: Vec<PropObjSpec> = Vec::with_capacity(count);
    let mut prev_ver: Option<String> = None;

    for idx in 0..count {
        let kind_roll = rng.range(7);
        let bytes = match kind_roll {
            // Empty object
            0 => Vec::new(),
            // Tiny binary with high bytes (0x80..=0xFF, exercises escape & WRT safety)
            1 => {
                let len = 1 + rng.range(64);
                (0..len).map(|_| rng.next_u64() as u8).collect()
            }
            // Exact duplicate of an earlier object (if any)
            2 if !specs.is_empty() => specs[rng.range(specs.len())].bytes.clone(),
            // Shared prefix + varied Markdown text + UUID/SHA-like hex
            3 => {
                let mut v = shared_prefix.clone();
                let extra = format!(
                    "## Entry {idx}\nUUID: {:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}\nTail {:016x}\n",
                    rng.next_u64() as u32,
                    rng.next_u64() as u16,
                    (rng.next_u64() as u16) & 0x0FFF,
                    (rng.next_u64() as u16) & 0x0FFF,
                    rng.next_u64() & 0xFFFF_FFFF_FFFF,
                    rng.next_u64()
                );
                v.extend_from_slice(extra.as_bytes());
                v
            }
            // Larger than a 4 KiB block (multi-block object!)
            4 => {
                let mut v = Vec::with_capacity(10_500);
                for sec in 0..80 {
                    let line = format!(
                        "## Sec {sec:02}\nPayload {idx:02}.{sec:02} rand={:016x} block-spanning content.\n\n",
                        rng.next_u64()
                    );
                    v.extend_from_slice(line.as_bytes());
                }
                v
            }
            // JSON object
            5 => {
                let mut s = format!("{{\"case\":{seed},\"idx\":{idx},\"items\":[");
                let n = 1 + rng.range(20);
                for j in 0..n {
                    if j > 0 {
                        s.push(',');
                    }
                    s.push_str(&format!("\"{:016x}\"", rng.next_u64()));
                }
                s.push_str("]}");
                s.into_bytes()
            }
            // Arbitrary binary (up to 5 KB)
            _ => {
                let len = 128 + rng.range(4800);
                (0..len).map(|_| rng.next_u64() as u8).collect()
            }
        };

        let external_loc = if !bytes.is_empty() && rng.gen_bool(20) {
            Some(format!("prop-loc-{seed:x}-{idx}").into_bytes())
        } else {
            None
        };

        let manifest = if external_loc.is_none() && rng.gen_bool(60) {
            let ver = format!("v{idx:03}");
            let parent = prev_ver.clone();
            prev_ver = Some(ver.clone());
            Some(("PROP".to_string(), "doc".to_string(), ver, parent))
        } else {
            None
        };

        specs.push(PropObjSpec {
            bytes,
            external_loc,
            manifest,
        });
    }
    specs
}

fn verify_prop_case(specs: &[PropObjSpec]) -> Result<(), String> {
    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4096;
    opts.pack_search = SearchIndexConfig::disabled();
    opts.external_search = SearchIndexConfig::disabled();

    let build_from = |order: &[usize]| -> Result<(Vec<u8>, PackTables, PropFakeSource), String> {
        let mut b = PackBuilder::new(opts.clone());
        let mut src = PropFakeSource::new();
        for &i in order {
            let sp = &specs[i];
            if let Some(ref loc) = sp.external_loc {
                src.insert("fake", loc.clone(), sp.bytes.clone());
                b.add_external_object("fake", loc.clone(), sp.bytes.clone());
            } else if let Some((ref t, ref s, ref v, ref p)) = sp.manifest {
                b.add_version(
                    t,
                    s,
                    v,
                    p.clone(),
                    "application/octet-stream",
                    sp.bytes.clone(),
                );
            } else {
                b.add_object(sp.bytes.clone());
            }
        }
        let (tables, _) = b.build_tables().map_err(|e| format!("build_tables: {e}"))?;
        let (flat, _) = b.build_flat().map_err(|e| format!("build_flat: {e}"))?;
        Ok((flat, tables, src))
    };

    let fwd: Vec<usize> = (0..specs.len()).collect();
    let rev: Vec<usize> = (0..specs.len()).rev().collect();
    let (flat_fwd, tables_fwd, src_fwd) = build_from(&fwd)?;
    let (flat_rev, _, _) = build_from(&rev)?;

    // Determinism across insertion order (when two specs with identical SHA do not specify
    // conflicting external locators or external-vs-packed modes)
    let has_ext_conflict = specs.iter().enumerate().any(|(i, a)| {
        let sa = sha256_bytes(&a.bytes);
        specs.iter().enumerate().any(|(j, b)| {
            i != j && sha256_bytes(&b.bytes) == sa && a.external_loc != b.external_loc
        })
    });
    if !has_ext_conflict && flat_fwd != flat_rev {
        return Err("non-deterministic flat output on reversed insertion order".into());
    }

    // Verify byte-for-byte round-trip through BOTH flat bytes AND PackTables rows
    let mut r_flat = PackReader::from_flat(&flat_fwd).map_err(|e| format!("open flat: {e}"))?;
    let mut r_tbl = PackReader::from_tables(tables_fwd).map_err(|e| format!("open tables: {e}"))?;
    for (idx, sp) in specs.iter().enumerate() {
        let sha = sha256_bytes(&sp.bytes);
        let got_f = r_flat
            .get(&sha, Some(&src_fwd))
            .map_err(|e| format!("flat get[{idx}]: {e}"))?;
        if got_f != sp.bytes {
            return Err(format!("flat byte mismatch on object {idx}"));
        }
        let got_t = r_tbl
            .get(&sha, Some(&src_fwd))
            .map_err(|e| format!("tables get[{idx}]: {e}"))?;
        if got_t != sp.bytes {
            return Err(format!("tables byte mismatch on object {idx}"));
        }
    }
    Ok(())
}

/// AC1 property test: 48 seeded arbitrary object-set cases covering empty, binary, text,
/// duplicates, shared prefixes, multi-block objects, fake-Source externals, and version chains,
/// with deterministic seed reporting and minimal-case shrinking on failure.
#[test]
fn property_seeded_arbitrary_object_sets_roundtrip_and_determinism() {
    for case_idx in 0..48u64 {
        let seed = 0x7072_6F70_0000_0001u64.wrapping_add(case_idx.wrapping_mul(0x9E37_79B9));
        let specs = gen_prop_case(seed);
        if let Err(err) = verify_prop_case(&specs) {
            // Greedy shrink to minimal failing subset for diagnostics
            let mut minimal = specs;
            let mut i = 0;
            while i < minimal.len() && minimal.len() > 1 {
                let mut cand = minimal.clone();
                cand.remove(i);
                if verify_prop_case(&cand).is_err() {
                    minimal = cand;
                } else {
                    i += 1;
                }
            }
            panic!(
                "property test failed on seed=0x{seed:016x} (case {case_idx}, shrunk_len={}): {err}",
                minimal.len()
            );
        }
    }
}

/// AC2(a): Hostile flat pack where 65,536 block index entries all point to the same compressed
/// bytes MUST be rejected cleanly before copying (disjointness + cumulative total_alloc budget).
#[test]
fn hostile_overlapping_block_regions_rejected() {
    // Build a valid tiny pack first to steal a valid compressed tables section
    let mut b = PackBuilder::new(PackOptions::live());
    b.add_object(b"tiny payload".to_vec());
    let (tables, _) = b.build_tables().unwrap();
    let codecs = CodecRegistry::default();
    let tables_raw = tables.encode_tables_blob();
    let tables_sha = sha256_bytes(&tables_raw);
    let tables_comp = codecs
        .get(CODEC_ZSTD_1)
        .unwrap()
        .compress(&tables_raw)
        .unwrap();

    // Craft a hostile flat pack with ONE 1 KiB block payload aliased 1,000 times in the index!
    let fake_block = vec![0xAAu8; 1024];
    let fake_block_sha = sha256_bytes(&fake_block);
    let mut hostile = Vec::new();
    hostile.extend_from_slice(FLAT_HEADER_MAGIC);
    hostile.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    let blk_off = hostile.len() as u64;
    hostile.extend_from_slice(&fake_block);
    let tables_off = hostile.len() as u64;
    hostile.extend_from_slice(&tables_comp);

    let index_off = hostile.len() as u64;
    let mut idx = Vec::new();
    let alias_count = 1_000u32;
    encode_varint_u32(alias_count, &mut idx);
    for id in 0..alias_count {
        encode_varint_u32(id, &mut idx);
        encode_len_prefixed(CODEC_RAW_1.as_bytes(), &mut idx);
        encode_varint_u64(blk_off, &mut idx); // SAME offset aliased 1,000x!
        encode_varint_u64(fake_block.len() as u64, &mut idx);
        encode_varint_u32(fake_block.len() as u32, &mut idx);
        idx.extend_from_slice(&fake_block_sha);
    }
    encode_len_prefixed(CODEC_ZSTD_1.as_bytes(), &mut idx);
    encode_varint_u64(tables_off, &mut idx);
    encode_varint_u64(tables_comp.len() as u64, &mut idx);
    encode_varint_u64(tables_raw.len() as u64, &mut idx);
    idx.extend_from_slice(&tables_sha);

    let idx_sha = sha256_bytes(&idx);
    let idx_len = idx.len() as u64;
    hostile.extend_from_slice(&idx);
    hostile.extend_from_slice(&index_off.to_le_bytes());
    hostile.extend_from_slice(&idx_len.to_le_bytes());
    hostile.extend_from_slice(&idx_sha);
    hostile.extend_from_slice(FLAT_FOOTER_MAGIC);

    let res = PackReader::from_flat(&hostile);
    assert!(
        matches!(res, Err(PackError::CorruptData(_))),
        "overlapping aliased block regions must be rejected with CorruptData, got {:?}",
        res.err()
    );
}

/// AC2(b): Object with excessive per-object slice count (on open) or multi-slice sum exceeding
/// `max_object_len` (on read) MUST be rejected with AllocationLimitExceeded.
#[test]
fn hostile_excessive_object_slices_rejected() {
    let mut b = PackBuilder::new(PackOptions::live());
    let chunk_body = vec![b'X'; 2048];
    let sha = b.add_object(chunk_body);
    let (tables, _) = b.build_tables().unwrap();

    // Case 1: Single object's slice count exceeds Limits::max_slices_per_object on open!
    let mut t_many = tables.clone();
    let single_ref = t_many.objects[0].slice_chunks[0].clone();
    t_many.objects[0].slice_chunks = vec![single_ref.clone(); 64];
    let tight_slice_limits = Limits {
        max_slices_per_object: 32,
        ..Default::default()
    };
    assert!(matches!(
        PackReader::from_tables_with(
            t_many,
            CodecRegistry::default(),
            StageRegistry::default(),
            tight_slice_limits
        ),
        Err(PackError::AllocationLimitExceeded(_))
    ));

    // Case 2: Each individual slice (2 KiB) is under max_object_len (6 KiB),
    // but 10 slices summed (20 KiB) exceed max_object_len -> MUST be rejected on read!
    let mut t_sum = tables;
    t_sum.objects[0].slice_chunks = vec![single_ref; 10];
    let tight_obj_limits = Limits {
        max_object_len: 6 * 1024,
        ..Default::default()
    };
    let mut r = PackReader::from_tables_with(
        t_sum,
        CodecRegistry::default(),
        StageRegistry::default(),
        tight_obj_limits,
    )
    .unwrap();
    assert!(matches!(
        r.get(&sha, None),
        Err(PackError::AllocationLimitExceeded(_))
    ));
}

/// AC2(c): Hostile unwrap tree whose nodes repeatedly append a skeleton slice MUST be charged
/// against the unwrap budget and rejected with AllocationLimitExceeded.
#[test]
fn hostile_unwrap_skeleton_bomb_rejected() {
    let mut b = PackBuilder::new(PackOptions::live());
    let body = vec![b'A'; 4096];
    let sha = b.add_object(body);
    let (mut tables, _) = b.build_tables().unwrap();

    // Attach a crafted StoredUnwrapTree that references the 4 KiB slice 200 times (~800 KiB output!)
    let nodes: Vec<StoredZipNode> = (0..200)
        .map(|_| StoredZipNode {
            parent_offset: 0,
            is_base64: false,
            zip_skeleton_slice_idx: 0,
            members: Vec::new(),
        })
        .collect();
    tables.objects[0].unwrap_tree = Some(StoredUnwrapTree {
        skeleton_slice_idx: 0,
        nodes,
        children: Vec::new(),
    });

    let tight_limits = Limits {
        max_unwrap_expanded: 16 * 1024, // 16 KiB cap vs 800 KiB skeleton bomb!
        ..Default::default()
    };
    let mut r = PackReader::from_tables_with(
        tables,
        CodecRegistry::default(),
        StageRegistry::default(),
        tight_limits,
    )
    .unwrap();
    assert!(matches!(
        r.get(&sha, None),
        Err(PackError::AllocationLimitExceeded(_))
    ));
}

/// AC2(d): With `pack-xz`, the xz decoder MUST enforce `Limits::max_xz_decoder_mem`.
#[cfg(feature = "pack-xz")]
#[test]
fn hostile_xz_decoder_memory_limit_enforced() {
    let codec = XzCodec {
        level: 6, // 8 MiB dictionary
        extreme: false,
    };
    let raw = b"Synthetic payload compressed with xz preset 6 (8 MiB dictionary).".repeat(200);
    let comp = codec.compress(&raw).expect("xz compress");

    // Normal limits succeed
    assert_eq!(
        codec
            .decompress(&comp, raw.len(), &Limits::default())
            .unwrap(),
        raw
    );

    // Tiny memory limit (64 KiB) MUST fail cleanly instead of allocating 8 MiB!
    let tiny_mem = Limits {
        max_xz_decoder_mem: 64 * 1024,
        ..Default::default()
    };
    assert!(matches!(
        codec.decompress(&comp, raw.len(), &tiny_mem),
        Err(PackError::CodecFailed(_))
    ));
}

/// AC2(e): `get` and `unpack_all` enforce `max_blocks_per_read`, and `PackReader` decode caches
/// stay bounded by `Limits::max_cache_bytes`.
#[test]
fn reader_enforces_max_blocks_per_read_on_get_and_bounds_cache() {
    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4096;
    opts.pack_search = SearchIndexConfig::disabled();
    let mut b = PackBuilder::new(opts);

    // Multi-block object spanning >= 8 blocks (~54 KiB raw)
    let mut big = String::new();
    for i in 0..900u32 {
        big.push_str(&format!(
            "## Sec {i:03}\nUnique line {i:03} {:08x} spanning blocks.\n\n",
            i.wrapping_mul(2654435761)
        ));
    }
    let sha_big = b.add_object(big.into_bytes());
    let (tables, stats) = b.build_tables().unwrap();
    assert!(stats.num_blocks >= 3, "expected >= 3 blocks");

    // 1. `get()` and `unpack_all()` MUST reject when `max_blocks_per_read = 1`!
    let one_blk = Limits {
        max_blocks_per_read: 1,
        ..Default::default()
    };
    let mut r_tight = PackReader::from_tables_with(
        tables.clone(),
        CodecRegistry::default(),
        StageRegistry::default(),
        one_blk,
    )
    .unwrap();
    assert!(matches!(
        r_tight.get(&sha_big, None),
        Err(PackError::AllocationLimitExceeded(_))
    ));
    assert!(matches!(
        r_tight.unpack_all(None),
        Err(PackError::AllocationLimitExceeded(_))
    ));

    // 2. Bounded cache: with `max_cache_bytes = 16 KiB` (well below ~54 KiB raw + chunks),
    //    reading the whole multi-block object succeeds while evicting old entries!
    let bounded_cache = Limits {
        max_cache_bytes: 16 * 1024,
        ..Default::default()
    };
    let mut r_cache = PackReader::from_tables_with(
        tables,
        CodecRegistry::default(),
        StageRegistry::default(),
        bounded_cache,
    )
    .unwrap();
    assert!(r_cache.get(&sha_big, None).is_ok());
    assert!(
        r_cache.cache_bytes() <= bounded_cache.max_cache_bytes,
        "cache_bytes {} exceeded max_cache_bytes {}",
        r_cache.cache_bytes(),
        bounded_cache.max_cache_bytes
    );
}

/// Companion history measurement: 1,000 RANDOM edits (pseudo-random hex payloads) at RANDOM
/// positions across a ~100 KB document, reported alongside the templated-edit figure in T868.
#[test]
fn history_1000_random_edits_measurement() {
    let mut paras: Vec<String> = (0..120usize)
        .map(|i| {
            format!(
                "## Section {i:03}\n\n\
                 Paragraph {i:03} records specification clause C-{i:04} with deterministic \
                 design notes covering storage, chunking, verification, and index invariants. \
                 Each section carries distinct domain text so content-defined chunking forms \
                 stable boundaries across edits (anchor-id-{i:04}-{:08x}).\n\
                 Additional detail line {i:03}: block layout keeps active head payloads \
                 together while older history chunks are grouped by document family so that \
                 reading the current version decodes a constant number of blocks regardless \
                 of how many saves exist in the pack. Every historical save remains verifiable \
                 by SHA-256 and restorable bit-for-bit without external dependencies.\n\n",
                (i as u32).wrapping_mul(2654435761)
            )
        })
        .collect();
    let render = |ps: &[String]| -> Vec<u8> {
        let mut out = String::from("# Random-Edit History Benchmark Document\n\n");
        for p in ps {
            out.push_str(p);
        }
        out.into_bytes()
    };

    let mut rng = PropRng::new(0x9E37_79B9_7F4A_7C15);
    let mut opts = PackOptions::live();
    opts.pack_search = SearchIndexConfig::disabled();

    let base = render(&paras);
    let mut b1 = PackBuilder::new(opts.clone());
    b1.add_version(
        "T868",
        "rand-doc",
        "v0001",
        None,
        "text/markdown",
        base.clone(),
    );
    let (flat_1, _) = b1.build_flat().unwrap();

    let mut b1000 = PackBuilder::new(opts);
    b1000.add_version(
        "T868",
        "rand-doc",
        "v0001",
        None,
        "text/markdown",
        base.clone(),
    );
    let mut head_sha = [0u8; 32];
    let mut head_body = Vec::new();
    for step in 2..=1000usize {
        let idx = rng.range(paras.len());
        let a = rng.next_u64();
        let b = rng.next_u64();
        let c = rng.next_u64();
        let d = rng.next_u64();
        paras[idx] = format!(
            "## Section {idx:03}\n\nRandom edit {a:016x}-{b:016x} payload {c:016x}-{d:016x}.\n\n"
        );
        let body = render(&paras);
        head_sha = b1000.add_version(
            "T868",
            "rand-doc",
            format!("v{step:04}"),
            Some(format!("v{:04}", step - 1)),
            "text/markdown",
            body.clone(),
        );
        if step == 1000 {
            head_body = body;
        }
    }
    let (flat_1000, stats_1000) = b1000.build_flat().unwrap();
    let mut reader = PackReader::from_flat(&flat_1000).unwrap();
    reader.reset_decode_cache();
    assert_eq!(
        reader.read(&head_sha, None, &Limits::default()),
        ReadOutcome::Found(head_body)
    );
    let head_blks = reader.blocks_decoded();
    let marginal = (flat_1000.len().saturating_sub(flat_1.len())) as f64 / 999.0;
    println!(
        "[T868-MEASURE-RANDOM] doc_raw={}B | 1_save={}B | 1000_saves={}B (total_blks={}, head_blks={}, {:.1} B/save)",
        base.len(),
        flat_1.len(),
        flat_1000.len(),
        stats_1000.num_blocks,
        head_blks,
        marginal,
    );
    assert_eq!(head_blks, 1);
}

/// Large-archive readability test 1: build a pack with MORE than 65,536 objects (70,000 objects)
/// and read EVERY single object back under `Limits::default()`, verifying exact SHA-256 and bytes.
#[test]
fn large_pack_over_65536_objects_reads_every_object_under_default_limits() {
    const N: usize = 70_000;
    let mut opts = PackOptions::live();
    opts.block_codec = CODEC_RAW_1.to_string();
    opts.meta_codec = CODEC_ZSTD_1.to_string();
    opts.enable_unwrap = false;
    opts.enable_chunk = false;
    opts.enable_objref = false;
    opts.enable_ids = false;
    opts.enable_wrt = false;
    opts.pack_search = SearchIndexConfig::disabled();

    let mut builder = PackBuilder::with_codecs(opts, CodecRegistry::with_defaults(1, 1, false));
    let mut expected_shas = Vec::with_capacity(N);
    for i in 0..N {
        let mut payload = [0u8; 16];
        payload[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        payload[8..16]
            .copy_from_slice(&((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
        let sha = builder.add_object(payload.to_vec());
        expected_shas.push(sha);
    }

    let (flat, stats) = builder.build_flat().expect("build 70,000-object flat pack");
    assert_eq!(stats.total_objects, N);
    assert!(stats.total_objects > 65_536);

    // Open with DEFAULT Limits (streaming/paged object table!)
    let mut reader =
        PackReader::from_flat_owned(flat).expect("default reader must open >65,536-object pack");
    assert_eq!(reader.object_count(), N);

    let mut seen = 0usize;
    reader
        .for_each_object(None, |sha, bytes| {
            assert_eq!(bytes.len(), 16);
            assert_eq!(sha256_bytes(&bytes), sha);
            let idx = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
            assert_eq!(expected_shas[idx], sha);
            seen += 1;
            Ok(())
        })
        .expect("read every object from >65,536-object pack under default limits");
    assert_eq!(seen, N);
    assert!(reader.cache_bytes() <= Limits::default().max_cache_bytes);
}

/// Large-archive readability test 2: build a flat pack LARGER than 256 MiB (`Limits::default().max_total_alloc`)
/// and read EVERY object back under `Limits::default()`, verifying exact SHA-256 and bounded cache.
#[test]
fn large_flat_pack_over_256_mib_reads_every_object_under_default_limits() {
    const OBJ_SIZE: usize = 4 * 1024 * 1024; // 4 MiB each
    const N_OBJS: usize = 66; // 264 MiB > 256 MiB!

    let mut opts = PackOptions::live();
    opts.block_codec = CODEC_RAW_1.to_string();
    opts.meta_codec = CODEC_ZSTD_1.to_string();
    opts.block_target_bytes = OBJ_SIZE;
    opts.enable_unwrap = false;
    opts.enable_chunk = false;
    opts.enable_objref = false;
    opts.enable_ids = false;
    opts.enable_wrt = false;
    opts.pack_search = SearchIndexConfig::disabled();

    let mut builder = PackBuilder::with_codecs(opts, CodecRegistry::with_defaults(1, 1, false));
    let mut expected_shas: Vec<[u8; 32]> = Vec::with_capacity(N_OBJS);
    for i in 0..N_OBJS {
        let mut buf = vec![0u8; OBJ_SIZE];
        // Fill with deterministic distinct pattern (first 16 bytes + stride stamps)
        buf[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        buf[OBJ_SIZE - 8..OBJ_SIZE].copy_from_slice(&((i as u64) ^ 0xA5A5_5A5A).to_le_bytes());
        for off in (4096..OBJ_SIZE).step_by(4096) {
            buf[off] = ((i.wrapping_mul(31) ^ (off >> 12)) & 0xFF) as u8;
        }
        expected_shas.push(builder.add_object(buf));
    }

    let (flat, stats) = builder.build_flat().expect("build >256 MiB flat pack");
    drop(builder); // free builder buffers before opening reader
    assert_eq!(stats.total_objects, N_OBJS);
    assert!(
        flat.len() > Limits::default().max_total_alloc,
        "flat pack len {} must exceed default max_total_alloc {}",
        flat.len(),
        Limits::default().max_total_alloc
    );

    // Open with DEFAULT Limits (streaming block backend, zero upfront block copy!)
    let mut reader =
        PackReader::from_flat_owned(flat).expect("default reader must open >256 MiB flat pack");
    assert_eq!(reader.object_count(), N_OBJS);

    let mut seen = 0usize;
    reader
        .for_each_object(None, |sha, bytes| {
            assert_eq!(bytes.len(), OBJ_SIZE);
            assert_eq!(sha256_bytes(&bytes), sha);
            let idx = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
            assert_eq!(expected_shas[idx], sha);
            seen += 1;
            Ok(())
        })
        .expect("read every object from >256 MiB flat pack under default limits");
    assert_eq!(seen, N_OBJS);
    assert!(
        reader.cache_bytes() <= Limits::default().max_cache_bytes,
        "cache_bytes {} exceeded default max_cache_bytes {}",
        reader.cache_bytes(),
        Limits::default().max_cache_bytes
    );
}

/// Write-time builder enforcement: `PackBuilder` MUST refuse anything a default reader could not read
/// (e.g., an object spanning > `max_blocks_per_read` blocks or exceeding `max_object_len`).
#[test]
fn builder_refuses_packs_unreadable_under_default_limits() {
    // Case 1: Object spanning > 64 blocks (with 4 KiB blocks and ~360 KiB unique content)
    let mut opts = PackOptions::live();
    opts.block_target_bytes = 4096;
    opts.block_codec = CODEC_RAW_1.to_string();
    opts.enable_unwrap = false;
    opts.enable_objref = false;
    opts.enable_ids = false;
    opts.enable_wrt = false;
    opts.pack_search = SearchIndexConfig::disabled();

    let mut b_blocks = PackBuilder::new(opts.clone());
    let mut big_md = String::with_capacity(400_000);
    for sec in 0..320u32 {
        big_md.push_str(&format!(
            "## Section {sec:04}\nUnique multi-block text payload {:016x} {:016x} {:016x}.\n{}\n\n",
            (sec as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
            (sec as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9),
            (sec as u64).wrapping_mul(0x94D0_49BB_1331_11EB),
            "x".repeat(1100)
        ));
    }
    b_blocks.add_object(big_md.into_bytes());
    let res = b_blocks.build_flat();
    assert!(
        matches!(
            res,
            Err(PackError::AllocationLimitExceeded("max_blocks_per_read"))
        ),
        "builder must refuse object spanning >64 blocks at write time, got {:?}",
        res.err()
    );

    // Case 2: Object exceeding limits.max_object_len refused at write time
    let mut opts_len = opts;
    opts_len.limits.max_object_len = 4096;
    let mut b_len = PackBuilder::new(opts_len);
    b_len.add_object(vec![b'Z'; 8192]);
    let res_len = b_len.build_flat();
    assert!(
        matches!(
            res_len,
            Err(PackError::AllocationLimitExceeded("object raw_len"))
        ),
        "builder must refuse object exceeding max_object_len at write time, got {:?}",
        res_len.err()
    );
}

/// Property test: across 64 seeded arbitrary builder configurations (including aggressive small
/// block sizes, randomized tighter `max_total_alloc`/`max_table_len` bounds, and generated sizes
/// reaching `Limits::default().max_total_alloc`), EVERY `Ok` output produced by `PackBuilder` MUST
/// be openable and readable bit-for-bit by a default `PackReader` under `Limits::default()` and
/// under the builder's effective limits.
#[test]
fn property_builder_output_always_readable_by_default_reader() {
    let mut ok_cases = 0usize;
    let mut refused_cases = 0usize;
    let mut reached_alloc_limit_ok = 0usize;
    let mut reached_default_alloc_ok = 0usize;
    let mut reached_default_alloc_refused = 0usize;
    let default_limits = Limits::default();

    for case_idx in 0..64u64 {
        let seed = 0xB01D_CAFE_0000_0001u64.wrapping_add(case_idx.wrapping_mul(0x9E37_79B9));
        let mut rng = PropRng::new(seed);

        let mut opts = PackOptions::live();
        opts.pack_search = SearchIndexConfig::disabled();
        opts.external_search = SearchIndexConfig::disabled();

        let mut expected: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
        let mut is_default_limit_scale = false;

        if case_idx < 48 {
            opts.block_target_bytes = if case_idx.is_multiple_of(6) {
                4096
            } else {
                match rng.range(4) {
                    0 => 4096,
                    1 => 8192,
                    2 => 32_768,
                    _ => 262_144,
                }
            };
            opts.block_codec = if rng.gen_bool(50) {
                CODEC_RAW_1.to_string()
            } else {
                CODEC_ZSTD_1.to_string()
            };
            // Deliberately test that even if a caller passes looser options.limits, the builder
            // STILL refuses packs that a default reader could not read!
            if rng.gen_bool(25) {
                opts.limits.max_blocks_per_read = 512;
            }
        } else if case_idx < 60 {
            // Limit-reaching cases across varied tighter max_total_alloc / max_table_len bounds
            opts.block_codec = CODEC_RAW_1.to_string();
            opts.meta_codec = CODEC_ZSTD_1.to_string();
            opts.enable_unwrap = false;
            opts.enable_chunk = false;
            opts.enable_objref = false;
            opts.enable_ids = false;
            opts.enable_wrt = false;
            let alloc_bound = match (case_idx - 48) % 4 {
                0 => 64 * 1024,
                1 => 256 * 1024,
                2 => 1024 * 1024,
                _ => 2 * 1024 * 1024,
            };
            opts.limits.max_total_alloc = alloc_bound;
            if rng.gen_bool(40) {
                opts.limits.max_table_len = alloc_bound / 4;
            }
        } else {
            // Default-limit scale cases: generated sizes intentionally straddle
            // `Limits::default().max_total_alloc` (256 MiB) with real manifest versions!
            is_default_limit_scale = true;
            opts.block_codec = CODEC_RAW_1.to_string();
            opts.meta_codec = CODEC_ZSTD_1.to_string();
            opts.enable_unwrap = false;
            opts.enable_chunk = false;
            opts.enable_objref = false;
            opts.enable_ids = false;
            opts.enable_wrt = false;
        }

        let effective_limits = opts.limits.min_with(&default_limits);
        let mut builder =
            PackBuilder::with_codecs(opts.clone(), CodecRegistry::with_defaults(1, 1, false));

        if case_idx < 48 {
            let n_objs = 1 + rng.range(16);
            for j in 0..n_objs {
                let body: Vec<u8> = if case_idx.is_multiple_of(6) && j == 0 {
                    // Intentionally large multi-section doc that may span >64 small blocks
                    let mut s = String::with_capacity(320_000);
                    for sec in 0..280u32 {
                        s.push_str(&format!(
                            "## S{sec:03}\n{:016x} {}\n\n",
                            rng.next_u64(),
                            "p".repeat(1050)
                        ));
                    }
                    s.into_bytes()
                } else {
                    let len = rng.range(12_000);
                    (0..len).map(|_| rng.next_u64() as u8).collect()
                };
                let sha = builder.add_version(
                    format!("T{}", rng.range(4)),
                    format!("doc-{}", rng.range(4)),
                    format!("v{j:03}"),
                    None,
                    "application/octet-stream",
                    body.clone(),
                );
                expected.insert(sha, body);
            }
        } else if case_idx < 60 {
            // Generate ~70%..130% of effective_limits.max_total_alloc in manifest + ref_graph + objects
            let pct = 70 + rng.range(61);
            let target_bytes = effective_limits.max_total_alloc * pct / 100;
            let n_rows = (target_bytes / 290).max(16);
            let n_unique = (n_rows / 4).clamp(1, 512);
            let mut shas = Vec::with_capacity(n_unique);
            for u in 0..n_unique {
                let body = format!("obj-{case_idx}-{u}-{:016x}", rng.next_u64()).into_bytes();
                let sha = builder.add_object(body.clone());
                expected.insert(sha, body);
                shas.push(sha);
            }
            let task: SharedStr = format!("T{case_idx}").into();
            let slug: SharedStr = "prop-limit".into();
            let mime: SharedStr = "text/plain".into();
            let pad_v = "x".repeat(4 + rng.range(24));
            for j in 0..n_rows {
                let sha = shas[j % n_unique];
                let byte_size = expected[&sha].len() as u64;
                builder.add_manifest_row(ManifestRow {
                    task: task.clone(),
                    slug: slug.clone(),
                    version_uid: format!("v{j:06}-{pad_v}"),
                    parent_version_uid: if j == 0 {
                        None
                    } else {
                        Some(format!("v{:06}-{pad_v}", j - 1))
                    },
                    mime: mime.clone(),
                    sha256: sha,
                    byte_size,
                });
            }
            if rng.gen_bool(50) {
                for e in 0..(n_rows / 8) {
                    builder.add_ref_edge(format!("v{e:06}"), format!("v{:06}", e + 1), "link");
                }
            }
        } else {
            // Straddle default 256 MiB max_total_alloc: alternating below (~95%) and above (~104%)
            let body =
                format!("default-limit-prop-{case_idx}-{:016x}", rng.next_u64()).into_bytes();
            let byte_size = body.len() as u64;
            let sha = builder.add_object(body.clone());
            expected.insert(sha, body);
            let task: SharedStr = "T853".into();
            let slug: SharedStr = format!("prop-default-{case_idx}").into();
            let mime: SharedStr = "text/plain".into();
            // Each row with 16-byte version_uid + 16-byte parent_version_uid charges ~209 B total
            // (136 B ManifestRow + 32 B strings + ~41 B wire bytes).
            let target_pct = if case_idx.is_multiple_of(2) {
                94 + rng.range(4)
            } else {
                101 + rng.range(4)
            };
            let n_rows = (default_limits.max_total_alloc / 209) * target_pct / 100;
            for j in 0..n_rows {
                builder.add_manifest_row(ManifestRow {
                    task: task.clone(),
                    slug: slug.clone(),
                    version_uid: format!("ver-{j:012}"),
                    parent_version_uid: if j == 0 {
                        None
                    } else {
                        Some(format!("ver-{:012}", j - 1))
                    },
                    mime: mime.clone(),
                    sha256: sha,
                    byte_size,
                });
            }
        }

        match builder.build_flat() {
            Err(PackError::AllocationLimitExceeded(_)) => {
                refused_cases += 1;
                if is_default_limit_scale {
                    reached_default_alloc_refused += 1;
                }
            }
            Err(other) => {
                panic!("unexpected builder error on seed=0x{seed:016x}: {other}");
            }
            Ok((flat, _)) => {
                ok_cases += 1;
                if case_idx >= 48 {
                    let (tables_chk, _) = builder
                        .build_tables_unchecked(&Limits {
                            max_total_alloc: usize::MAX,
                            max_table_len: usize::MAX,
                            ..default_limits
                        })
                        .unwrap();
                    let peak = tables_chk
                        .flat_open_peak_alloc_bytes(
                            &opts.meta_codec,
                            &CodecRegistry::with_defaults(1, 1, false),
                        )
                        .unwrap();
                    assert!(
                        peak <= effective_limits.max_total_alloc,
                        "builder produced peak {peak} > effective max_total_alloc {} on seed=0x{seed:016x}",
                        effective_limits.max_total_alloc
                    );
                    if peak >= effective_limits.max_total_alloc * 75 / 100 {
                        reached_alloc_limit_ok += 1;
                    }
                    if is_default_limit_scale {
                        reached_default_alloc_ok += 1;
                    }
                }
                let mut reader = PackReader::from_flat_owned_with(
                    flat,
                    CodecRegistry::default(),
                    StageRegistry::default(),
                    effective_limits,
                )
                .unwrap_or_else(|e| {
                    panic!("reader failed to open builder output on seed=0x{seed:016x}: {e}")
                });
                assert_eq!(reader.object_count(), expected.len());
                for (sha, want) in &expected {
                    let got = reader.get(sha, None).unwrap_or_else(|e| {
                        panic!("reader failed to get object on seed=0x{seed:016x}: {e}")
                    });
                    assert_eq!(&got, want, "byte mismatch on seed=0x{seed:016x}");
                }
            }
        }
    }
    assert!(ok_cases > 0, "expected readable builder outputs");
    assert!(refused_cases > 0, "expected write-time limit refusals");
    assert!(
        reached_alloc_limit_ok > 0,
        "expected Ok cases near max_total_alloc"
    );
    assert!(
        reached_default_alloc_ok > 0,
        "expected Ok cases near Limits::default().max_total_alloc"
    );
    assert!(
        reached_default_alloc_refused > 0,
        "expected write-time refusals above Limits::default().max_total_alloc"
    );
}

/// Exact boundary test under `Limits::default()`:
/// Verifies that the writer's check and the reader's `AllocBudget` accounting agree to the exact
/// single byte and exact version-row count at `Limits::default().max_total_alloc` (256 MiB):
/// 1. Exact byte boundary (`limit - 1`, `limit`, `limit + 1`) on a chained small-version pack.
/// 2. Exact version-row boundary (`N_max - 1`, `N_max`, `N_max + 1`) on distinct small versions.
/// Every accepted pack is opened with `PackReader::from_flat_owned` (`Limits::default()`) and read
/// back bit-for-bit; every over-limit pack is refused at write time with `AllocationLimitExceeded`.
#[test]
fn builder_default_limits_exact_boundary_under_at_over() {
    let default_limits = Limits::default();
    let limit = default_limits.max_total_alloc;
    let unbounded = Limits {
        max_total_alloc: usize::MAX,
        max_table_len: usize::MAX,
        ..default_limits
    };

    let mut opts = PackOptions::live();
    opts.block_codec = CODEC_RAW_1.to_string();
    opts.meta_codec = CODEC_ZSTD_1.to_string();
    opts.enable_unwrap = false;
    opts.enable_chunk = false;
    opts.enable_objref = false;
    opts.enable_ids = false;
    opts.enable_wrt = false;
    opts.pack_search = SearchIndexConfig::disabled();
    opts.external_search = SearchIndexConfig::disabled();
    let codecs = CodecRegistry::with_defaults(1, 1, false);

    let mut builder = PackBuilder::with_codecs(opts, CodecRegistry::with_defaults(1, 1, false));
    let mut count = 0usize;
    let mut first_sample: Option<([u8; 32], Vec<u8>)> = None;
    let mut mid_sample: Option<([u8; 32], Vec<u8>)> = None;
    let mut last_sample: Option<([u8; 32], Vec<u8>)> = None;

    let add_small_versions = |b: &mut PackBuilder,
                              cur: &mut usize,
                              target: usize,
                              first: &mut Option<([u8; 32], Vec<u8>)>,
                              mid: &mut Option<([u8; 32], Vec<u8>)>,
                              last: &mut Option<([u8; 32], Vec<u8>)>| {
        while *cur < target {
            let i = *cur;
            let mut body = [0u8; 16];
            body[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            body[8..16]
                .copy_from_slice(&((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
            let body_vec = body.to_vec();
            let sha = b.add_version(
                "T853",
                "boundary",
                format!("v{i:07}"),
                if i == 0 {
                    None
                } else {
                    Some(format!("v{:07}", i - 1))
                },
                "text/plain",
                body_vec.clone(),
            );
            if i == 0 {
                *first = Some((sha, body_vec));
            } else if i == 400_000 {
                *mid = Some((sha, body_vec));
            } else {
                *last = Some((sha, body_vec));
            }
            *cur += 1;
        }
    };

    let measure_peak = |b: &PackBuilder| -> usize {
        let (tables, _) = b.build_tables_unchecked(&unbounded).unwrap();
        tables
            .flat_open_peak_alloc_bytes(CODEC_ZSTD_1, &codecs)
            .unwrap()
    };

    // 1. Seed 780,000 distinct small versions (safely under 256 MiB) and jump close to the limit.
    add_small_versions(
        &mut builder,
        &mut count,
        780_000,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let peak_0 = measure_peak(&builder);
    assert!(
        peak_0 < limit,
        "seed pack {peak_0} should sit below {limit}"
    );
    let per_row_est = peak_0 / count + 2;
    let jump_1 = count + ((limit - peak_0) / per_row_est).saturating_sub(12);
    add_small_versions(
        &mut builder,
        &mut count,
        jump_1,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let peak_1 = measure_peak(&builder);
    assert!(
        peak_1 < limit,
        "jump_1 peak {peak_1} should sit below {limit}"
    );
    let slope = ((peak_1 - peak_0) / (count - 780_000).max(1)).max(1);
    // Land ~6 rows below N_max (leaving ~1,800..2,800 B headroom for exact byte-level padding)
    let rem_1 = limit - peak_1;
    let jump_2 = count + (rem_1 / (slope + 1)).saturating_sub(6);
    add_small_versions(
        &mut builder,
        &mut count,
        jump_2,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let base_peak = measure_peak(&builder);
    assert!(
        base_peak + 700 <= limit,
        "expected >=700 B headroom before byte-exact pad, got peak={base_peak} limit={limit}"
    );

    // Helper: set exact metadata padding to raise open-time peak by exact `delta` bytes (delta >= 630).
    let entry_base = std::mem::size_of::<(String, Vec<u8>)>() + 1 + 4 + 2 + 4;
    let set_exact_pad = |b: &mut PackBuilder, delta: usize| {
        b.remove_meta("pad1");
        b.remove_meta("pad2");
        if (delta - entry_base).is_multiple_of(2) {
            let v1 = (delta - entry_base) / 2;
            assert!(v1 >= 128 && v1 < 16_384);
            b.add_meta("pad1", vec![b'P'; v1]);
        } else {
            let pad1_cost = entry_base + 2 * 128;
            let rem = delta - pad1_cost;
            assert!((rem - entry_base).is_multiple_of(2));
            let v2 = (rem - entry_base) / 2;
            assert!(v2 >= 128 && v2 < 16_384);
            b.add_meta("pad1", vec![b'P'; 128]);
            b.add_meta("pad2", vec![b'Q'; v2]);
        }
    };

    let verify_readback = |flat: Vec<u8>,
                           want_versions: usize,
                           s_first: &([u8; 32], Vec<u8>),
                           s_mid: &([u8; 32], Vec<u8>),
                           s_last: &([u8; 32], Vec<u8>)| {
        let mut reader = PackReader::from_flat_owned(flat)
            .expect("default reader must open pack accepted by builder");
        assert_eq!(reader.list_manifest().len(), want_versions);
        assert_eq!(reader.object_count(), want_versions);
        for (sha, want) in [s_first, s_mid, s_last] {
            assert_eq!(
                reader.read(sha, None, &default_limits),
                ReadOutcome::Found(want.clone())
            );
        }
    };

    let s_first = first_sample.clone().unwrap();
    let s_mid = mid_sample.clone().unwrap();
    let s_last_base = last_sample.clone().unwrap();

    // 2. Byte-exact boundary under Limits::default(): limit - 1 (under), limit (at), limit + 1 (over)
    let gap = limit - base_peak;
    set_exact_pad(&mut builder, gap - 1);
    assert_eq!(measure_peak(&builder), limit - 1);
    let (flat_under_1b, _) = builder
        .build_flat()
        .expect("peak == limit - 1 must build under default limits");
    verify_readback(flat_under_1b, count, &s_first, &s_mid, &s_last_base);

    set_exact_pad(&mut builder, gap);
    assert_eq!(measure_peak(&builder), limit);
    let (flat_at_exact, _) = builder
        .build_flat()
        .expect("peak == limit (exact boundary) must build under default limits");
    verify_readback(flat_at_exact, count, &s_first, &s_mid, &s_last_base);

    set_exact_pad(&mut builder, gap + 1);
    assert_eq!(measure_peak(&builder), limit + 1);
    let res_over_1b = builder.build_flat();
    assert!(
        matches!(res_over_1b, Err(PackError::AllocationLimitExceeded(_))),
        "peak == limit + 1 must be refused at write time, got {:?}",
        res_over_1b.err()
    );

    // 3. Version-row boundary (without padding): find N_max where N_max - 1 & N_max open and N_max + 1 fails
    builder.remove_meta("pad1");
    builder.remove_meta("pad2");
    let mut prev_ok_count = count;
    let mut prev_ok_last = s_last_base;
    let mut last_ok_count = count;
    let mut last_ok_last = prev_ok_last.clone();
    loop {
        let next_n = count + 1;
        add_small_versions(
            &mut builder,
            &mut count,
            next_n,
            &mut first_sample,
            &mut mid_sample,
            &mut last_sample,
        );
        let p = measure_peak(&builder);
        if p > limit {
            // We just stepped from N_max to N_max + 1!
            let res_over_row = builder.build_flat();
            assert!(
                matches!(res_over_row, Err(PackError::AllocationLimitExceeded(_))),
                "N_max + 1 ({count} versions, peak={p}) must be refused at write time, got {:?}",
                res_over_row.err()
            );
            break;
        }
        prev_ok_count = last_ok_count;
        prev_ok_last = last_ok_last;
        last_ok_count = count;
        last_ok_last = last_sample.clone().unwrap();
    }
    assert!(last_ok_count > prev_ok_count);
    drop(builder);

    // Rebuild just-under (N_max - 1) and exact-row (N_max) without padding and read each back!
    let mut b_row = PackBuilder::with_codecs(
        {
            let mut o = PackOptions::live();
            o.block_codec = CODEC_RAW_1.to_string();
            o.meta_codec = CODEC_ZSTD_1.to_string();
            o.enable_unwrap = false;
            o.enable_chunk = false;
            o.enable_objref = false;
            o.enable_ids = false;
            o.enable_wrt = false;
            o.pack_search = SearchIndexConfig::disabled();
            o.external_search = SearchIndexConfig::disabled();
            o
        },
        codecs,
    );
    let mut c_row = 0usize;
    let mut f_row = None;
    let mut m_row = None;
    let mut l_row = None;
    add_small_versions(
        &mut b_row,
        &mut c_row,
        prev_ok_count,
        &mut f_row,
        &mut m_row,
        &mut l_row,
    );
    let (flat_under_row, _) = b_row
        .build_flat()
        .expect("N_max - 1 small versions must build under default limits");
    verify_readback(
        flat_under_row,
        prev_ok_count,
        &f_row.clone().unwrap(),
        &m_row.clone().unwrap(),
        &prev_ok_last,
    );

    add_small_versions(
        &mut b_row,
        &mut c_row,
        last_ok_count,
        &mut f_row,
        &mut m_row,
        &mut l_row,
    );
    let (flat_at_row, _) = b_row
        .build_flat()
        .expect("N_max small versions must build under default limits");
    verify_readback(
        flat_at_row,
        last_ok_count,
        &f_row.unwrap(),
        &m_row.unwrap(),
        &last_ok_last,
    );

    let mut dummy_first = None;
    let mut dummy_mid = None;
    let mut dummy_last = None;
    add_small_versions(
        &mut b_row,
        &mut c_row,
        last_ok_count + 1,
        &mut dummy_first,
        &mut dummy_mid,
        &mut dummy_last,
    );
    assert!(
        matches!(
            b_row.build_flat(),
            Err(PackError::AllocationLimitExceeded(_))
        ),
        "N_max + 1 small versions must be refused by builder"
    );
}

/// AC2: Hostile pack with 1 KiB manifest dictionary entries (task, slug, mime) referenced by
/// tens of thousands of rows MUST intern strings (no string cloning) AND charge every row to
/// `Limits::max_total_alloc`, refusing at a small bound with `AllocationLimitExceeded`.
#[test]
fn hostile_manifest_string_clone_bomb_rejected_at_small_bound() {
    let mut b = PackBuilder::new(PackOptions::live());
    let sha = b.add_object(b"anchor payload".to_vec());
    let (mut tables, _) = b.build_tables().unwrap();

    // 20,000 manifest rows all referencing the same 1 KiB task, slug, and mime (~60 MiB if cloned!)
    let big_task: SharedStr = "t".repeat(1000).into();
    let big_slug: SharedStr = "s".repeat(1000).into();
    let big_mime: SharedStr = "m".repeat(1000).into();
    tables.manifest = (0..20_000u32)
        .map(|i| ManifestRow {
            task: big_task.clone(),
            slug: big_slug.clone(),
            version_uid: format!("v{i}"),
            parent_version_uid: None,
            mime: big_mime.clone(),
            sha256: sha,
            byte_size: 14,
        })
        .collect();

    let codecs = CodecRegistry::with_defaults(1, 1, false);
    let flat = tables.to_flat_bytes(CODEC_ZSTD_1, &codecs).unwrap();
    // Compressed flat pack is tiny (well under 256 KiB)!
    assert!(
        flat.len() < 256 * 1024,
        "hostile manifest flat pack should be tiny, got {} bytes",
        flat.len()
    );

    // 1. Small working-memory bound (256 KiB) MUST refuse cleanly with AllocationLimitExceeded!
    let small_limits = Limits {
        max_total_alloc: 256 * 1024,
        ..Default::default()
    };
    let res_reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        small_limits,
    );
    assert!(
        matches!(res_reader, Err(PackError::AllocationLimitExceeded(_))),
        "hostile manifest bomb must fail at 256 KiB bound, got {:?}",
        res_reader.err()
    );
    let res_tables = PackTables::from_flat_bytes(&flat, &CodecRegistry::default(), &small_limits);
    assert!(
        matches!(res_tables, Err(PackError::AllocationLimitExceeded(_))),
        "PackTables::from_flat_bytes must also reject hostile manifest bomb at 256 KiB bound"
    );

    // 2. When opened with a budget sufficient for interned row structs (8 MiB << 60 MiB cloned!),
    //    verify all 20,000 rows share ONE interned allocation per dictionary string!
    let intern_limits = Limits {
        max_total_alloc: 8 * 1024 * 1024,
        ..Default::default()
    };
    let reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        intern_limits,
    )
    .expect("interned manifest must fit easily in 8 MiB budget");
    let rows = reader.list_manifest();
    assert_eq!(rows.len(), 20_000);
    for row in &rows[1..] {
        assert!(rows[0].task.ptr_eq(&row.task));
        assert!(rows[0].slug.ptr_eq(&row.slug));
        assert!(rows[0].mime.ptr_eq(&row.mime));
    }
}

/// AC2: Hostile pack whose `stage_dict` holds a 128-byte stage name repeated 64 times across
/// thousands of objects MUST intern stage strings AND charge allocations to `Limits::max_total_alloc`,
/// refusing cleanly at a small bound.
#[test]
fn hostile_object_stage_string_clone_bomb_rejected_at_small_bound() {
    let b = PackBuilder::new(PackOptions::live());
    let (mut tables, _) = b.build_tables().unwrap();

    // Create 6,000 objects each declaring 64 references to a 120-byte stage string (~46 MiB if cloned!)
    let big_stage: SharedStr = "s".repeat(120).into();
    let stages_64 = vec![big_stage.clone(); 64];
    tables.objects = (0..6_000u32)
        .map(|i| {
            let mut sha = [0u8; 32];
            sha[0..4].copy_from_slice(&i.to_le_bytes());
            ObjectRow {
                id: i,
                sha256: sha,
                raw_len: 0,
                block: 0,
                start: 0,
                len: 0,
                stages: stages_64.clone(),
                slice_chunks: Vec::new(),
                unwrap_tree: None,
            }
        })
        .collect();

    let codecs = CodecRegistry::with_defaults(1, 1, false);
    let flat = tables.to_flat_bytes(CODEC_ZSTD_1, &codecs).unwrap();
    // Compressed flat pack is tiny!
    assert!(
        flat.len() < 256 * 1024,
        "hostile stage-bomb flat pack should be tiny, got {} bytes",
        flat.len()
    );

    // 1. Small bound (256 KiB) MUST reject BOTH PackReader::from_flat_with AND PackTables::from_flat_bytes!
    let small_limits = Limits {
        max_total_alloc: 256 * 1024,
        ..Default::default()
    };
    let res_reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        small_limits,
    );
    assert!(
        matches!(res_reader, Err(PackError::AllocationLimitExceeded(_))),
        "hostile stage bomb must fail PackReader at 256 KiB bound, got {:?}",
        res_reader.err()
    );
    let res_tables = PackTables::from_flat_bytes(&flat, &CodecRegistry::default(), &small_limits);
    assert!(
        matches!(res_tables, Err(PackError::AllocationLimitExceeded(_))),
        "hostile stage bomb must fail PackTables at 256 KiB bound, got {:?}",
        res_tables.err()
    );

    // 2. When opened under a modest budget (4 MiB << 46 MiB cloned), verify paged stage strings are interned!
    let modest_limits = Limits {
        max_total_alloc: 4 * 1024 * 1024,
        ..Default::default()
    };
    let mut reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        modest_limits,
    )
    .expect("paged/interned stage bomb must fit in 4 MiB without cloning 46 MiB");
    let shas = reader.list_objects();
    let r0 = reader.object_row(&shas[0]).unwrap();
    let r1 = reader.object_row(&shas[1]).unwrap();
    assert_eq!(r0.stages.len(), 64);
    assert!(r0.stages[0].ptr_eq(&r0.stages[63]));
    assert!(r0.stages[0].ptr_eq(&r1.stages[0]));
}
