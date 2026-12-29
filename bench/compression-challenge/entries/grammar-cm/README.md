# grammar-cm · T861

**Self-contained corpus-v1 scores are 21.82× Archive and 19.51× Live.**
The lead verified both at commit `13108b3` with the unmodified harness,
including lossless recovery and exact search. The self-contained entry
points remain `./archive` and `./live`. The separate
[project-conditional results](#project-conditional-corpus-v1) depend on
the local cleocode Git history and exclude its size.

The new Git profiles and [self-contained history profile](#self-contained-corpus-v2)
have in-memory measurements only. CLEO deferred the small Git harness runs,
the corpus-v2 harness and the synthetic unit tests under external memory
pressure. Full harness verification of the Git profiles is with the lead.
No new lossless, warm-read or exact-search result is claimed here.

## Reproduce

Run from this directory. The entry points use the local venv. No corpus,
derived store, trained model or external dictionary belongs in this checkout.

```sh
uv venv .venv
uv pip install --python .venv/bin/python zstandard==0.26.0 pyppmd==1.3.3
corpus="$HOME/.cache/llmtxt-bench/corpus-v1"
mkdir -p ../../results
cleo run --wait --class test -- .venv/bin/python -m unittest test_codec
for track in live archive; do
  cleo run --wait --class test -- .venv/bin/python ../../harness.py \
    --codec "./$track" --corpus "$corpus-small"
  cleo run --wait --class test -- .venv/bin/python ../../harness.py \
    --codec "./$track" --corpus "$corpus" --json "../../results/grammar-cm-$track.json"
done
```

Both entry points implement pack, unpack, getmany, get and literal search.
Use a new store path and an existing empty output directory. To reproduce
the aggregate profiles without retaining the corpus or a store, run one at
a time.

```sh
.venv/bin/python measure.py live "$corpus"
.venv/bin/python measure.py archive "$corpus"
.venv/bin/python measure.py archive "$corpus" --plain
.venv/bin/python ablate.py grammar "$corpus"
.venv/bin/python ablate.py columns "$corpus"
.venv/bin/python factors.py "$corpus"
.venv/bin/python entropy.py "$corpus"
```

Measurements used CPython 3.14.7, SQLite 3.53.1, zlib 1.2.12 and zstd
1.6.0 on arm64 macOS. Compression runs on one CPU thread. Archive
uses a 1 GiB PPMd model rebuilt from scratch in RAM.

## Representation

* Verify SHA-256 filenames at pack. Group objects by first non-space byte
  (opening brace or bracket goes in the JSON group), then decreasing
  original length and ascending digest for ties. Bound blocks to 128 MiB.
* Run `unwrap.unwrap` before tokenization. Its ZIP adapter detects canonical
  base64, preserves raw container gaps and headers, and exposes UTF-8
  members to the same dictionary and text coder as everything else.
  It keeps the level of a raw DEFLATE stream only after reproducing all
  compressed bytes and then reproducing the whole base64 string. Four
  archives qualified. Unsupported bytes pass through. The inverse
  `unwrap.restore` runs after expanding identifiers. The adapter handles one
  layer. Recursive ZIP and gzip can use this hook with nested framing.
  Decoding recipes requires a bit-compatible zlib implementation.
* Three shared first-use dictionaries hold binary UUIDs and 40- and
  64-character lowercase hex values. Each reference is one byte outside
  UTF-8 and a 16-bit ordinal. SHA-256 mentions naming other corpus objects
  instead carry their object ordinal. Recompute and cache the referenced
  digest from the expanded bytes, even across blocks. The lexical matcher
  permits adjacent hex runs, so counts differ from word-bounded scans.
  It found 8,333 links to 223 objects, rising to 8,346 links after unwrapping.
* Live uses zstd level 22 with a 27-bit window. Archive uses PPMd7 order
  24 on prose and XZ/LZMA2 preset 9 extreme with lc=4 and pb=0 on JSON.
  Both keep a block digest. The format targets this frozen, NUL-free UTF-8
  corpus. It assumes acyclic object references and at most 65,536 objects
  and 65,536 entries per identifier type.
* A single SQLite file contains `blocks`, `objects`, `identifiers` and a
  `composition` view. SQL window sums turn lengths into byte ranges.
  A signed 16-bit SHA prefix selects candidates. Reads check the requested
  full SHA before returning a hit. A request decodes each needed block
  once and caches its compact bytes. A cross-block link can load both.
  Search memoizes exact literal results for distinct expanded lines across
  all objects. It still expands the templates. Empty and multiline queries
  use direct byte search so matches can span boundaries.

```sql
SELECT c.id, c.block, b.method, c.start, c.stop
FROM composition c JOIN blocks b ON c.block=b.id ORDER BY c.id;
SELECT width, length(entries)/width AS distinct_values FROM identifiers;
```

## Measured byte ledger

| Component | Live bytes | Archive bytes |
|---|---:|---:|
| 4,880 text objects, 117,698,900 template bytes | 7,954,019 | 7,016,446 |
| 231 JSON objects, 66,637,752 template bytes | 1,161,558 | 1,085,284 |
| 9,115 binary SHA-width values | 291,680 | 291,680 |
| 1,259 binary 20-byte values | 25,180 | 25,180 |
| 3,058 UUIDs | 48,928 | 48,928 |
| Flat directory and headers | 30,774 | 30,774 |
| Flat total | 9,512,139 | 8,498,292 |
| SQLite above flat | 70,453 | 70,540 |
| **SQLite total** | **9,582,592** | **8,568,832** |
| External assets | 0 | 0 |
| Size ratio with and without assets | 19.51× | 21.82× |
| Excess over 1,869,995 | 7,712,597 | 6,698,837 |

The flat comparator counts the same compressed payloads and dictionaries,
two 45-byte block headers, three 6-byte column headers and 5,111 six-byte
prefix/length records. SQLite size is the exact byte count from
`Connection.serialize()` with 2,048-byte pages. No decoder-side assets
are omitted. Public libraries and executable code are excluded by the rules.

| In-process operation | Live | Archive |
|---|---:|---:|
| Pack to SQLite | 39.61 s | 33.49 s |
| Load and check both blocks | 0.162 s | 18.549 s |
| Expand all objects after load | 0.783 s | 0.789 s |
| 300 random slices after load, mean | 0.103 ms | 0.102 ms |

See [Live](measurements/live.json) and [Archive](measurements/archive.json).
These profiles exclude process startup and output files. The slice benchmark
uses resident blocks after full expansion and includes field reconstruction.
The harness times a fresh getmany process including loading, writing and
hashing. The lead confirmed exact search. No harness latencies are inferred from these profiles.

## Ablations

Full corpus, bytes. The initial inline prototype placed binary identifiers
directly in templates and only linked same-block objects. `--plain` uses the
shared dictionaries and global links with ZIP handling disabled. Every row
below includes SQLite.

| Change | Live before → after | Archive before → after |
|---|---:|---:|
| Inline → shared dictionaries and global links | 10,309,632 → 10,295,296 | 9,338,880 → 9,304,064 |
| Expose ZIP members before tokenization | 10,295,296 → 9,582,592 | 9,304,064 → 8,568,832 |
| Replace zstd with chosen Archive coders | 9,582,592 → 8,568,832 | −1,013,760 |

In Archive, ZIP recipes cut the JSON stream from 1,945,260 to 1,085,284,
while binary columns grew from 240,112 to 365,788. The net store reduction
was 735,232 bytes. Earlier in-memory profiles are retained in
`measurements/*-inline.json` and `measurements/*-plain.json`.

### Stream screens

The next tables exclude object framing and SQLite and do not score as stores.
For experimental structures without an inverse the label is **code length,
decoder not built**. Positive changes cost bytes.

| Structure under zstd-9 | Before | After | Change |
|---|---:|---:|---:|
| First-use paragraph dictionary | 13,771,143 | 12,254,537 | −1,516,606 |
| First-use line dictionary | 13,771,143 | 12,747,083 | −1,024,060 |
| One batched RePair sweep on line IDs | 12,747,083 | 12,901,747 | +154,664 |
| Eight sweeps vs unpaired line IDs | 12,747,083 | 13,089,516 | +342,433 |
| Greedy token-overlap clusters | 13,771,143 | 12,362,434 | −1,408,709 |
| Sparse unbounded-distance LZ77 on clusters | 12,362,434 | 11,628,948 | −733,486 |
| Relative LZ against 2,205 representatives | 12,362,434 | 11,909,238 | −453,196 |

The line dictionary left 95,666,614 distinct bytes. Terminals with lengths
cost 11,782,019 and IDs cost 965,064. RePair's first 47,211 rules cost
128,176 and the new IDs cost 991,552. Paragraphs cost 11,879,172 plus
375,365. LZ77 won the structure screen. It spent 9,401,735 on literals and
markers, 446,184 on lengths and 1,781,029 on distances. Relative LZ spent
11,643,816, 70,886 and 193,907 respectively plus 629 in representative
flags. Both parsers probe 16-byte anchors on spaces, quotes, commas and
newlines, using byte equality to confirm every match. LZ77 retains one
candidate per bucket without a distance cutoff. The cluster screen orders
groups by the best overlap with prior representatives, requiring at least
a fifth of the sampled token hashes with a three-token minimum.

| Cumulative column extraction under zstd-9 | Before | After | Change |
|---|---:|---:|---:|
| SHA-256 links and dictionary | 13,771,143 | 13,649,213 | −121,930 |
| Other long hex | 13,649,213 | 13,580,682 | −68,531 |
| UUIDs | 13,580,682 | 13,505,201 | −75,481 |
| ISO timestamp dictionary | 13,505,201 | 13,554,627 | +49,426 |
| Task number deltas | 13,554,627 | 13,482,017 | −72,610 |
| Path dictionary | 13,482,017 | 13,431,998 | −50,019 |
| Decimal lengths and deltas | 13,431,998 | 13,382,961 | −49,037 |

This screen splits side columns progressively, including dictionary bytes
and ordinal streams. Final codecs keep low-entropy numbers, paths, task IDs
and timestamps in context. The 7–16-character mixed hex screen lowered the
two Archive payloads from 8,101,730 to 8,061,456 before its separate
per-kind dictionaries. The values alone need 33,505 bytes plus length
information, leaving less than 6,770 bytes of potential savings. This
short-ID trial has no decoder.

| Same final residual | zstd-22 | XZ lc4 pb0 | PPMd7 order 24 | Rust mixer |
|---|---:|---:|---:|---|
| Text | 7,954,019 | 7,741,232 | **7,016,446** | Build deferred |
| JSON | 1,161,558 | **1,085,284** | 1,334,238 | Build deferred |

Additional screens used inline binary fields before the ZIP pass.

* Text at PPMd order 20 improved from 7,289,078 to 7,250,094 with
  768 MiB → 1 GiB. At 1 GiB order 24 gave 7,099,911. Order 28 grew to
  7,327,092. Reversing the bytes gave 7,139,575, 7,143,774, 7,374,192
  and 7,251,444 at orders 20, 24, 28 and 32 respectively. Order 16
  forward gave 7,293,792.
* JSON XZ extreme went from 2,148,332 to 2,143,248 with pb=0, then
  2,142,684 with lc=4. Reversing this input grew it to 2,149,552.
* Seven 32 MiB Live blocks produced 11,406,721 compressed bytes. Two
  128 MiB-cap blocks reduced that to 10,208,114. Changing SQLite page
  size and replacing cumulative offsets plus 24-bit prefixes with lengths
  plus signed 16-bit prefixes cut the two-block Archive from 9,359,360
  to 9,338,880 including the 5,648-byte XZ parameter gain.

### Rust experiment

`src/predict.rs` indexes four recent continuations per eight-byte context.
A match of at least 16 bytes emits a NUL in one stream and a length plus
two-bit rank in another. The decoder rebuilds the same continuation index
even inside overlapping copies. `src/mix.rs` is an original CPU-only,
integer arithmetic coder and online logistic mixer with ten contexts
through order 16, word and character-class history, and separate adaptation
for byte and bit position. No weights or tables ship with it. The benchmark
also tries a greedy ordering on sampled 16-byte shingles. Run the probe
with a local `xz` executable on PATH.

```sh
cleo run --wait --class build -- cargo build --locked --release -j 1
cleo run --wait --class test -- cargo test --locked --release -j 1 mix::tests::round_trip
target/release/grammar-cm quick "$corpus-small"
target/release/grammar-cm probe "$corpus"
.venv/bin/python entropy.py "$corpus" --cm
```

Cargo check and Clippy passed. CLEO deferred the release builds, so there
are no mixer byte counts or Rust runtime results. This probe is separate
from the executable Python codecs. WebAssembly compilation is untested.

## Where the remaining bytes went

On the same uninterrupted order-24 PPMd text stream, bytes emitted by
descending source-size bucket were as follows. Encoder buffering can shift
a few bytes across bucket boundaries.

| Original size | Objects | Source bytes | PPMd output |
|---|---:|---:|---:|
| ≥256 KiB | 115 | 44,968,056 | 916,270 |
| 64–256 KiB | 216 | 30,556,309 | 697,796 |
| 8–64 KiB | 1,668 | 37,436,815 | 4,380,428 |
| <8 KiB | 2,881 | 6,326,003 | 1,021,947 |
| Final flush | | | 5 |

The 8–64 KiB bucket consumes 51.1% of Archive. Focus the next predictor on
those objects and their smaller siblings. Try coding only insertions and
edits relative to aligned source sections, conditioning the predictor on
both sides of a gap. Even deleting the entire JSON payload would leave a
5,613,553-byte deficit. At today's dictionary and directory costs, assigning
300,000 bytes to JSON leaves 1,102,893 for all other text, requiring a
5,913,553-byte reduction there. These are target budgets, not forecasts.

An independent space trade is a **static retrieval function** for object
addresses. A three-way XOR retrieval table at 1.23 slots per key and 13
bits per slot would map a known digest to its ordinal in about 10.2 KB.
Check the full hash on lookup to reject unknown keys. Elias–Fano offsets
would consume roughly 11 KB. That is about 9 KB below the flat directory,
and storing the two structures in BLOBs could recover much of the 70.5 KB
SQLite row overhead as well. It would trade direct SQL row access for a
decoder function. This is an unbuilt estimate.

## Project-conditional corpus-v1

**External reference required.** Both Git profiles rely on the local
cleocode Git object database. Its size is excluded from the ratios below.
All references, residuals, directory and SQLite pages are counted. The
figures come from complete in-memory SQLite images. The decoder checked
each referenced blob's SHA-256, verified the decoded template blocks and
expanded 186,999,555 bytes. The lead will verify the full project-conditional
stores with the harness. These figures do not establish per-object lossless
recovery or Live qualification.

| Stored bytes | [live-git](measurements/live-git.json) | [archive-git](measurements/archive-git.json) |
|---|---:|---:|
| Non-JSON residual | 807,429 | 737,510 |
| JSON residual | 660,113 | 660,113 |
| Binary identifiers | 49,036 | 49,036 |
| Git references with SHA-256 | 220,584 | 220,584 |
| Flat directory and headers | 5,326 | 5,326 |
| SQLite above flat | 24,936 | 23,175 |
| **Total SQLite bytes** | **1,767,424** | **1,695,744** |
| **Project-conditional ratio** | **105.80×** | **110.28×** |
| Bytes below the 100× limit | 102,571 | 174,251 |
| Pack to memory | 39.23 s | 21.59 s |
| Load and expand all objects | 3.50 s | 19.04 s |
| Resident random slice, 300 mean | 0.059 ms | 0.069 ms |

The directory includes a four-byte count, two block headers, three
column headers and six bytes per residual object in the flat comparator.
Directory and SQLite together cost 30,262 and 28,501 bytes respectively.

For scale, the entire local Git object database at measurement time held
1,594,743,916 logical bytes (all files under the Git objects directory,
no alternates). Charging that whole database once to this one corpus would
give **0.1171×** for either Git profile. The project-conditional scores above
apply when the receiver already has that history.

### What Git replaces

The packer checks the mapping against the source and reads every mapped
object through one read-only `git cat-file --batch` process. Each of 4,242
references occupies 52 bytes in `git_refs.pairs`, a full 32-byte SHA-256 and
a 20-byte Git blob ID. These replace 68,230,458 source bytes. Each read
command starts one batch process, requests blobs by full ID, checks type,
length and SHA-256, and caches the result. Git replacement objects, optional
locks and lazy fetching are disabled. The TSV is only needed at pack time.
A missing or changed blob fails the read.

The 869 residual objects total 118,769,097 bytes. The first-non-space
classifier places the empty file in the text group. That gives 678 text
objects (57,525,775 bytes) and 191 JSON objects (61,243,322 bytes). Git
references take the first ordinals, so digest mentions use their stored
SHA-256 directly. Reads of referenced objects can skip the residual blocks.
The first residual read reconstructs Git context, including ZIP recipes.
A packer and decoder need compatible zlib and PPMd implementations.

| Identifier | Original distinct | Git only | Shared with Git | Stored | Stored bytes |
|---|---:|---:|---:|---:|---:|
| SHA-width | 9,115 | 4,189 | 4,380 | 546 | 17,472 |
| 40-hex | 1,259 | 744 | 28 | 487 | 9,740 |
| UUID | 3,058 | 1,671 | 23 | 1,364 | 21,824 |
| **Total** | **13,432** | **6,604** | **4,431** | **2,397** | **49,036** |

The 6,604 Git-only entries eliminate 175,664 bytes. Seeding the three
dictionaries by walking referenced blobs in stored order removes another
141,088 bytes of shared entries. The store holds just the newly encountered
dictionary suffixes. Both counts include identifiers from ZIP members.

### Context ablation

All rows below measure residual streams with the same seeded identifier
dictionaries and exclude directory bytes.

| Coder | Text bytes | JSON bytes |
|---|---:|---:|
| zstd-22 without history | 907,751 | 726,847 |
| zstd-22 with all same-kind Git templates | 807,429 | **660,113** |
| XZ lc4 pb0 | 866,284 | 685,248 |
| PPMd7 order 24 without history | 803,767 | 939,594 |
| PPMd7 order 24 with all same-kind Git templates | 784,867 | 903,439 |
| PPMd7 order 52 without history | 742,444 | — |
| PPMd7 order 52 with final 1 MiB of Git text | **737,510** | — |

Live uses the zstd history for both groups, saving 100,322 text bytes and
66,734 JSON bytes. Archive uses the same JSON codec. For text it first
primes the PPMd encoder with the last MiB of the 61,115,708-byte Git
template stream and discards the bytes emitted during priming. At read
time the encoder regenerates that exact prefix. The decoder consumes it
and the stored suffix together, checks the primer and returns the residual.
The short primer saved 4,934 bytes at order 52. More context sometimes
hurt. At order 48 the text stream went from 744,611 without history to
739,674 with the last MiB and 825,528 with the entire history. The
fixed-memory model can reset midstream.

### Run the project-conditional profiles

The defaults are shown for clarity. Neither reference path is serialized.

```sh
export LLMTXT_GIT_REPO="$HOME/projects/cleocode"
export LLMTXT_GIT_MAP="$HOME/.cache/llmtxt-bench/corpus-v1-git-identical.tsv"
corpus="$HOME/.cache/llmtxt-bench/corpus-v1"
.venv/bin/python context_probe.py "$corpus"
for track in live-git archive-git; do
  .venv/bin/python measure.py "$track" "$corpus"
  cleo run --wait --class test -- .venv/bin/python ../../harness.py \
    --codec "./$track" --corpus "$corpus-small"
  cleo run --wait --class test -- .venv/bin/python ../../harness.py \
    --codec "./$track" --corpus "$corpus" --json "../../results/grammar-cm-$track.json"
done
```

## Self-contained corpus-v2

The public Markdown history has 14,611 objects totaling 766,496,795
bytes. The `versions` entry reads one file at a time, in path order and
then decreasing file size, breaking ties by SHA-256. If present, the
adjacent `corpus-v2.manifest.tsv` supplies the paths at pack time. The
decoder uses only the SQLite file. It needs neither Git nor the manifest.

Split on LF and keep the final fragment, including an empty fragment
after a trailing LF. There are 12,054,749 occurrences of 672,602 distinct
lines. Store each line once, in order of first appearance. Each run
starts with a variable-length integer. Its upper bits select the first
line ID (one-based), or zero for the next unseen line. The low bit
indicates a run of two or more consecutive IDs, in which case a second
integer gives the run length minus two. A zero run introduces that many
new lines. SQLite stores the line count and
a two-byte SHA prefix for each object. A window sum locates its ID range.
At load time the decoder rebuilds the vocabulary and an array of line
IDs, then joins only the requested ranges. The PPMd7 model uses 950 MiB
during coding. Neither pass retains the expanded corpus.

| Component | Uncompressed bytes | Stored bytes |
|---|---:|---:|
| Distinct lines, PPMd7 order 16 | 50,817,642 | 8,354,846 |
| ID runs, zstd-22 | 15,707,677 | 1,081,638 |
| Directory and SQLite | | 213,692 |
| **Total, no decoder assets** | | **9,650,176** |

The [in-memory profile](measurements/versions-v2.json) measured **79.43×**,
up from 77.07× (9,945,088 bytes) before grouping consecutive line IDs.
Packing took 31.25 s. Loading took 29.20 s, followed by 0.54 s to
materialize the objects one at a time. A resident random slice averaged
0.046 ms over 300 objects. The full model reload on each CLI invocation
makes this an Archive profile. These figures exclude file I/O at read
time and are pending harness verification.

| Stream experiment | Before bytes | After bytes |
|---|---:|---:|
| IDs at zstd-10, replace explicit first IDs with zero | 2,075,272 | 1,609,025 |
| IDs with zero, zstd-10 to zstd-22 | 1,609,025 | 1,377,408 |
| IDs at zstd-22, group consecutive IDs into runs | 1,377,408 | 1,081,638 |
| Vocabulary, zstd-22 to PPMd7 order 6 | 9,814,065 | 9,496,239 |
| Vocabulary, order 6 to 10 | 9,496,239 | 8,680,978 |
| Vocabulary, order 10 to 16 | 8,680,978 | 8,354,846 |
| Vocabulary, order 16 to 20 | 8,354,846 | 8,478,791 |
| Vocabulary, order 16 to 24 | 8,354,846 | 8,569,849 |
| Vocabulary, order 16 to 32 | 8,354,846 | 8,556,986 |

A simpler predecessor delta kept only the changed middle and two
lengths. At zstd-10, sorting by path alone cost 30,218,693 bytes for
changed middles and 49,404 for lengths. Sorting by decreasing size within
each path lowered that to 15,797,653 and 50,974 bytes. These are code
lengths, decoder not built for that alternative.

```sh
history_corpus="$HOME/.cache/llmtxt-bench/corpus-v2"
.venv/bin/python measure.py versions "$history_corpus"
cleo run --wait --class test -- .venv/bin/python ../../harness.py \
  --codec ./versions --corpus "$history_corpus" --json ../../results/grammar-cm-versions-v2.json
```
