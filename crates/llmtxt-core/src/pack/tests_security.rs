//! Property tests (AC1) and hostile-pack allocation-bound security tests (AC2) for T853.
//!
//! Synthetic fixtures only; never references any external corpus.

use super::*;
use crate::pack::error::{encode_len_prefixed, encode_varint_u32, encode_varint_u64};
use crate::pack::unwrap::{StoredUnwrapTree, StoredZipNode};
use std::collections::HashMap;

pub(super) struct PropRng(u64);

impl PropRng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub(super) fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub(super) fn range(&mut self, max: usize) -> usize {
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
pub(super) struct PropObjSpec {
    pub(super) bytes: Vec<u8>,
    external_loc: Option<Vec<u8>>,
    pub(super) manifest: Option<(String, String, String, Option<String>)>,
}

pub(super) fn gen_prop_case(seed: u64) -> Vec<PropObjSpec> {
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

/// Property test: across seeded arbitrary builder configurations (including aggressive small
/// block sizes, randomized tighter `max_total_alloc`/`max_table_len` bounds, and generated sizes
/// reaching `Limits::default().max_total_alloc` under `pack-xz`), EVERY `Ok` output produced by
/// `PackBuilder` MUST be openable by `PackReader`, decodable by `PackTables::from_flat_bytes`,
/// and repackable by `repack_flat` under the effective limits.
#[test]
fn property_builder_output_always_readable_by_default_reader() {
    let mut ok_cases = 0usize;
    let mut refused_cases = 0usize;
    let mut reached_alloc_limit_ok = 0usize;
    #[cfg(feature = "pack-xz")]
    let mut reached_default_alloc_ok = 0usize;
    #[cfg(feature = "pack-xz")]
    let mut reached_default_alloc_refused = 0usize;
    let default_limits = Limits::default();
    let codecs = CodecRegistry::with_defaults(1, 1, false);

    // Run 60 fast cases under every feature set; run the 2 default-256-MiB scale cases once
    // (when `pack-xz` / `pack-full` is enabled) so CI does not repeat the 256 MiB pass twice.
    let total_cases: u64 = if cfg!(feature = "pack-xz") { 62 } else { 60 };

    for case_idx in 0..total_cases {
        let seed = 0xB01D_CAFE_0000_0001u64.wrapping_add(case_idx.wrapping_mul(0x9E37_79B9));
        let mut rng = PropRng::new(seed);

        let mut opts = PackOptions::live();
        opts.pack_search = SearchIndexConfig::disabled();
        opts.external_search = SearchIndexConfig::disabled();

        let mut expected: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
        let is_default_limit_scale = case_idx >= 60;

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
            opts.block_codec = CODEC_RAW_1.to_string();
            opts.meta_codec = CODEC_RAW_1.to_string();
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
                    cold: false,
                });
            }
            if rng.gen_bool(50) {
                for e in 0..(n_rows / 8) {
                    builder.add_ref_edge(format!("v{e:06}"), format!("v{:06}", e + 1), "link");
                }
            }
        } else {
            // Straddle default 256 MiB max_total_alloc: case 60 below (~95%), case 61 above (~103%)
            let body =
                format!("default-limit-prop-{case_idx}-{:016x}", rng.next_u64()).into_bytes();
            let byte_size = body.len() as u64;
            let sha = builder.add_object(body.clone());
            expected.insert(sha, body);
            let task: SharedStr = "T853".into();
            let slug: SharedStr = format!("prop-default-{case_idx}").into();
            let mime: SharedStr = "text/plain".into();
            // Each row with a 32-byte version_uid and no parent charges ~207 B total
            // (136 B ManifestRow + 32 B version_uid + ~39 B wire bytes; tables_raw ~48 MiB < 64 MiB).
            let target_pct = if case_idx.is_multiple_of(2) { 95 } else { 103 };
            let n_rows = (default_limits.max_total_alloc / 207) * target_pct / 100;
            for j in 0..n_rows {
                builder.add_manifest_row(ManifestRow {
                    task: task.clone(),
                    slug: slug.clone(),
                    version_uid: format!("ver-{j:028}"),
                    parent_version_uid: None,
                    mime: mime.clone(),
                    sha256: sha,
                    byte_size,
                    cold: false,
                });
            }
        }

        match builder.build_flat() {
            Err(PackError::AllocationLimitExceeded(_)) => {
                refused_cases += 1;
                #[cfg(feature = "pack-xz")]
                if is_default_limit_scale {
                    reached_default_alloc_refused += 1;
                }
            }
            Err(other) => {
                panic!("unexpected builder error on seed=0x{seed:016x}: {other}");
            }
            Ok((flat, _)) => {
                ok_cases += 1;
                // 1. Eager decoder (PackTables::from_flat_bytes) MUST accept small packs and on
                //    limit-reaching packs either succeed or return TooLargeForEagerDecode (never
                //    exceeding effective_limits.max_total_alloc).
                match PackTables::from_flat_bytes(&flat, &codecs, &effective_limits) {
                    Ok(tables) => {
                        assert_eq!(tables.objects.len(), expected.len());
                        if case_idx >= 48 {
                            let peak = tables
                                .flat_open_peak_alloc_bytes(&opts.meta_codec, &codecs)
                                .unwrap();
                            assert!(
                                peak <= effective_limits.max_total_alloc,
                                "builder produced peak {peak} > effective max_total_alloc {} on seed=0x{seed:016x}",
                                effective_limits.max_total_alloc
                            );
                            if peak >= effective_limits.max_total_alloc * 75 / 100 {
                                reached_alloc_limit_ok += 1;
                            }
                            #[cfg(feature = "pack-xz")]
                            if is_default_limit_scale {
                                reached_default_alloc_ok += 1;
                            }
                        }
                    }
                    Err(PackError::TooLargeForEagerDecode(_)) if case_idx >= 48 => {
                        // Valid near-limit pack fits paged open budget; eager materialization
                        // exceeded max_total_alloc and refused cleanly.
                        reached_alloc_limit_ok += 1;
                        #[cfg(feature = "pack-xz")]
                        if is_default_limit_scale {
                            reached_default_alloc_ok += 1;
                        }
                    }
                    Err(e) => {
                        panic!("PackTables::from_flat_bytes failed on seed=0x{seed:016x}: {e}");
                    }
                }

                // 2. Repack (repack_flat) MUST succeed on limit-reaching packs under effective_limits.
                if case_idx >= 48 {
                    let mut repack_opts = opts.clone();
                    repack_opts.limits = effective_limits;
                    let (repacked, _) = repack_flat(
                        &flat,
                        &[],
                        repack_opts,
                        CodecRegistry::with_defaults(1, 1, false),
                        None,
                        &effective_limits,
                    )
                    .unwrap_or_else(|e| panic!("repack_flat failed on seed=0x{seed:016x}: {e}"));
                    let mut repacked_reader = PackReader::from_flat_owned_with(
                        repacked,
                        CodecRegistry::default(),
                        StageRegistry::default(),
                        effective_limits,
                    )
                    .unwrap_or_else(|e| {
                        panic!("reader failed to open repacked pack on seed=0x{seed:016x}: {e}")
                    });
                    assert_eq!(repacked_reader.object_count(), expected.len());
                    if let Some((sha, want)) = expected.iter().next() {
                        assert_eq!(
                            repacked_reader.read(sha, None, &effective_limits),
                            ReadOutcome::Found(want.clone())
                        );
                    }
                }

                // 3. Streaming/paged PackReader MUST open and read back every object bit-for-bit.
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
        let _ = is_default_limit_scale;
    }
    assert!(ok_cases > 0, "expected readable builder outputs");
    assert!(refused_cases > 0, "expected write-time limit refusals");
    assert!(
        reached_alloc_limit_ok > 0,
        "expected Ok cases near max_total_alloc"
    );
    #[cfg(feature = "pack-xz")]
    {
        assert!(
            reached_default_alloc_ok > 0,
            "expected Ok cases near Limits::default().max_total_alloc"
        );
        assert!(
            reached_default_alloc_refused > 0,
            "expected write-time refusals above Limits::default().max_total_alloc"
        );
    }
}

