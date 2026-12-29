# json-columnar

Lossless, random-access codec for the compression challenge. Python 3.14, Brotli, and PPMd are public source dependencies; there are no trained dictionaries or other decoder-side assets.

## Method

- Parse each JSON object and detect compact/pretty style, ASCII escaping, indentation, and trailing newline. Three objects totaling 601,696 bytes that do not round-trip use a raw fallback stream.
- Intern strings, numbers, schemas, arrays, and dictionaries into a directed acyclic graph. This stores each distinct array/dictionary record once.
- Group dictionaries by key schema and arrays by width. Write values column by column and delta-code adjacent node references. Dictionary keys use a separate schema table.
- Front-code strings, bit-pack lowercase 40/64-character hex strings and UUIDs, zigzag-code integers, and store floats as IEEE-754 bits. Float pool identity includes the bits, preserving distinctions such as signed zero.
- Route strings of at least 100 UTF-8 bytes to a separate prose stream. Each stream independently selects the smallest of xz -9e, Brotli q11/w24, PPMd order 16, or PPMd order 8; a coder byte is stored per stream.
- Order JSON by top-level key family and content. Store other objects in content-ordered 16 MiB zstd-22 blocks.
- A binary index maps content hashes to JSON roots or compressed blocks. The single store file can be held in a SQLite `BLOB` or Postgres `bytea`; `get`, `getmany`, and exact literal `search` are implemented.

## Run

```sh
cd bench/compression-challenge/entries/json-columnar
uv sync
PATH="$PWD/.venv/bin:$PATH" JC_STATS=/tmp/json-columnar-stats.json \
  .venv/bin/python ../../harness.py --codec ./codec.py \
  --corpus ~/.cache/llmtxt-bench/corpus-v1 \
  --json ../../results/json-columnar.json
```

`JC_STATS` writes aggregate stream sizes only. Useful ablations are `JC_NO_RECORD_DEDUP=1`, `JC_NO_COLUMNAR=1`, `JC_NO_TYPED_STRINGS=1`, `JC_NO_FRONT=1`, `JC_LEX_STRINGS=1`, `JC_LOCAL_DICT=1`, `JC_NO_TEXT_SPLIT=1`, `JC_HASH_ORDER=1`, `JC_SORT_RECORDS=1`, `JC_NO_DELTA=1`, and `JC_RAW_JSON=1`.

## Verified result

Full `corpus-v1`, harness-verified lossless, 5,111 objects, 186,999,555 input bytes:

| Metric | Result |
|---|---:|
| Store | 11,612,287 bytes |
| Overall ratio, with assets | **16.10x** |
| Decoder assets | 0 bytes |
| Pack | 29.42 s |
| Unpack | 1.38 s |
| Warm random read average | 2.62 ms |
| Cold get p50 / max | 84.01 / 768.91 ms |
| Exact search | 20/20 correct, 1,018.03 ms p50 |
| JSON raw | 67,712,372 bytes |
| JSON graph + JSON hash index | **2,182,406 bytes (31.026x)** |

The non-JSON blocks and their index occupy 9,429,841 bytes; the common file header occupies 40 bytes. The JSON target of 300,000 bytes was not reached: another 1,882,406 bytes must be removed.

### Remaining JSON bytes

| Stream | Compressed bytes |
|---|---:|
| Long strings / prose (Brotli) | 1,304,150 |
| Short strings (PPMd-16) | 481,025 |
| Column references (xz) | 240,521 |
| Three exact-format fallbacks (PPMd-8) | 74,778 |
| Key dictionary (PPMd-16) | 33,995 |
| Schemas (Brotli) | 23,303 |
| Numbers (xz) | 16,677 |
| JSON hash index | 7,392 |
| Roots and tags (Brotli) | 412 |
| Graph container headers | 153 |
| **Total** | **2,182,406** |

Prose is 59.8% of the remaining JSON store. A path to 300 KB requires roughly 150 KB for long prose, 60 KB for short strings, 40 KB for columns, 20 KB for dictionaries/numbers, and elimination of the 75 KB fallback stream, plus the 7.5 KB index/container.

## Ablations

Each row is a measured before/after comparison at the stated revision; rows from different revisions are not additive.

| Change | Before | After | Marginal effect |
|---|---:|---:|---:|
| Raw whole-JSON xz baseline, including JSON index | 2,172,308 | 2,182,406 final | Final graph is 10,098 bytes larger |
| Initial interned graph vs raw xz | 2,172,308 | 2,301,172 | Initial transform lost 128,864 |
| Disable array/dictionary dedup | 2,295,957 | 2,841,621 | Dedup saves **545,664** |
| Disable front coding | 2,295,957 | 2,349,513 | Front coding saves **53,556** |
| Disable columnar schema/array grouping | 2,295,957 | 2,342,209 | Grouping saves **46,252** |
| Lexicographic instead of first-use string IDs | 2,273,601 | 2,295,957 | First-use IDs save **22,356** |
| Disable typed hex/UUID strings | 2,295,957 | 2,305,313 | Typed strings save **9,356** |
| Hash order instead of family/content order | 2,269,589 | 2,273,601 | Ordering saves **4,012** |
| Per-column local dictionaries | 2,273,601 | 2,287,153 | **Lost 13,552**; disabled |
| Joint short/long string stream, final coders | 2,191,526 | 2,199,096 | **Lost 7,570**; split retained |
| Per-stream xz/Brotli/PPMd selection | 2,269,589 | 2,191,526 | Saves **78,063** |
| Disable delta-coded column references | 2,182,406 | 2,191,526 | Delta coding saves **9,120** |
| Similarity-sort records, with delta coding | 2,182,406 | 2,189,473 | **Lost 7,067**; disabled |
| Hash vs content order for non-JSON, same 16 MiB zstd blocks | 17,389,850 store | 11,699,470 store | Content order saves **5,690,380** |
| Raw JSON PPMd-16, code length only; decoder built, not harness-run | 2,163,996 raw xz section | 2,809,941 | **Lost 645,945** |

A quadratic `SequenceMatcher` patch experiment for the three formatting fallbacks was stopped for excessive CPU on the shared host; it produced no size result and is not claimed as a gain.

## What gets further

1. Replace the long-string Brotli stream with the council's model-based text coder. Its measured handoff is 2,854,648 raw bytes coded to 1,304,150 bytes; the 300 KB JSON target needs this stream near 150 KB.
2. Replace raw formatting fallback with a lexer that preserves number tokens, escape spelling, and whitespace while still interning parsed values. The current three-object fallback costs 74,778 bytes.
3. Recover cross-document semantics for short strings: generated IDs, paths, timestamps, and repeated template fragments still cost 481,025 bytes after PPMd.

An idea outside the listed lines of attack is **constraint-solver inversion of stochastic generators**. For a repeated snapshot family, synthesize a small program with unknown PRNG seeds, ordering choices, timestamps, and prose choices; use an SMT/SAT solver to find witnesses, then store only the program and residual choice stream. The decoder solves once per family and verifies every output hash. If the large snapshot families cover 80% of the current prose and column bytes, cutting their roughly 1.75 MB contribution to a 100 KB choice stream plus 50 KB of generator/residual data would save about 1.6 MB and put JSON near 0.6 MB; combining that with the text coder above gives a plausible route below 300 KB.
