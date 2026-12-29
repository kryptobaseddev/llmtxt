# `self-index` — Deduplicated Chunk-Graph Self-Index, Corpus Map, and Free-Hand Precomp + WRT Codec (T861)

Single-file **SQLite (`SQLite format 3`)** lossless store implemented in Rust (`crates/llmtxt-core`-ready, zero external assets, 1:1 Postgres-compatible `meta` + `blocks` schema).

## Summary of Harness-Verified Results (`corpus-v1`: 5,111 objects, 186,999,555 bytes)

All runs verified bit-for-bit lossless (`lossless: true`, `asset_bytes: 0`, `sqlite_store: true`, `search_wrong: 0`) by `harness.py`:

| Profile | Store Bytes | Ratio | Warm Read | Cold p50 | Pack | Unpack | Search p50 | Index B | Corpus Map B | Track |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **Default (`xz-9e` 16 MiB + Corpus Map)** (`results/self-index.json`) | **9,764,864** | **19.15x** | **1.401 ms** | 227.9 ms | 19.7s | 1.26s | 448.2 ms | 4,416 | 529,620 | **Live** |
| **Peak Ratio (`xz-9e` 64 MiB, no materialized map)** | **8,830,976** | **21.18x** | **1.632 ms** | 430.5 ms | 30.7s | 1.63s | 598.1 ms | 888 | 0 (derived) | **Live** |
| **Balanced Live (`xz-6` 4 MiB + Corpus Map)** | 10,326,016 | 18.11x | 1.548 ms | 96.7 ms | 13.9s | 1.12s | 404.0 ms | 32,896 | 530,256 | **Live** |
| **Fast-Search Live (`zstd-19` 1 MiB + Corpus Map)** | 11,620,352 | 16.09x | **0.593 ms** | **29.1 ms** | 15.0s | 1.09s | **111.8 ms** | 215,371 | 563,985 | **Live** |
| *Lead baseline: Solid 16 MiB blocks* | *11,900,000* | *15.6x* | *6.0 ms* | *—* | *—* | *—* | *none* | *0* | *none* | *Live* |
| *Lead baseline: whole-corpus `xz -9e`* | *10,024,892* | *18.65x* | *none* | *none* | *—* | *—* | *none* | *0* | *none* | *Archive* |

> Both the default (`19.15x`, with embedded 99,223-line Corpus Map) and peak (`21.18x`) stores **beat whole-corpus `xz -9e` (`18.65x`)** while remaining single-file SQLite databases on the **Live track** (`1.40–1.63 ms` warm read, `0` search errors).

---

## Method

1. **SimHash-TSP Similarity Ordering (`src/chunk.rs`)**: Classifies objects (`json`, `md`, `md_fm`, `html`, `other`), computes 64-bit 4-gram SimHash signatures, and orders documents within each kind via greedy nearest-neighbor Hamming + size affinity so near-identical versions and siblings are strictly adjacent.
2. **Free-Hand Breakthrough #1 — Base64 + ZIP/DEFLATE Container Peel-Back (`src/peel.rs`)**: Detects Base64-encoded ZIP archives (`PK\x03\x04`) inside JSON (4 archives totaling 1,373,516 B Base64 / 1,019,887 B opaque DEFLATE). Extracts every DEFLATE member whose exact bytes reproduce bit-for-bit via standard zlib (`level 1..=9`, `memLevel=8`, `wbits=-15`), stores only the ZIP skeleton + 1-byte level recipe, and feeds the 3.78 MB of uncompressed JSON/JS payloads directly into structural chunking and deduplication. Verified bit-exact on **60/60** entries >= 64 B (`1,019,656` of `1,019,887` DEFLATE bytes = 99.98%; 70/70 including tiny entries).
3. **Byte-Range Structural Chunking & Global Deduplication (`src/chunk.rs`)**:
   - Markdown: splits at heading lines (`^#{1,6} `), subdividing sections > 4 KiB on `\n\n` and `\n`.
   - JSON: splits raw bytes at depth-1 (and oversized depth-2) commas without parsing or re-serializing (100% whitespace-preserving and bit-exact). Applied to peeled ZIP JSON manifests as well so shared package records deduplicate across both 1.7 MB manifests.
   - Collapses 187.00 MB raw -> **62,277 unique chunks = 53.40 MB** (`3.50x` exact dedup before any coding).