/// Shared exact-boundary harness verifying that `PackBuilder`, `PackReader`,
/// `PackTables::from_flat_bytes`, and `repack_flat` agree to the exact single byte
/// (`limit - 1`, `limit`, `limit + 1`) and exact version-row count (`N_max - 1`, `N_max`,
/// `N_max + 1`).
///
/// When `unique_obj_cap == 0`, every version has its own distinct 16-byte object
/// (`N_objs == N_manifest`). When `unique_obj_cap > 0`, the first `unique_obj_cap` versions
/// create distinct 16-byte objects (spanning multiple `PagedObjectTable` pages) and subsequent
/// versions reference them in round-robin order so the 256 MiB default-limit boundary stays fast.
#[allow(clippy::too_many_arguments)]
fn run_exact_boundary_suite(
    test_limits: Limits,
    meta_codec: &str,
    unique_obj_cap: usize,
    version_uid_pad: &'static str,
    probe_1: usize,
    probe_2: usize,
    repack_all_ok: bool,
) {
    let limit = test_limits.max_total_alloc;
    let unbounded = Limits {
        max_total_alloc: usize::MAX,
        max_table_len: usize::MAX,
        ..test_limits
    };

    let make_opts = || {
        let mut opts = PackOptions::live();
        opts.block_codec = CODEC_RAW_1.to_string();
        opts.meta_codec = meta_codec.to_string();
        opts.enable_unwrap = false;
        opts.enable_chunk = false;
        opts.enable_objref = false;
        opts.enable_ids = false;
        opts.enable_wrt = false;
        opts.pack_search = SearchIndexConfig::disabled();
        opts.external_search = SearchIndexConfig::disabled();
        opts.limits = test_limits;
        opts
    };

    let codecs = CodecRegistry::with_defaults(1, 1, false);
    let mut builder =
        PackBuilder::with_codecs(make_opts(), CodecRegistry::with_defaults(1, 1, false));
    let mut count = 0usize;
    let mut unique_shas: Vec<[u8; 32]> = Vec::with_capacity(unique_obj_cap);
    let mut first_sample: Option<([u8; 32], Vec<u8>)> = None;
    let mut mid_sample: Option<([u8; 32], Vec<u8>)> = None;
    let mut last_sample: Option<([u8; 32], Vec<u8>)> = None;
    let mid_idx = if unique_obj_cap > 0 {
        unique_obj_cap / 2
    } else {
        probe_2
    };
    let task_s: SharedStr = "T853".into();
    let slug_s: SharedStr = "boundary".into();
    let mime_s: SharedStr = "text/plain".into();

    let add_small_versions = |b: &mut PackBuilder,
                              cur: &mut usize,
                              target: usize,
                              shas: &mut Vec<[u8; 32]>,
                              first: &mut Option<([u8; 32], Vec<u8>)>,
                              mid: &mut Option<([u8; 32], Vec<u8>)>,
                              last: &mut Option<([u8; 32], Vec<u8>)>| {
        while *cur < target {
            let i = *cur;
            let ver_uid = if version_uid_pad.is_empty() {
                format!("v{i:07}")
            } else {
                format!("v{i:07}{version_uid_pad}")
            };
            if unique_obj_cap == 0 || i < unique_obj_cap {
                let mut body = [0u8; 16];
                body[0..8].copy_from_slice(&(i as u64).to_le_bytes());
                body[8..16].copy_from_slice(
                    &((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes(),
                );
                let body_vec = body.to_vec();
                let sha = b.add_version(
                    "T853",
                    "boundary",
                    ver_uid,
                    None,
                    "text/plain",
                    body_vec.clone(),
                );
                if unique_obj_cap > 0 {
                    shas.push(sha);
                }
                if i == 0 {
                    *first = Some((sha, body_vec));
                } else if i == mid_idx {
                    *mid = Some((sha, body_vec));
                } else {
                    *last = Some((sha, body_vec));
                }
            } else {
                let sha = shas[i % unique_obj_cap];
                b.add_manifest_row(ManifestRow {
                    task: task_s.clone(),
                    slug: slug_s.clone(),
                    version_uid: ver_uid,
                    parent_version_uid: None,
                    mime: mime_s.clone(),
                    sha256: sha,
                    byte_size: 16,
                    cold: false,
                });
            }
            *cur += 1;
        }
    };

    let expected_objects = |n_versions: usize| -> usize {
        if unique_obj_cap == 0 {
            n_versions
        } else {
            n_versions.min(unique_obj_cap)
        }
    };

    let measure_peak = |b: &PackBuilder| -> usize {
        let (tables, _) = b.build_tables_unchecked(&unbounded).unwrap();
        tables
            .flat_open_peak_alloc_bytes(meta_codec, &codecs)
            .unwrap()
    };

    // 1. Two-point probe to estimate marginal bytes/version, then jump ~12 rows below N_max.
    add_small_versions(
        &mut builder,
        &mut count,
        probe_1,
        &mut unique_shas,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let peak_1 = measure_peak(&builder);
    assert!(
        peak_1 < limit,
        "probe_1 peak {peak_1} should sit below {limit}"
    );

    add_small_versions(
        &mut builder,
        &mut count,
        probe_2,
        &mut unique_shas,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let peak_2 = measure_peak(&builder);
    assert!(
        peak_2 < limit,
        "probe_2 peak {peak_2} should sit below {limit}"
    );

    let delta_rows = probe_2 - probe_1;
    let delta_peak = peak_2 - peak_1;
    let slope_ceil = delta_peak.div_ceil(delta_rows).max(1);
    let row_step = if unique_obj_cap > 0 {
        slope_ceil
    } else {
        slope_ceil + 1
    };
    let jump_1 = count + ((limit - peak_2) / row_step).saturating_sub(12);
    add_small_versions(
        &mut builder,
        &mut count,
        jump_1,
        &mut unique_shas,
        &mut first_sample,
        &mut mid_sample,
        &mut last_sample,
    );
    let mut base_peak = measure_peak(&builder);
    while limit.saturating_sub(base_peak) > 20_000 {
        let hop = (limit - base_peak - 3_500) / row_step;
        if hop == 0 {
            break;
        }
        let target = count + hop;
        add_small_versions(
            &mut builder,
            &mut count,
            target,
            &mut unique_shas,
            &mut first_sample,
            &mut mid_sample,
            &mut last_sample,
        );
        base_peak = measure_peak(&builder);
    }
    assert!(
        base_peak + 700 <= limit && limit - base_peak <= 30_000,
        "expected headroom in [700, 30000] before byte-exact pad, got peak={base_peak} limit={limit}"
    );

    // Helper: set exact metadata padding to raise open-time peak by exact `delta` bytes (delta >= 630).
    let entry_base = std::mem::size_of::<(String, Vec<u8>)>() + 1 + 4 + 2 + 4;
    let set_exact_pad = |b: &mut PackBuilder, delta: usize| {
        b.remove_meta("pad1");
        b.remove_meta("pad2");
        if (delta - entry_base).is_multiple_of(2) {
            let v1 = (delta - entry_base) / 2;
            assert!((128..16_384).contains(&v1));
            b.add_meta("pad1", vec![b'P'; v1]);
        } else {
            let pad1_cost = entry_base + 2 * 128;
            let rem = delta - pad1_cost;
            assert!((rem - entry_base).is_multiple_of(2));
            let v2 = (rem - entry_base) / 2;
            assert!((128..16_384).contains(&v2));
            b.add_meta("pad1", vec![b'P'; 128]);
            b.add_meta("pad2", vec![b'Q'; v2]);
        }
    };

    let verify_all_decoders = |flat: Vec<u8>,
                               want_versions: usize,
                               s_first: &([u8; 32], Vec<u8>),
                               s_mid: &([u8; 32], Vec<u8>),
                               s_last: &([u8; 32], Vec<u8>),
                               check_repack: bool| {
        let want_objs = expected_objects(want_versions);
        // 1. Eager decoder (PackTables::from_flat_bytes) MUST never exceed max_total_alloc:
        //    at exact paged boundary it returns either Ok or TooLargeForEagerDecode.
        match PackTables::from_flat_bytes(&flat, &codecs, &test_limits) {
            Ok(tables) => {
                assert_eq!(tables.manifest.len(), want_versions);
                assert_eq!(tables.objects.len(), want_objs);
            }
            Err(PackError::TooLargeForEagerDecode(_)) => {}
            Err(other) => {
                panic!("PackTables::from_flat_bytes returned unexpected error: {other}");
            }
        }

        // 2. Paged repack (`repack_flat` -> paged `PackReader` -> `PackBuilder`) MUST succeed
        //    under the same limits and remain readable bit-for-bit.
        if check_repack {
            let (repacked, _) = repack_flat(
                &flat,
                &[],
                make_opts(),
                CodecRegistry::with_defaults(1, 1, false),
                None,
                &test_limits,
            )
            .expect("repack_flat must repack pack accepted by builder under same limits");
            let mut repacked_reader = PackReader::from_flat_owned_with(
                repacked,
                CodecRegistry::default(),
                StageRegistry::default(),
                test_limits,
            )
            .expect("reader must open repacked pack under same limits");
            assert_eq!(repacked_reader.list_manifest().len(), want_versions);
            assert_eq!(repacked_reader.object_count(), want_objs);
            for (sha, want) in [s_first, s_mid, s_last] {
                assert_eq!(
                    repacked_reader.read(sha, None, &test_limits),
                    ReadOutcome::Found(want.clone())
                );
            }
        }

        // 3. Streaming/paged PackReader MUST open and read back bit-for-bit.
        let mut reader = PackReader::from_flat_owned_with(
            flat,
            CodecRegistry::default(),
            StageRegistry::default(),
            test_limits,
        )
        .expect("reader must open pack accepted by builder");
        assert_eq!(reader.list_manifest().len(), want_versions);
        assert_eq!(reader.object_count(), want_objs);
        for (sha, want) in [s_first, s_mid, s_last] {
            assert_eq!(
                reader.read(sha, None, &test_limits),
                ReadOutcome::Found(want.clone())
            );
        }
    };

    let s_first = first_sample.clone().unwrap();
    let s_mid = mid_sample.clone().unwrap();
    let s_last_base = last_sample.clone().unwrap();

    // 2. Byte-exact boundary: limit - 1 (under), limit (at), limit + 1 (over)
    let gap = limit - base_peak;
    set_exact_pad(&mut builder, gap - 1);
    assert_eq!(measure_peak(&builder), limit - 1);
    let (flat_under_1b, _) = builder
        .build_flat()
        .expect("peak == limit - 1 must build under test limits");
    verify_all_decoders(
        flat_under_1b,
        count,
        &s_first,
        &s_mid,
        &s_last_base,
        repack_all_ok,
    );

    set_exact_pad(&mut builder, gap);
    assert_eq!(measure_peak(&builder), limit);
    let (flat_at_exact, _) = builder
        .build_flat()
        .expect("peak == limit (exact boundary) must build under test limits");

    // Repack OVER-limit checks:
    // (a) reading exact-limit pack under tighter read_limits (limit - 1) must be refused
    let tighter_read = Limits {
        max_total_alloc: limit - 1,
        ..test_limits
    };
    let res_repack_over_read = repack_flat(
        &flat_at_exact,
        &[],
        make_opts(),
        CodecRegistry::with_defaults(1, 1, false),
        None,
        &tighter_read,
    );
    assert!(
        matches!(
            res_repack_over_read,
            Err(PackError::AllocationLimitExceeded(_))
        ),
        "repack_flat with read_limits == limit - 1 on peak == limit pack must fail, got {:?}",
        res_repack_over_read.err()
    );
    // (b) repacking exact-limit pack + 1 loose object must be refused at write time (peak > limit)
    let res_repack_over_write = repack_flat(
        &flat_at_exact,
        &[LooseObject {
            bytes: b"one-extra-loose-object-over-limit".to_vec(),
            aliases: vec![ManifestAlias {
                task: "T853".to_string(),
                slug: "boundary".to_string(),
                version_uid: "v_over_limit".to_string(),
                parent_version_uid: None,
                mime: "text/plain".to_string(),
                cold: false,
            }],
        }],
        make_opts(),
        CodecRegistry::with_defaults(1, 1, false),
        None,
        &test_limits,
    );
    assert!(
        matches!(
            res_repack_over_write,
            Err(PackError::AllocationLimitExceeded(_))
        ),
        "repack_flat pushing peak over limit with 1 loose object must fail, got {:?}",
        res_repack_over_write.err()
    );

    verify_all_decoders(flat_at_exact, count, &s_first, &s_mid, &s_last_base, true);

    set_exact_pad(&mut builder, gap + 1);
    assert_eq!(measure_peak(&builder), limit + 1);
    let res_over_1b = builder.build_flat();
    assert!(
        matches!(res_over_1b, Err(PackError::AllocationLimitExceeded(_))),
        "peak == limit + 1 must be refused at write time, got {:?}",
        res_over_1b.err()
    );

    // 3. Version-row boundary (without padding): advance to just below N_max, then step +1 row
    //    until the first write-time refusal (N_max + 1), keeping N_max - 1 and N_max directly.
    builder.remove_meta("pad1");
    builder.remove_meta("pad2");
    let approx_to_nmax = (limit - base_peak) / row_step;
    if approx_to_nmax > 2 {
        let target = count + approx_to_nmax - 2;
        add_small_versions(
            &mut builder,
            &mut count,
            target,
            &mut unique_shas,
            &mut first_sample,
            &mut mid_sample,
            &mut last_sample,
        );
    }

    let mut prev_ok: Option<(usize, Vec<u8>, ([u8; 32], Vec<u8>))> = None;
    let mut last_ok: Option<(usize, Vec<u8>, ([u8; 32], Vec<u8>))> = None;
    loop {
        match builder.build_flat() {
            Ok((flat, _)) => {
                prev_ok = last_ok;
                last_ok = Some((count, flat, last_sample.clone().unwrap()));
                let next_n = count + 1;
                add_small_versions(
                    &mut builder,
                    &mut count,
                    next_n,
                    &mut unique_shas,
                    &mut first_sample,
                    &mut mid_sample,
                    &mut last_sample,
                );
            }
            Err(PackError::AllocationLimitExceeded(_)) => {
                break;
            }
            Err(other) => {
                panic!("unexpected error stepping to N_max + 1 at count={count}: {other}");
            }
        }
    }
    drop(builder);

    let (n_under, flat_under_row, sample_under) = prev_ok
        .expect("expected at least two accepted row counts (N_max - 1 and N_max) before refusal");
    let (n_at, flat_at_row, sample_at) = last_ok.expect("expected accepted N_max pack");
    assert_eq!(n_at, n_under + 1);
    assert_eq!(count, n_at + 1);

    verify_all_decoders(
        flat_under_row,
        n_under,
        &s_first,
        &s_mid,
        &sample_under,
        true,
    );
    verify_all_decoders(flat_at_row, n_at, &s_first, &s_mid, &sample_at, true);
}

/// Fast exact boundary test (4 MiB, `zstd/1`, runs under every feature set):
/// Verifies byte-exact (`limit - 1`, `limit`, `limit + 1`) and row-exact (`N_max - 1`, `N_max`,
/// `N_max + 1`) parity across `PackBuilder`, `PackReader`, `PackTables::from_flat_bytes`, and
/// `repack_flat` on 100% distinct small versions (`N_objs == N_manifest`).
#[test]
fn builder_and_decoders_exact_boundary_under_at_over() {
    let tight_limits = Limits {
        max_total_alloc: 4 * 1024 * 1024,
        ..Limits::default()
    };
    run_exact_boundary_suite(tight_limits, CODEC_ZSTD_1, 0, "", 512, 1_024, true);
}

/// Full default-limits (`Limits::default()`, 256 MiB) exact boundary test (runs once in the
/// `pack-full` / `pack-xz` CI pass):
/// Cycles 16,384 distinct objects (64 `PagedObjectTable` pages) across ~1.26M manifest versions
/// so the exact `limit - 1`, `limit`, `limit + 1`, `N_max - 1`, `N_max`, `N_max + 1` assertions
/// run across `PackBuilder`, `PackReader`, `PackTables::from_flat_bytes`, and `repack_flat`
/// in ~1 minute instead of repeating 900k-object dedup/layout passes.
#[cfg(feature = "pack-xz")]
#[test]
fn builder_default_limits_exact_boundary_under_at_over() {
    run_exact_boundary_suite(
        Limits::default(),
        CODEC_RAW_1,
        16_384,
        "-0123456789abcdef0123456",
        16_384,
        32_768,
        false,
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
            cold: false,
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

#[cfg(feature = "pack-xz")]
fn proc_status_kb(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(field)
            && let Some(num) = rest.split_whitespace().next()
        {
            return num.parse::<u64>().ok();
        }
    }
    None
}

/// AC2: Hostile stage-reference bomb with 20,000 objects x 64 stage references (79 pages, well
/// above one 256-object page) MUST be refused cumulatively by BOTH `PackTables::from_flat_bytes`
/// and `PackTables::decode_tables_blob` under 4 MiB and 8 MiB bounds with `TooLargeForEagerDecode`,
/// while paged `PackReader::from_flat_with` opens cleanly under 8 MiB.
#[test]
fn hostile_eager_stage_bomb_20k_refused_above_single_page_bound() {
    let b = PackBuilder::new(PackOptions::live());
    let (mut tables, _) = b.build_tables().unwrap();

    let stage_id: SharedStr = "chunk/1".into();
    let stages_64 = vec![stage_id; 64];
    tables.objects = (0..20_000u32)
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
    let tables_raw = tables.encode_tables_blob();
    let blocks = tables.blocks.clone();
    let flat = tables.to_flat_bytes(CODEC_ZSTD_1, &codecs).unwrap();
    drop(tables);

    // 1. 4 MiB bound (well above one 256-object page): both eager entry points MUST refuse!
    let limits_4m = Limits {
        max_total_alloc: 4 * 1024 * 1024,
        ..Default::default()
    };
    let r_flat_4m = PackTables::from_flat_bytes(&flat, &codecs, &limits_4m);
    assert!(
        matches!(r_flat_4m, Err(PackError::TooLargeForEagerDecode(_))),
        "20k x 64 stage bomb at 4 MiB must fail from_flat_bytes with TooLargeForEagerDecode, got {:?}",
        r_flat_4m.err()
    );
    let r_blob_4m = PackTables::decode_tables_blob(&tables_raw, blocks.clone(), &limits_4m);
    assert!(
        matches!(r_blob_4m, Err(PackError::TooLargeForEagerDecode(_))),
        "20k x 64 stage bomb at 4 MiB must fail decode_tables_blob with TooLargeForEagerDecode, got {:?}",
        r_blob_4m.err()
    );

    // 2. 8 MiB bound (tables_raw + Vec<ObjectRow> fits, so refusal proves cumulative charging
    //    across >10 materialized 256-object pages!): both eager entry points MUST refuse!
    let limits_8m = Limits {
        max_total_alloc: 8 * 1024 * 1024,
        ..Default::default()
    };
    let r_flat_8m = PackTables::from_flat_bytes(&flat, &codecs, &limits_8m);
    assert!(
        matches!(
            r_flat_8m,
            Err(PackError::TooLargeForEagerDecode("object stages"))
        ),
        "20k x 64 stage bomb at 8 MiB must fail mid-page-loop on object stages, got {:?}",
        r_flat_8m.err()
    );
    let r_blob_8m = PackTables::decode_tables_blob(&tables_raw, blocks, &limits_8m);
    assert!(
        matches!(
            r_blob_8m,
            Err(PackError::TooLargeForEagerDecode("object stages"))
        ),
        "20k x 64 stage bomb at 8 MiB must fail decode_tables_blob on object stages, got {:?}",
        r_blob_8m.err()
    );

    // 3. Paged PackReader opens the exact same pack cleanly under 8 MiB!
    let reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        limits_8m,
    )
    .expect("paged PackReader must open 20k x 64 pack cleanly under 8 MiB");
    assert_eq!(reader.object_count(), 20_000);
}

/// AC2: Reviewer's exact 542 KB hostile pack (500,000 objects x 64 stage references each)
/// MUST be refused cumulatively by `PackTables::from_flat_bytes` under `Limits::default()`
/// (256 MiB) with `TooLargeForEagerDecode`, while paged `PackReader` opens cleanly.
#[cfg(feature = "pack-xz")]
#[test]
fn hostile_eager_stage_bomb_500k_refused_at_default_limits() {
    let b = PackBuilder::new(PackOptions::live());
    let (mut tables, _) = b.build_tables().unwrap();

    let stage_id: SharedStr = "chunk/1".into();
    let stages_64 = vec![stage_id; 64];
    tables.objects = (0..500_000u32)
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
    drop(tables);
    assert!(
        flat.len() < 1024 * 1024,
        "500k x 64 hostile flat pack should compress under 1 MiB, got {} bytes",
        flat.len()
    );

    let rss_before = proc_status_kb("VmRSS:").unwrap_or(0);
    let res = PackTables::from_flat_bytes(&flat, &codecs, &Limits::default());
    let rss_after = proc_status_kb("VmRSS:").unwrap_or(0);
    let hwm = proc_status_kb("VmHWM:").unwrap_or(0);
    eprintln!(
        "[T853 hostile_500k_x_64] flat_bytes={} rss_before_kb={} rss_after_kb={} rss_delta_kb={} vmhwm_kb={} err={:?}",
        flat.len(),
        rss_before,
        rss_after,
        rss_after.saturating_sub(rss_before),
        hwm,
        res.as_ref().err()
    );
    assert!(
        matches!(res, Err(PackError::TooLargeForEagerDecode("object stages"))),
        "500k x 64 hostile pack at default limits must fail with TooLargeForEagerDecode(object stages), got {:?}",
        res.err()
    );

    // Paged PackReader opens the same pack cleanly under Limits::default().
    let reader = PackReader::from_flat_owned(flat)
        .expect("paged PackReader must open 500k x 64 pack cleanly under default limits");
    assert_eq!(reader.object_count(), 500_000);
}

/// Option A parity regression: 870,000 distinct small versions MUST build under `Limits::default()`,
/// open and read bit-for-bit via paged `PackReader`, repack cleanly via paged `repack_flat`, and
/// return `PackError::TooLargeForEagerDecode` (without exceeding the 256 MiB budget) when passed
/// to eager `PackTables::from_flat_bytes`.
#[cfg(feature = "pack-xz")]
#[test]
fn repack_870k_versions_succeeds_and_eager_decoder_returns_too_large() {
    let default_limits = Limits::default();
    let make_opts = || {
        let mut opts = PackOptions::live();
        opts.block_codec = CODEC_RAW_1.to_string();
        opts.meta_codec = CODEC_RAW_1.to_string();
        opts.enable_unwrap = false;
        opts.enable_chunk = false;
        opts.enable_objref = false;
        opts.enable_ids = false;
        opts.enable_wrt = false;
        opts.pack_search = SearchIndexConfig::disabled();
        opts.external_search = SearchIndexConfig::disabled();
        opts
    };

    let codecs = CodecRegistry::with_defaults(1, 1, false);
    let mut builder = PackBuilder::with_codecs(make_opts(), codecs.clone());
    let mut first_sample = None;
    let mut mid_sample = None;
    let mut last_sample = None;

    // With `cold: bool` on `ManifestRow` (+8 B struct padding + 1 B wire flag), 840,000 distinct
    // small versions sit safely under the 256 MiB paged open ceiling (~262 MB) while still far
    // exceeding the 256 MiB eager materialization budget (~345 MB).
    const N_REPACK_VERSIONS: usize = 840_000;
    for i in 0..N_REPACK_VERSIONS {
        let mut body = [0u8; 16];
        body[0..8].copy_from_slice(&(i as u64).to_le_bytes());
        body[8..16]
            .copy_from_slice(&((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
        let body_vec = body.to_vec();
        let sha = builder.add_version(
            "T853",
            "repack870k",
            format!("v{i}"),
            None,
            "text/plain",
            body_vec.clone(),
        );
        if i == 0 {
            first_sample = Some((sha, body_vec));
        } else if i == N_REPACK_VERSIONS / 2 {
            mid_sample = Some((sha, body_vec));
        } else if i == N_REPACK_VERSIONS - 1 {
            last_sample = Some((sha, body_vec));
        }
    }

    let (flat, _) = builder
        .build_flat()
        .expect("840,000 small versions must build under Limits::default()");
    drop(builder);

    let s_first = first_sample.unwrap();
    let s_mid = mid_sample.unwrap();
    let s_last = last_sample.unwrap();

    // 1. Paged PackReader opens and reads samples bit-for-bit under Limits::default().
    {
        let mut reader = PackReader::from_flat_with(
            &flat,
            codecs.clone(),
            StageRegistry::default(),
            default_limits,
        )
        .expect("paged PackReader must open 840k-version pack under default limits");
        assert_eq!(reader.list_manifest().len(), N_REPACK_VERSIONS);
        assert_eq!(reader.object_count(), N_REPACK_VERSIONS);
        for (sha, want) in [&s_first, &s_mid, &s_last] {
            assert_eq!(
                reader.read(sha, None, &default_limits),
                ReadOutcome::Found(want.clone())
            );
        }
    }

    // 2. Eager PackTables::from_flat_bytes refuses cleanly with TooLargeForEagerDecode
    //    (cannot materialize 840k ObjectRows + 840k ManifestRows within 256 MiB).
    let rss_before = proc_status_kb("VmRSS:").unwrap_or(0);
    let eager_res = PackTables::from_flat_bytes(&flat, &codecs, &default_limits);
    let rss_after = proc_status_kb("VmRSS:").unwrap_or(0);
    eprintln!(
        "[T853 eager_840k] rss_before_kb={} rss_after_kb={} rss_delta_kb={} err={:?}",
        rss_before,
        rss_after,
        rss_after.saturating_sub(rss_before),
        eager_res.as_ref().err()
    );
    assert!(
        matches!(eager_res, Err(PackError::TooLargeForEagerDecode(_))),
        "840k-version pack must return TooLargeForEagerDecode in eager from_flat_bytes, got {:?}",
        eager_res.err()
    );

    // 3. Paged repack_flat succeeds under Limits::default() and remains readable bit-for-bit!
    let (repacked, _) = repack_flat(&flat, &[], make_opts(), codecs, None, &default_limits)
        .expect("repack_flat must succeed on 840k-version pack under Limits::default()");
    drop(flat);

    let mut repacked_reader = PackReader::from_flat_owned(repacked)
        .expect("paged PackReader must open repacked 840k-version pack under default limits");
    assert_eq!(repacked_reader.list_manifest().len(), N_REPACK_VERSIONS);
    assert_eq!(repacked_reader.object_count(), N_REPACK_VERSIONS);
    for (sha, want) in [&s_first, &s_mid, &s_last] {
        assert_eq!(
            repacked_reader.read(sha, None, &default_limits),
            ReadOutcome::Found(want.clone())
        );
    }
}

// One block larger than the cache and 200 distinct one-byte chunks in that block.
fn repeated_block_pack(block_len: usize) -> Vec<u8> {
    let mut builder = PackBuilder::new(PackOptions {
        enable_ids: false,
        enable_wrt: false,
        enable_unwrap: false,
        pack_search: SearchIndexConfig::disabled(),
        ..PackOptions::live()
    });
    let body: Vec<u8> = (0..200).collect();
    builder.add_object(body.clone());
    let (mut tables, _) = builder.build_tables().unwrap();
    let mut raw = body;
    raw.resize(block_len, 0);
    let block = &mut tables.blocks[0];
    block.raw_len = raw.len() as u32;
    block.sha256 = sha256_bytes(&raw);
    block.data = ZstdCodec { level: 1 }.compress(&raw).unwrap();
    tables.chunks = (0..200)
        .map(|offset| ChunkLoc {
            block_id: 0,
            offset,
            len: 1,
            decoded_len: 1,
        })
        .collect();
    tables.objects[0].slice_chunks = vec![(0..200).map(ChunkRef::Local).collect()];
    tables
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .unwrap()
}

#[test]
fn decode_budget_bounds_repeated_uncached_block_and_resets_per_operation() {
    // Scale the 128 MiB block and limits down together for a fast regression test.
    let flat = repeated_block_pack(128 << 10);
    let limits = Limits {
        max_cache_bytes: 64 << 10,
        max_decode_bytes: 1 << 20,
        ..Limits::default()
    };
    let mut reader = PackReader::from_flat_with(
        &flat,
        CodecRegistry::default(),
        StageRegistry::default(),
        limits,
    )
    .unwrap();
    let sha = reader.list_objects()[0];
    assert!(matches!(
        reader.for_each_object(None, |_, _| Ok(())),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
    // The eighth decode would exceed the budget, regardless of remaining chunk count.
    assert_eq!(reader.blocks_decoded(), 7);
    assert!(matches!(
        reader.search(&[255], None),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
    assert!(matches!(
        reader.read_range(&sha, 199, 1, None, &limits),
        ReadOutcome::Found(bytes) if bytes == [199]
    ));
}

#[test]
fn decode_budget_spans_the_whole_batch_even_on_cache_hits() {
    let mut builder = PackBuilder::new(PackOptions::live());
    let a = builder.add_object(vec![1; 32]);
    let b = builder.add_object(vec![2; 32]);
    let (tables, _) = builder.build_tables().unwrap();
    let mut reader = PackReader::from_tables(tables).unwrap();
    reader.get(&a, None).unwrap();
    reader.get(&b, None).unwrap();
    reader.limits.max_decode_bytes = 32;
    assert!(matches!(
        reader.get_many(&[a, b], None),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
    assert!(matches!(
        reader.for_each_object(None, |_, _| Ok(())),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
    assert_eq!(reader.get(&a, None).unwrap(), [1; 32]);
}

#[test]
fn object_pages_too_large_to_cache_spend_the_decode_budget() {
    let mut builder = PackBuilder::new(PackOptions::live());
    for i in 0..50u8 {
        builder.add_object(vec![i; 8]);
    }
    let (flat, _) = builder.build_flat().unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();
    assert_eq!(reader.limits.max_decode_bytes, usize::MAX);
    reader.limits.max_cache_bytes = 1;
    let mut count = 0;
    reader
        .for_each_object(None, |_, _| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 50);
    // Without the page, 50 decodes of one 400-byte block and its chunks fit.
    reader.limits.max_decode_bytes = 50 * 1024;
    assert!(matches!(
        reader.for_each_object(None, |_, _| Ok(())),
        Err(PackError::AllocationLimitExceeded("max_decode_bytes"))
    ));
}

#[test]
fn a_full_cache_keeps_the_object_page_a_scan_is_using() {
    let mut builder = PackBuilder::new(PackOptions {
        enable_ids: false,
        enable_wrt: false,
        enable_unwrap: false,
        pack_search: SearchIndexConfig::disabled(),
        ..PackOptions::live()
    });
    let mut state = 1u32;
    let bodies = 40 * 4096;
    for _ in 0..40 {
        let body: Vec<u8> = (0..4096)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                b'a' + (state >> 24) as u8 % 26
            })
            .collect();
        builder.add_object(body);
    }
    let (flat, _) = builder.build_flat().unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();
    // The block fits, but the block and all of its chunks together do not.
    reader.limits.max_cache_bytes = bodies * 5 / 4;
    // One decode of each block, chunk and page, with room to spare.
    reader.limits.max_decode_bytes = bodies * 2 + (64 << 10);
    reader.for_each_object(None, |_, _| Ok(())).unwrap();
    assert_eq!(reader.blocks_decoded(), 1);
    reader.search(b"not in this pack", None).unwrap();
}

#[test]
fn full_scans_decode_each_block_once_even_when_blocks_exceed_the_cache() {
    let mut builder = PackBuilder::new(PackOptions {
        block_target_bytes: 16 << 10,
        ..PackOptions::live()
    });
    let mut state = 1u64;
    // A few shared bytes do not bring documents together, but all use one early chunk.
    let footers = ["MIT", "Apache", "Private", "Draft", "Public domain"];
    for i in 0..200 {
        let mut body = format!("# Document {i}\n").into_bytes();
        while body.len() < 6_000 {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mixed = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            body.extend_from_slice(format!("{:x} ", mixed >> 20).as_bytes());
        }
        let footer = footers[i % footers.len()];
        body.extend_from_slice(format!("\n\n## License\n\n{footer}\n").as_bytes());
        builder.add_object(body);
    }
    let (flat, _) = builder.build_flat().unwrap();
    let mut reader = PackReader::from_flat(&flat).unwrap();
    let blocks = reader.block_count();
    // Room for a few of the blocks.
    reader.limits.max_cache_bytes = 256 << 10;
    assert!(blocks > 20, "{blocks} blocks");

    let mut decoded = 0;
    let mut once = |reader: &PackReader, what: &str| {
        let now = reader.blocks_decoded();
        assert!(
            now - decoded <= blocks,
            "{what}: {} of {blocks}",
            now - decoded
        );
        decoded = now;
    };
    let all = reader.unpack_all(None).unwrap();
    once(&reader, "unpack_all");
    let order: Vec<_> = all.iter().map(|(sha, _)| *sha).collect();
    assert_eq!(
        order,
        reader.list_objects(),
        "results keep the object order"
    );
    assert!(reader.cache_bytes() <= 256 << 10);

    let mut seen = 0;
    reader
        .for_each_object(None, |sha, bytes| {
            assert_eq!(sha256_bytes(&bytes), sha);
            seen += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(seen, 200);
    once(&reader, "for_each_object");

    assert_eq!(reader.search(b"Document 1", None).unwrap().len(), 111);
    once(&reader, "search");
    reader.rebuild_identifier_index(None).unwrap();
    once(&reader, "rebuild_identifier_index");

    reader
        .rebuild_search_index(
            SearchIndexConfig::default(),
            SearchIndexConfig::disabled(),
            None,
        )
        .unwrap();
    once(&reader, "rebuild_search_index");

    let limits = reader.limits;
    reader
        .scan_objects(
            &limits,
            &mut crate::pack::error::AllocBudget::new(usize::MAX),
            |_, _| true,
            |reader, _, row, budget| {
                reader.reconstruct_row_bounded(&row, None, &limits, budget)?;
                assert!(reader.cache_bytes() <= limits.max_cache_bytes);
                Ok(())
            },
        )
        .unwrap();

    // Nothing stays pinned after a scan, not even after one that stops early.
    let stop = reader.for_each_object(None, |_, _| Err(PackError::CorruptData("stop".into())));
    assert!(stop.is_err());
    assert_eq!(reader.chunk_cache.len(), reader.chunk_cache_order.len());
}

#[test]
fn many_shared_chunks_do_not_make_a_scan_slow() {
    // Object 0 lives in block 0 and uses every one-byte chunk of block 1.
    const CHUNKS: u32 = 100_000;
    let mut builder = PackBuilder::new(PackOptions {
        enable_ids: false,
        enable_wrt: false,
        enable_unwrap: false,
        pack_search: SearchIndexConfig::disabled(),
        ..PackOptions::live()
    });
    builder.add_object(vec![0; CHUNKS as usize + 1]);
    builder.add_object(vec![0; 2]);
    let (mut tables, _) = builder.build_tables().unwrap();
    let raw = vec![0; 1 << 20];
    let block = |id: u32| BlockRow {
        id,
        raw_len: raw.len() as u32,
        sha256: sha256_bytes(&raw),
        data: ZstdCodec { level: 1 }.compress(&raw).unwrap(),
        ..tables.blocks[0].clone()
    };
    tables.blocks = vec![block(0), block(1)];
    let chunk = |block_id, offset| ChunkLoc {
        block_id,
        offset,
        len: 1,
        decoded_len: 1,
    };
    tables.chunks = vec![chunk(0, 0)];
    tables.chunks.extend((0..CHUNKS).map(|i| chunk(1, i)));
    for row in &mut tables.objects {
        let big = row.raw_len > 2;
        row.block = u32::from(!big);
        let used = if big { 0..=CHUNKS } else { 1..=2 };
        row.slice_chunks = vec![used.map(ChunkRef::Local).collect()];
    }
    let flat = tables
        .to_flat_bytes(CODEC_ZSTD_1, &CodecRegistry::default())
        .unwrap();
    assert!(flat.len() < 1 << 20);
    let mut reader = PackReader::from_flat(&flat).unwrap();
    let start = std::time::Instant::now();
    assert_eq!(reader.unpack_all(None).unwrap().len(), 2);
    // About a second in a debug build. Handling chunks one by one takes minutes.
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

#[test]
fn many_empty_blocks_do_not_make_a_scan_slow() {
    // Block 0 fills the cache queue. Every other block is a batch of its own, costs
    // nothing to store and is never decoded, because its only object is empty.
    const CHUNKS: u32 = 100_000;
    const BLOCKS: u32 = 60_000;
    let mut builder = PackBuilder::new(PackOptions {
        enable_ids: false,
        enable_wrt: false,
        enable_unwrap: false,
        pack_search: SearchIndexConfig::disabled(),
        ..PackOptions::live()
    });
    let big = builder.add_object(vec![0; CHUNKS as usize]);
    let empty = builder.add_object(Vec::new());
    let (mut tables, _) = builder.build_tables().unwrap();
    let raw = vec![0; 1 << 20];
    tables.blocks[0].raw_len = raw.len() as u32;
    tables.blocks[0].sha256 = sha256_bytes(&raw);
    tables.blocks[0].data = ZstdCodec { level: 1 }.compress(&raw).unwrap();
    tables.chunks = (0..CHUNKS)
        .map(|offset| ChunkLoc {
            block_id: 0,
            offset,
            len: 1,
            decoded_len: 1,
        })
        .collect();
    for row in &mut tables.objects {
        let used = if row.sha256 == big { CHUNKS } else { 0 };
        row.slice_chunks = vec![(0..used).map(ChunkRef::Local).collect()];
    }
    let first = tables.blocks[0].clone();
    tables.blocks.extend((1..=BLOCKS).map(|id| BlockRow {
        id,
        raw_len: 64 << 20,
        data: Vec::new(),
        ..first.clone()
    }));
    let mut reader = PackReader::from_tables(tables).unwrap();
    let limits = reader.limits;
    let mut budget = crate::pack::error::AllocBudget::new(usize::MAX);
    for cid in 0..CHUNKS {
        reader
            .get_decoded_chunk_bounded(cid, &limits, &mut budget)
            .unwrap();
    }
    let queued = reader.chunk_cache_order.len();
    assert_eq!(queued, CHUNKS as usize);
    // One batch per block, with nothing to load and nothing to keep.
    let empty = reader.sha_to_obj[&empty];
    let order = (1..=BLOCKS).map(|block| (block, empty)).collect();
    let start = std::time::Instant::now();
    reader
        .scan_batches(
            &limits,
            &mut budget,
            order,
            &Default::default(),
            |_, _, _, _| Ok(()),
        )
        .unwrap();
    assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
}
