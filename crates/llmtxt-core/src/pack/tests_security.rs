//! Property tests (AC1) and hostile-pack allocation-bound security tests (AC2) for T853.
//!
//! Synthetic fixtures only; never references any external corpus.

use super::*;
use crate::pack::error::{encode_len_prefixed, encode_varint_u32, encode_varint_u64};
use crate::pack::unwrap::{StoredUnwrapNode, StoredUnwrapTree};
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

    let mut build_from =
        |order: &[usize]| -> Result<(Vec<u8>, PackTables, PropFakeSource), String> {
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

    // Determinism across insertion order (when external vs packed upgrade doesn't conflict on same SHA)
    let has_ext_conflict = specs.iter().any(|a| {
        a.external_loc.is_some()
            && specs.iter().any(|b| {
                b.external_loc.is_none() && sha256_bytes(&b.bytes) == sha256_bytes(&a.bytes)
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
        "overlapping aliased block regions must be rejected with CorruptData, got {res:?}"
    );
}

/// AC2(b): Object with excessive total slice count (on open) or multi-slice sum exceeding
/// `max_object_len` (on read) MUST be rejected with AllocationLimitExceeded.
#[test]
fn hostile_excessive_object_slices_rejected() {
    let mut b = PackBuilder::new(PackOptions::live());
    let chunk_body = vec![b'X'; 2048];
    let sha = b.add_object(chunk_body);
    let (tables, _) = b.build_tables().unwrap();

    // Case 1: Total slice count across objects exceeds Limits::max_total_object_slices on open!
    let mut t_many = tables.clone();
    let single_ref = t_many.objects[0].slice_chunks[0].clone();
    t_many.objects[0].slice_chunks = vec![single_ref.clone(); 64];
    let tight_slice_limits = Limits {
        max_total_object_slices: 32,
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
    let nodes: Vec<StoredUnwrapNode> = (0..200)
        .map(|_| StoredUnwrapNode {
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