4. **Typed Identifier Dictionary (`src/ident_dict.rs`)**: Extracts all lowercase 64-hex SHA-256 digests (`+9,051` beyond corpus object SHAs, which are referenced directly from the Catalog at 0 extra digest bytes), 40-hex SHA-1 digests (`1,115`), and UUIDs (`3,054`) across corpus text *and* peeled ZIP manifests into a sorted binary table, replacing occurrences with compact tag+varint codes (`0xFB`/`0xFC`/`0xFD`). Also stores a compact per-identifier block bitmask (~3 KB total compressed!) enabling **exact identifier search with zero extra vocabulary bytes**.
5. **Free-Hand Breakthrough #2 — High-Bit Word-Replacement Transform (`src/wrt.rs`)**: Exploits the fact that **99.48%** of `corpus-v1` is pure ASCII (`0x00..0x7F`). Folds the top 80 words into 1-byte codes (`0x80..0xCF`) and up to 10,922 words into 2-byte codes (`0xD0..0xFA` + `0x01..0xFE`), alphabetically sorted and front-coded (`40.8 KB` compressed). Shrinks unique chunks `53.40 MB -> 32.46 MB` before `zstd`/`xz`, saving **881 KB (-7.7%)** on top of `zstd-19` and **~10.6%** on top of `xz-6` while cutting pack time by 35%.
6. **Vocab-Free Hybrid Bit-Plane Search Index (`src/search_idx.rs`)**: Combines (a) zero-vocab `IdentDict` lookup for SHA-256/SHA-1/UUID queries, (b) group-major sparse bit-planes hashing interior alphanumeric tokens (splitting on `_`/`-`/punct), (c) adjacent interior token bigrams, and (d) Schleimer-Wilkerson-Aiken winnowed `q=6, w=8` substring minimizers (zero false negatives for all literals >= 13 B; falls back to full scan for shorter literals). Exact verification runs parallel 4-thread candidate-block decompression + single-pass edge-cached chunk/seam `memchr::memmem` scanning (`search_wrong: 0`).
7. **Compact Deduplicated Corpus Map (`src/corpus_map.rs`)**: Extracts 1 line per document (`5,111`) and 1 line per Markdown section (`94,111`) with address, title, size, 12-char hash prefix, and outgoing/incoming link counts. Deduplicates repeated titles/headings across document versions into a single string pool + similarity-ordered columnar tables so an agent can render all 99,223 navigation lines in **42.4 ms** without expanding any text blocks.
8. **Single-File SQLite Store (`src/store.rs`)**: Two tables (`meta(k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID` and `blocks(block_id INTEGER PRIMARY KEY, raw_len INTEGER, data BLOB)`), keeping SQLite framing overhead to **28–59 KB**.

---

## How to Run

```bash
cd bench/compression-challenge/entries/self-index
cargo build --release

# Run official harness on corpus-v1 (default: xz-9e 16 MiB Live with embedded Corpus Map)
cd ../..
python3 harness.py --codec ./entries/self-index/codec --corpus ~/.cache/llmtxt-bench/corpus-v1 --json results/self-index.json

# Fast-search Live mode (zstd-19, 1 MiB blocks)
SELF_INDEX_CODER=zstd19 SELF_INDEX_BLOCK_KB=1024 python3 harness.py --codec ./entries/self-index/codec --corpus ~/.cache/llmtxt-bench/corpus-v1

# Peak-ratio Live mode (xz-9e, 64 MiB solid block, no materialized map)
SELF_INDEX_CODER=xz9e SELF_INDEX_BLOCK_KB=65536 SELF_INDEX_NO_MAP=1 python3 harness.py --codec ./entries/self-index/codec --corpus ~/.cache/llmtxt-bench/corpus-v1

# Research & measurement subcommands (all reproducible):
./entries/self-index/codec analyze-bwt ~/.cache/llmtxt-bench/corpus-v1
./entries/self-index/codec ablation ~/.cache/llmtxt-bench/corpus-v1
./entries/self-index/codec corpus-map <store.db> [--dump]
./entries/self-index/codec bench-indexes ~/.cache/llmtxt-bench/corpus-v1 <store.db>
```

---

## Exact BWT Run Count (`r`) & What It Implies for FM-Index / r-Index

Measured via exact linear-time suffix array / BWT construction (`libsais-rs`) on the full `corpus-v1`:

