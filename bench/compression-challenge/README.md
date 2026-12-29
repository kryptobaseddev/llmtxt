# Lossless compression challenge

Goal: the smallest verified-lossless store for a real documentation corpus that can still be read at random, searched, and kept in SQLite or Postgres. The stretch target is 100x. This file states what is known, the rules, and the scoreboard. Nothing here is a claim until the harness has measured it.

## The corpus

`corpus-v1`: 5,111 text objects, 186,999,555 bytes, frozen from a live CLEO Docs blob store with `freeze_corpus.py`. It lives at `~/.cache/llmtxt-bench/corpus-v1` (and `corpus-v1-small`, every 20th object, 15 MB, for quick runs). It is private working data: never commit, upload or quote it.

| Kind | Objects | Bytes |
|---|---:|---:|
| Markdown | 2,880 | 109.9 MB |
| Markdown with frontmatter | 1,478 | 6.6 MB |
| JSON | 232 | 67.7 MB |
| HTML | 81 | 1.1 MB |
| Other text | 440 | 1.6 MB |

Median object 5.8 KB, 90th percentile 53 KB, largest 4.1 MB. Distinct lines are 95.6 MB of the 187 MB. About 4,250 objects have a close relative (an earlier version or a sibling). There are 2.9 MB of 40 to 64 character hex strings (6,515 distinct, many naming other objects in this corpus), 1.3 MB of UUIDs and 0.3 MB of ISO timestamps.

## Known results (lead's prototype, Apple M5 Pro)

| Method | Bytes | Ratio | Random read |
|---|---:|---:|---|
| zstd-3 per object | 57.5 MB | 3.3x | instant |
| git gc --aggressive | 38.6 MB | 4.8x | fast |
| Similarity deltas, depth 32, zstd-19 | 26.4 MB | 7.1x | 0.15 ms p50 |
| Solid 4 MiB blocks by title, zstd-19 | 14.9 MB | 12.6x | 1.2 ms p50 |
| Solid 16 MiB blocks | 11.9 MB | 15.6x | 6.0 ms p50 |
| zstd --ultra -22 --long=31, whole corpus | 10.2 MB | 18.4x | none |
| xz -9e, whole corpus | 10.0 MB | 18.7x | none |

## What the mathematics allows

No lossless codec can shrink every input (pigeonhole), and none can beat the entropy of its source. New English or Markdown prose carries roughly 0.7 to 1.3 bits per character under the best known models, so text that is truly new compresses about 6x to 11x and no further. Every gain beyond that must come from one of:

1. **Redundancy across objects**: versions, copies, shared sections, boilerplate. Cost should scale with what is new, not with what is stored.
2. **Structure**: JSON keys, field order, numbers, timestamps and identifiers coded by type instead of as characters.
3. **Derivable bytes**: a hex string that is the SHA-256 of another stored object, a rendered page that is a pure function of its source, an export that is a concatenation. Store the recipe and verify the result by hash.
4. **A better predictor**: context mixing, PPM, or a language model driving an arithmetic coder. This trades speed for ratio and the model counts as an asset.

100x on this corpus means 1.87 MB, about 366 bytes per object. Whether that is reachable is exactly what this challenge measures. An honest negative result with the reason is a valid entry.

## Lines of attack

- **Grammar and repetition-aware coding**: RePair or Sequitur over lines or tokens gives a straight-line program whose size tracks the repetition, with random access and pattern matching on the grammar itself. Related: Lempel-Ziv 77 factorisation with a block tree, relative Lempel-Ziv against a reference.
- **Compressed self-indexes**: FM-index, r-index and other run-length BWT indexes, where the index is the text and substring search needs no decompression. On repetitive collections their size follows the number of BWT runs.
- **Typed transforms before entropy coding**: columnar JSON, key dictionaries, delta-coded timestamps, binary identifiers, back-references for hashes that name stored objects.
- **Ordering and clustering**: which objects share a block and in what order (MinHash clusters, version chains, travelling-salesman order over similarity).
- **Predictive coding**: order-N context mixing, PPMd, or a small local language model with arithmetic coding. Report decode speed truthfully.
- **Derivation store**: detect and prove objects that are functions of other objects.
- **SQL layout**: blocks, objects, sections and links as tables so the same bytes serve SQLite, Postgres and FTS.

## Rules

1. Lossless or nothing. `harness.py` unpacks the whole store and checks every object against its SHA-256.
2. Score is corpus bytes divided by store bytes plus every declared asset (dictionaries, weights, tables the decoder needs). Report the ratio without assets as well when a shared model could be amortised over many corpora, and label it.
3. Tracks. **Live**: warm random read average at most 50 ms. **Archive**: no read limit. **Search**: the optional `search` subcommand must return exactly the right objects; index bytes count.
4. No network at decode time. No corpus bytes in source code or undeclared files.
5. Run on `corpus-v1-small` while developing, then on `corpus-v1` for the result. Commit the JSON result as `results/<entry>.json` and add a row below.

## Codec contract

One executable; see the docstring in `harness.py` for `pack`, `unpack`, `getmany`, `get`, `search`. `identity_codec.py` is the reference entry (ratio 1.0).

    python3 harness.py --codec ./identity_codec.py --corpus ~/.cache/llmtxt-bench/corpus-v1-small

## Scoreboard

| Entry | Track | Ratio | With assets | Warm read | Search | Verified by lead |
|---|---|---:|---:|---|---|---|
| identity | live | 1.0x | 1.0x | 0.8 ms | exact | yes |
| self-index | live | 19.15x | 19.15x | 1.4 ms | exact | pending |
| self-index (project-conditional, git ref) | live | 105.44x | 105.44x (+git repo) | 0.8 ms | exact (all 5,111) | pending |