| Input Stream | `n` (bytes) | `r` (BWT runs) | `n / r` | Len-1 Runs | RLE `xz-6` | Est. Count RLFM | Est. Locate r-index | Working RLFM (`count_xz6` / `locate_xz6`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Full corpus (hash order) | 187,004,666 | **14,024,872** | 13.33 | 54.55% | 12.15 MB | 30.08 MB | 138.31 MB | — |
| Full corpus (similarity order) | 187,004,666 | **14,021,089** | 13.34 | 54.54% | 12.15 MB | 30.07 MB | 138.28 MB | — |
| Deduplicated chunks `D` (peeled) | 53,461,966 | **13,189,006** | 4.05 | 58.61% | 9.67 MB | 22.39 MB | 114.72 MB | **9.67 MB / 53.36 MB** (`0.181 ms` p50, `0/20` mismatches, `0` decode bytes) |

**Implication for the 1.87 MB target**:
- Removing 133.5 MB of exact duplicate chunks drops `r` by only **6.0%** (`14.02M -> 13.19M`), proving the corpus contains **13.19 million irreducible BWT transitions** in its non-repetitive prose/code/JSON core (`n/r = 4.05`, vs `n/r = 100..1,000` on pangenomes where r-indexes thrive).
- Even a bare `xz`-compressed RLE BWT (`9.67 MB`) exceeds the entire `1.87 MB` budget by **5.2x**; a practical count-only RLFM-index (`22.39 MB`) exceeds it by **12x**; and a locate-capable r-index (`53.36 MB` compressed / `114.72 MB` uncompressed) exceeds it by **28x–61x**.
- **Conclusion**: An FM-index or r-index cannot fit inside the 1.87 MB budget on `corpus-v1`. Exact search at tens-to-low-hundreds of KB must index at the **chunk-graph / block level** and verify exact byte matches on decoded candidate blocks.

---

## Search Index Benchmarks vs `ripgrep` and SQLite FTS5

All methods evaluated on the **exact 20 `harness.py` seed-1 literal queries** (16–46 bytes, avg 45.5 true matching documents/query) on `corpus-v1`:

### A. On 31-Block `zstd-19` Store (1 MiB encoded blocks, parallel 4-thread verification)

| Search Method | Raw Index B | Comp Index B | FP Blocks/qry | Decoded KB/qry | p50 Latency | Wrong |
|---|---:|---:|---:|---:|---:|---:|
| **Baseline: `ripgrep -F -l -j4` (raw 187 MB)** | 0 (+187 MB raw) | 0 | — | 182,617 | **68.40 ms** | 0 |
| **Baseline: SQLite FTS5 `unicode61`** | 58,986,496 | 58.99 MB (full 257 MB) | — | — | 0.34 ms | **1** (inexact) |
| **Baseline: SQLite FTS5 `trigram`** | 387,670,016 | 387.67 MB (full 609 MB) | 0.00 | — | **21.93 ms** | 0 |
| **Working RLFM / r-index (dedup chunks)** | — | 9.67 MB (cnt) / 53.36 MB (loc) | 0.00 | **0.0** | **0.181 ms** | 0 |
| **IdentDict exact-ID (20 SHA-256/UUID queries)** | ~3 KB masks | **~3 KB** (0 extra vocab) | **1.00** | **8,592.8** | **68.24 ms** | 0 |
| **Hybrid `t=64k b=128k q=64k` (vocab-free)** | 1,015,826 | **786,112** | **9.45** | **23,984.9** | **42.96 ms** | 0 |
| **Hybrid `t=32k b=32k q=32k` (vocab-free)** | 380,946 | **201,852** | 17.30 | 28,991.3 | 73.24 ms | 0 |
| **Hybrid `t=0k b=0k q=64k` (winnowed `q=6 w=8`)** | 253,970 | **178,172** | 17.90 | 29,044.3 | 102.01 ms | 0 |
| **Hybrid `t=16k b=16k q=0k` (tokens+bigrams)** | 126,994 | **70,420** | 22.80 | 30,524.4 | 116.29 ms | 0 |
| BitSliced `q=4 w=4 M=32k` | 262,154 | 67,512 | 21.75 | 30,524.5 | 136.19 ms | 0 |
| Bloom `q=4 w=8 10bpk k=7` | 1,689,852 | 1,689,996 | 15.35 | 26,233.5 | 68.62 ms | 0 |
| BinaryFuse8 `q=4 w=8` | 1,641,952 | 1,642,096 | 15.35 | 26,233.5 | 75.50 ms | 0 |
| Xor8 `q=4 w=8` | 1,663,941 | 1,514,408 | 15.40 | 26,233.5 | 83.34 ms | 0 |
| TermPostings (block-level, `xz-6`) | 5,030,189 | 589,844 | 18.70 | 27,917.6 | 91.40 ms | 0 |

### B. On 16-Block `xz-6` Store (2 MiB encoded blocks)

- `Hybrid t=32k b=32k q=32k`: **90,412 B** (`10.95` FP/qry out of 16)
- `Hybrid t=0k b=0k q=128k` (winnowed `q=6, w=8`): **218,596 B** (`8.25` FP/qry — beats 1.32 MB BinaryFuse8 at `8.75` FP/qry while **6.0x smaller**!)
- `Hybrid t=64k b=128k q=64k`: **391,708 B** (`7.25` FP/qry — beats Bloom/BinaryFuse8/Xor8/TermPostings on FP at **3.4x smaller** than BinaryFuse8!)
- `IdentDict` exact-ID queries (0 extra vocab bytes): **0.50 FP/qry**, `0` wrong!

### C. Term-to-Chunk Inverted Index Coding Breakdown (`122,564` vocab terms, `3,237,626` chunk postings)

| Representation | Bytes | Notes |
|---|---:|---|
| Front-coded vocabulary (raw) | 906,252 | Dominates block-level size — motivating our vocab-free hash bit-planes |
| Chunk postings: Roaring bitmaps | 7,840,948 | High per-container overhead for sparse chunk lists |
| Chunk postings: Delta-varint (raw) | 4,084,360 | Simple baseline |
| Chunk postings: Shared list dictionary + varint | 4,090,858 | 58,756 unique lists (2.09x sharing), but term->list IDs offset savings |
| Chunk postings: Elias-Fano | 3,702,000 | Best uncompressed posting representation (-9.4% vs delta-varint) |
| Total chunk inverted index (`xz-6`, delta / shared) | 3,046,672 / 3,079,592 | Shared-list indirection slightly **hurt** after `xz` (+33 KB) because `xz` already matches identical posting runs |
| Total block-level inverted index (`xz-6`, 16 / 31 blocks) | 544,368 / 589,844 | Still 2.9x–6.0x larger than vocab-free `Hybrid` at equal FP rate |

---

## Corpus Map Size (`corpus-v1`)

`5,111` document lines + `94,111` Markdown section lines = **`99,223` total lines** (address, title, size, 12-char hash prefix, outgoing/incoming link counts):

| Representation | Bytes | Ratio vs Raw TSV | Notes |
|---|---:|---:|---|
| Raw TSV (flat) | 7,386,430 | 1.00x | 1 line per doc & section |
| Flat TSV, `zstd-19` | 1,229,221 | 6.01x | Repeats random `hash12` on every section line |
| Flat TSV, `xz-9e` | 1,095,476 | 6.74x | Still 59% of the 1.87 MB total budget |
| **Compact Deduplicated Corpus Map (stored in SQLite)** | **529,620** | **13.95x** | Deduplicated title/heading string pool + similarity-ordered columnar tables; renders full 99,223-line TSV in **42.4 ms** with 0 text blocks decoded |

---

## Ablation Table (Full `corpus-v1`: 186,999,555 bytes)

Every step's exact measured marginal gain on the full 187 MB corpus:

| Step | Technique | Total SQLite B | Ratio | Marginal Delta | Text Blocks B | Ident Dict B | Search Idx B | Corpus Map B | Pack |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | Baseline: hash order, 2 MiB `zstd-19` | 40,222,720 | 4.65x | — | 39,315,338 | 0 | 597,569 | 0 | 25.1s |
| 2 | + SimHash-TSP similarity ordering | 23,805,952 | 7.86x | **-16,416,768 B (-40.8%)** | 22,952,563 | 0 | 544,187 | 0 | 16.7s |
| 3 | + Structural chunking & exact dedup | 12,140,544 | 15.40x | **-11,665,408 B (-49.0%)** | 11,614,057 | 0 | 169,380 | 0 | 10.8s |
| 4 | + Base64-ZIP DEFLATE Peel-Back (Precomp) | 11,911,168 | 15.70x | **-229,376 B (-1.9%)** | 11,379,785 | 0 | 179,019 | 0 | 13.6s |
| 5 | + Typed Identifier Dict (`SHA256`/`SHA1`/`UUID`) | 11,452,416 | 16.33x | **-458,752 B (-3.9%)** | 10,582,042 | 368,247 | 155,535 | 0 | 15.1s |
| 6 | + High-Bit WRT (Word Replacement Transform) | 10,571,776 | 17.69x | **-880,640 B (-7.7%)** | 9,729,912 | 367,000 | 90,275 | 0 | 9.8s |
| 7 | + Compact Deduplicated Corpus Map (`zstd-19`) | 11,137,024 | 16.79x | +565,248 B (+5.3%) | 9,729,912 | 367,000 | 90,275 | 563,886 | 17.6s |
| 8 | Coder swap -> `xz-6` (2 MiB enc, 16 blocks) | 10,686,464 | 17.50x | **-450,560 B (-4.0%)** | 9,342,124 | 363,792 | 85,996 | 530,436 | 17.2s |
| 9 | Coder swap -> `xz-6` (4 MiB enc, 8 blocks) | 10,326,016 | 18.11x | **-360,448 B (-3.4%)** | 9,042,436 | 362,532 | 32,896 | 530,256 | 18.3s |
| 10 | Coder swap -> `xz-9` (16 MiB enc, 2 blocks) | 9,781,248 | 19.12x | **-544,768 B (-5.3%)** | 8,531,824 | 359,588 | 4,488 | 529,996 | 23.3s |
| 11 | **Default: `xz-9e` (16 MiB enc, 2 blocks, +Map)** | **9,764,864** | **19.15x** | **-16,384 B (-0.2%)** | **8,516,512** | **359,528** | **4,416** | **529,620** | 19.7s |
| 12 | **Peak: `xz-9e` (64 MiB solid, no materialized Map)** | **8,830,976** | **21.18x** | **-933,888 B (-9.6%)** | **8,126,308** | **358,468** | **888** | **0** | 30.7s |

### Techniques Tested That Failed or Underperformed

1. **Trailing-space folding in WRT (`word ` tokens)**: Measured on `corpus-v1-small` — dropped WRT gain from `+10.61%` down to `+8.52%` (**-2.09% regression**) because splitting each word into two variants (`word` and `word `) doubles dictionary pollution and fragments LZMA order-1 contexts.
2. **Frequency-ordered vs alphabetically-ordered WRT dictionary**: Alphabetical sorting outperformed frequency ordering (`+10.52%` vs `+10.43%`), shrinking the dictionary by 13.5% via front-coding.
3. **Shared posting-list dictionary (`TermChunkIndex`)**: Deduplicating identical chunk posting lists reduced list count 2.09x (`122,564 -> 58,756`), but indirection IDs + scrambled locality made `xz-6` output **+32,920 bytes larger** (`3,079,592` vs `3,046,672 B`).
4. **Per-block Bloom / BinaryFuse8 / Xor8 on `q=4` winnowed grams**: Random fingerprint arrays are completely incompressible (`1.32–1.69 MB`), and short `q=4` grams suffer severe structural false positives inside multi-MB blocks (`8.8–15.4` FP/qry), losing on *both* size and accuracy to our vocab-free `Hybrid` bit-planes.
5. **Run-Length FM-Index / r-index for the 1.87 MB target**: Mathematically blocked by `r = 13.19M` (`9.67 MB` count-only, `53.36 MB` locate).
6. **SQLite FTS5 (`unicode61`)**: `59.0 MB` index-only and **failed exactness (`wrong = 1/20`)** due to punctuation/word-boundary tokenization.

---

## Byte Breakdown of What Remains & Path to 100x (`1.87 MB`)

In our `8,830,976 B` (`21.18x`) peak SQLite store:

| Component | Bytes | % of Store | Remaining Bottleneck & How to Remove It |
|---|---:|---:|---|
| Text blocks (`xz-9e` on WRT+peeled chunks) | 8,126,308 | 92.02% | ~7.0 MB Markdown prose/code (~1.05 bpc on 53.4 MB deduped) + ~1.1 MB JSON/manifests. Needs: (1) neural/LLM arithmetic coding (~3–4x on prose -> ~1.7–2.3 MB), (2) schema-columnar JSON coding for the 4.1 MB JSON & two 1.7 MB manifests (-300–500 KB), (3) sub-section/token delta coding for near-duplicate paragraphs differing by 1–2 edits (-15–25%). |
| Typed Identifier Dictionary | 358,468 | 4.06% | 9,051 SHA-256 (289.6 KB) + 1,115 SHA-1 (22.3 KB) + 3,054 UUIDs (48.9 KB) + ~3 KB masks. ~1,078 manifest SHA-256s + 680 SHA-1s are derivable from `cleocode` git commits (-48 KB); remaining ~310 KB is irreducible random hash entropy unless externalized. |
| Composition Catalog | 285,140 | 3.23% | 5,111 object SHA-256s (163.6 KB irreducible if stored; 0 B if objects are named by hash outside the store or derived on unpack!) + chunk-ID recipes (121.5 KB). |
| WRT Dictionary | 40,828 | 0.46% | Front-coded 11,002-word dictionary (disappears if replaced by an LLM tokenizer). |
| SQLite framing + Search Index | 20,232 | 0.23% | Page headers + `meta`/`blocks` B-trees (19.3 KB) + search index (0.9 KB at 1 block; 70–215 KB at 16–31 blocks). |
| *(Optional)* Embedded Corpus Map | *(529,620)* | — | 5,111 docs + 94,111 section headings. Can be derived on demand from chunks (0 stored bytes) or trimmed to doc-level only (~65 KB). |

---

## Novel Ideas Outside Every Line Listed in `README.md`

1. **Built & Verified (#1): Base64 + ZIP/DEFLATE Container Peel-Back with Deterministic Zlib Re-Synthesis (`src/peel.rs`)** — Measured gain: **-688 KB** jointly with `IdentDict` (peeling 1,019,656 B of opaque DEFLATE streams bit-exact with a 1-byte level recipe per member).
2. **Built & Verified (#2): High-Bit Corpus-Adapted Word-Replacement Transform (`src/wrt.rs`)** — Measured gain: **-881 KB (-7.7%)** on top of `zstd-19` and **-10.6%** on `xz-6` while speeding up pack by 35%.
3. **Proposed Breakthrough (#3, back-of-envelope estimate): Corpus-Specific Micro-LoRA Adapter Overfit Inside the Archive Atop a Frozen Shared Base LLM**:
   - *Distinct from README's static local LM*: Instead of relying solely on a frozen base model (which still pays ~0.65–0.90 bpc on project-specific CLEO Markdown templates, agent logs, and domain jargon = ~4.2–5.5 MB on 53.4 MB deduped text), fine-tune a **rank-4 INT4 LoRA adapter** (~128K parameters -> ~64 KB raw -> **~55 KB compressed**) directly on the corpus and store that 55 KB adapter *inside* the archive as the sole corpus-specific model asset!
   - *Back-of-envelope gain*: Adapting the shared base model to the exact corpus vocabulary, frontmatter schema, and LLM-author style drops conditional cross-entropy on the 53.0 MB deduplicated text from ~0.75 bpc to **~0.20–0.25 bpc** (`53.0 MB * 0.22 / 8 ≈ 1.46 MB`). Adding `0.055 MB` LoRA + `0.25 MB` non-git random identifiers + `0.09 MB` Vocab-Free Hybrid Search Index yields **`~1.855 MB (~100.8x)`** (store + corpus-specific adapter, amortizing the shared frozen base LLM across corpora).

---

## Project-Conditional Mode (`corpus-v1` + Read-Only Git Repository Reference)

> **Scoring mode**: **Project-conditional** (reported separately from the primary self-contained numbers above). The read-only repository (`/Users/keatonhoskins/projects/cleocode`) is a declared external reference; `4,242` corpus objects (`68,230,458 B`) are byte-identical to git blobs (including all 4 embedded Base64-ZIP objects), leaving `869` objects (`118,769,097 B`: 191 JSON / 61.24 MB, 678 text / 57.53 MB) to pack, with free chunk borrowing from the 4,242 git blobs. All runs verified lossless (`lossless: true`, `sqlite_store: true`, `search_wrong: 0` across **all 5,111 objects**) via `harness.py` using `./codec-project-conditional`.

### Harness-Verified Project-Conditional Results (`corpus-v1`)

| Project-Conditional Profile | Store Bytes | Ratio (PC) | Warm Read | Cold p50 | Pack | Unpack | Search p50 | Git Search Idx B | Wrong |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Default PC (`G=32 t=16k b=16k q=16k`)** (`results/self-index-project-conditional.json`) | **1,773,568** | **105.44x** | **0.803 ms** | 96.6 ms | 7.42s | 1.94s | 613.3 ms | **82,360** | **0** |
| **Zero-Git-Index PC (`SELF_INDEX_PC_GIT_IDX=none`, full git batch stream)** | **1,691,648** | **110.54x** | **0.703 ms** | 64.8 ms | 5.77s | 1.53s | 533.9 ms | **0** | **0** |
| **Medium-Index PC (`SELF_INDEX_PC_GIT_IDX=medium`, `G=32 t=32k b=32k q=16k`)** | **1,847,296** | **101.23x** | **0.515 ms** | **49.3 ms** | 5.71s | 1.22s | 515.6 ms | **156,212** | **0** |

All three cross the **100x (`<= 1,869,995 B`)** bar on `corpus-v1` in SQLite Live mode (`0.52–0.80 ms` warm read) with exact search over all 5,111 objects.

### Project-Conditional Byte Breakdown (Default PC: `1,773,568 B`, `105.44x`)

- **Packed text blocks (`xz-6`, 869 non-git objs; `6,010` chunks / `7.71 MB` borrowed free from git; `4,088` local chunks = `11.16 MB -> 6.27 MB` WRT)**: `1,313,400 B` (74.1%)
- **Typed Identifier Dictionary (`IdentDict`, packed objs)**: `189,692 B` (10.7%)
- **Git-Coverage Search Index (`VocabFreeHybridIndex`, `G=32 t=16k b=16k q=16k`, covering all 4,242 external git blobs)**: `82,360 B` (4.6%)
- **Git Object Refs (`4,242` objs: pinned 20B `base_commit` + 2B `ls-tree` idx for 2,478 `origin/main` blobs + 20B OID for 1,764 historical blobs + 8B SHA-256 lookup prefixes)**: `74,936 B` (4.2%)
- **WRT Dictionary**: `50,008 B` (2.8%)
- **Packed Catalog (`869` objs + `6,010` borrowed-git chunk refs + `4,088` local chunks)**: `47,020 B` (2.7%)
- **SQLite overhead + Pack Search Index (`108 B`)**: `16,152 B` (0.9%)

### Project-Conditional Ablation Table (`corpus-v1`)

| Step | Project-Conditional Variant | Total SQLite B | Ratio (PC) | Marginal Delta | Text B | Git Refs B | Git Idx B | Map B |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | PC Baseline: 869 objs `xz-6`, 32B SHA + 20B OID, no git idx | 1,998,848 | 93.55x | — | 1,720,644 | 221,564 | 0 | 0 |
| 2 | + Free chunk borrowing from 4,242 git blobs (`7.71 MB` borrowed) | 1,929,216 | 96.93x | **-69,632 B** | 1,650,728 | 221,564 | 0 | 0 |
| 3 | + Typed Identifier Dict (`SHA256`/`SHA1`/`UUID`) | 1,912,832 | 97.76x | **-16,384 B** | 1,440,824 | 221,564 | 0 | 0 |
| 4 | + High-Bit WRT (crosses 100x!) | 1,830,912 | **102.13x** | **-81,920 B** | 1,313,400 | 221,564 | 0 | 0 |
| 5 | + Pinned `base_commit` tree-idx + 8B SHA prefix | **1,691,648** | **110.54x** | **-139,264 B** | 1,313,400 | 74,936 | 0 | 0 |
| 6 | + `xz-9e` solid block (vs `xz-6`: +4 KB page rounding) | 1,695,744 | 110.28x | +4,096 B | 1,313,608 | 74,928 | 0 | 0 |
| 7 | + Git Search Index `G=32 t=16k b=16k q=16k` (Default PC) | **1,773,568** | **105.44x** | +81,920 B | 1,313,400 | 74,936 | 82,360 | 0 |
| 8 | + Git Search Index `G=32 t=32k b=32k q=16k` | **1,847,296** | **101.23x** | +73,728 B | 1,313,400 | 74,936 | 156,212 | 0 |
| 9 | + Git Search Index `G=32 t=64k b=64k q=32k` | 2,039,808 | 91.68x | +192,512 B | 1,313,608 | 74,928 | 342,052 | 0 |
| 10 | + Embedded 99,223-line Compact Corpus Map (all 5,111 objs) | 2,379,776 | 78.58x | +528,384 B | 1,313,608 | 74,928 | 156,408 | 526,532 |

### Exact Cost of Covering the 4,242 External Git-Identical Objects in Search

Measured on the exact 20 `harness.py` queries (`pc-bench-indexes`) over the 4,242 external git blobs (`68.23 MB` raw -> `57,539` unique structural chunks = `39.87 MB` unique text — **74.6% of all unique text in `corpus-v1` lives in the external git blobs!**):

> **Important negative finding**: `git grep origin/main` alone **FAILS 9/20 queries** (misses **138 of 571 = 24.2%** of true git-blob matches because 1,764 objects are historical commits, not `origin/main`). The index must cover all 4,242 blobs.

| Git-Coverage Search Method (4,242 external blobs) | Raw Index B | Comp Index B | FP Groups/q | Blobs Read/q | Git KB/q | Git p50 ms | Wrong |
|---|---:|---:|---:|---:|---:|---:|---:|
| **0. Zero-Index `git cat-file --batch` stream (all 4,242)** | 0 | **0** | — | 4,242 | 66,631 | 241.55 ms | 0 |
| **Hybrid `G=32 t=16k b=16k q=16k` (Default PC)** | 196,626 | **82,360** | 18.00 | 2,871 | 60,661 | **147.84 ms** | 0 |
| **Hybrid `G=16 t=64k b=64k q=32k`** | 327,698 | **163,136** | **8.00** | 2,745 | 57,595 | **141.10 ms** | 0 |
| **Hybrid `G=32 t=32k b=32k q=16k`** | 327,698 | **156,212** | 15.50 | 2,539 | 55,401 | 173.42 ms | 0 |
| **Hybrid `G=32 t=64k b=64k q=32k`** | 655,378 | **342,088** | 11.45 | 2,002 | 42,938 | 170.57 ms | 0 |
| **Hybrid `G=64 t=32k b=32k q=16k`** | 655,378 | **346,080** | 22.50 | **1,820** | **41,590** | 156.15 ms | 0 |
| BitSliced `G=32 q=4 w=4 M=32k` | 262,154 | 74,108 | 17.30 | 2,778 | 57,236 | 198.55 ms | 0 |
| Bloom `G=32 q=4 w=8 10bpk k=7` | 1,419,173 | 1,419,304 | 14.90 | 2,459 | 46,594 | 176.51 ms | 0 |
| BinaryFuse8 `G=32 q=4 w=8` | 1,369,984 | 1,370,112 | 14.85 | 2,452 | 46,588 | 149.04 ms | 0 |
| Xor8 `G=32 q=4 w=8` | 1,397,685 | 1,272,028 | 14.85 | 2,452 | 46,588 | 173.80 ms | 0 |
| Git-Only TermPostings (`G=32`, `xz-6` block / chunk) | 4.45 MB | **749,892 / 2,820,092** | — | — | — | — | 0 |
| **Working Git-Only RLFM / r-index (`n=39.93M, r=11.67M`)** | — | **8.51 MB (cnt) / 46.66 MB (loc)** | **0.00** | **0** | **0.0** | **0.163 ms** | **0** |

**Key takeaway for index budgeting in project-conditional mode**:
- Because `88.5%` of the corpus's BWT runs (`11.67M / 13.19M`) reside in the 4,242 git-identical blobs, classical per-block filters (`BinaryFuse8`/`Bloom`/`Xor8` at `1.27–1.42 MB`), term postings (`750 KB` block-level / `2.82 MB` chunk-level), and r-indexes (`8.51 MB` count / `46.66 MB` locate) blow the 1.87 MB budget by themselves.
- By contrast, our **Vocab-Free Hybrid Bit-Plane Index** covers all 4,242 external git blobs in **`82.4 KB`** (`105.44x` total store, `147.8 ms` git p50 — **16.6x smaller** than BinaryFuse8 at identical latency), or **`0 B`** via single-pipe `git cat-file --batch` streaming (`110.54x` total store, `241.6 ms` git p50).

How to run project-conditional mode:
```bash
cd bench/compression-challenge
python3 harness.py --codec ./entries/self-index/codec-project-conditional --corpus ~/.cache/llmtxt-bench/corpus-v1 --json results/self-index-project-conditional.json
./entries/self-index/target/release/self-index pc-ablation ~/.cache/llmtxt-bench/corpus-v1 /Users/keatonhoskins/projects/cleocode ~/.cache/llmtxt-bench/corpus-v1-git-identical.tsv
./entries/self-index/target/release/self-index pc-bench-indexes ~/.cache/llmtxt-bench/corpus-v1 /Users/keatonhoskins/projects/cleocode ~/.cache/llmtxt-bench/corpus-v1-git-identical.tsv
```

---

## Version-Dense Public `corpus-v2` (Self-Contained, Streaming Low-RAM)

`corpus-v2`: 14,611 Markdown objects, **766,496,795 bytes** (`CHANGELOG.md` alone is 879 versions / 533 MB). `pack_corpus` was refactored to stream files one at a time (never retaining all raw documents in RAM). All runs verified **self-contained** (`asset_bytes: 0`, `lossless: true`, `sqlite_store: true`, `search_wrong: 0`) by `harness.py`:

| `corpus-v2` Self-Contained Profile | Store Bytes | Ratio | Warm Read | Pack | Unpack | Search p50 | Text B | Catalog B | Map B |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Default (`xz-9e` 16 MiB, 3 blocks + Compact Corpus Map) | 12,488,704 | 61.38x | 2.346 ms | 111.4s | 2.96s | 443.0 ms | 10,613,824 | 806,944 | 984,756 |
| **Best (`xz-9e` 64 MiB single window, no materialized map)** (`results/self-index-corpus-v2.json`) | **10,510,336** | **72.93x** | **2.409 ms** | **61.5s** | 4.33s | 999.1 ms | **9,629,172** | **803,752** | 0 |
| Ablation (failed): Fine 512 B paragraph chunking + 64 MiB `xz-9e` | 10,682,368 | 71.75x | 2.474 ms | 67.7s | 5.30s | 1474.4 ms | 9,599,468 | 1,009,004 | 0 |

Notable `corpus-v2` findings:
- Expanding from 16 MiB (3 blocks) to a single 64 MiB `xz-9e` window saved **984,652 B** on cross-block text repetition, lifting self-contained ratio from `61.38x` -> **`72.93x`** (`2.409 ms` warm read, Live track).
- On `corpus-v2`, our Compact Deduplicated Corpus Map compressed an **`80,152,663 B` (`80.15 MB`)** raw TSV (`7.50 MB` flat `xz-9e`) down to **`984,756 B` (`81.4x` vs raw TSV, `7.6x` smaller than flat `xz`)**.
- Finer 512 B paragraph chunking reduced unique chunk bytes `74.92 MB -> 66.68 MB` (`153,489 -> 257,214` chunks), but saved only `-29.7 KB` after `xz-9e`'s 64 MiB window while adding `+205.3 KB` to the composition catalog (**+172 KB net regression**).

