# Lossless compression challenge

Goal: the smallest verified-lossless store for a real documentation corpus that can still be read at random, searched exactly, and kept in SQLite or Postgres. The bar is 100x.

**Status, 2026-12-28.** The bar is met in project-conditional mode: **105x**, verified, by two independent implementations, with no language model. Self-contained, the best verified result is **21.8x**.

## Corpora

| Corpus | Objects | Bytes | What it is |
|---|---:|---:|---|
| corpus-v1 | 5,111 | 186,999,555 | A frozen CLEO Docs blob store: Markdown (2,880 objects, 109.9 MB), Markdown with frontmatter (1,478, 6.6 MB), JSON (232, 67.7 MB), HTML and other text. Private working data: it lives at `~/.cache/llmtxt-bench/corpus-v1` and is never committed, uploaded or quoted. Built by `freeze_corpus.py`. |
| corpus-v2 | 14,611 | 766,496,795 | Every version of every Markdown file in the history of the public repository kryptobaseddev/cleo. Version-dense: one changelog accounts for 879 versions and 533 MB. Public and reproducible with `freeze_git_history.py`. |

## Scoring

`harness.py` packs the corpus with a codec, unpacks the whole store, and checks every object against its SHA-256. Ratio is corpus bytes divided by store bytes plus every declared asset (anything the decoder needs that is not source code or a public package).

Two modes, always labelled:

- **Self-contained.** The store needs nothing else.
- **Project-conditional.** The decoder is also given a declared external reference that the project keeps anyway, here a git repository, read-only. An object that is byte-identical to a git blob is stored as a pinned reference and restored from git, with its SHA-256 checked on every read. The reference is not counted in store bytes. For each project-conditional result the lead also unpacked the store inside a sandbox with the corpus and every helper file unreadable, to prove the decoder uses only the store and the repository.

## Scoreboard (re-run by the lead with the unmodified harness)

| Entry | Mode | Corpus | Store bytes | Ratio | Warm read | Search | Store |
|---|---|---|---:|---:|---:|---|---|
| self-index (Rust) | project-conditional | v1 | 1,773,568 | **105.44x** | 0.9 ms | exact | SQLite |
| grammar-cm live-git (Python) | project-conditional | v1 | 1,767,424 | **105.80x** | 12.9 ms | exact | SQLite |
| grammar-cm archive | self-contained | v1 | 8,568,832 | 21.82x | 1.1 s | exact | SQLite |
| grammar-cm live | self-contained | v1 | 9,582,592 | 19.51x | 2.7 ms | exact | SQLite |
| self-index | self-contained | v1 | 9,764,864 | 19.15x | 1.4 ms | exact | SQLite, includes a 530 KB corpus map |
| self-index | self-contained | v2 | 12,488,704 | 61.38x | 2.6 ms | exact | SQLite |
| identity | self-contained | v1 | 186,999,555 | 1.0x | 0.8 ms | exact | directory |

Harness output for each row is in `results/verified/`.

Reported by the entries and not yet re-run by the lead: self-index without a git search index 110.54x; grammar-cm archive-git 110.28x; self-index on corpus-v2 with a 64 MiB window 72.93x; grammar-cm on corpus-v2 79.43x; json-columnar 16.10x overall.

For comparison, measured outside the harness: zstd-3 per object 3.3x; git gc --aggressive 4.8x; xz -9e over the whole corpus 18.7x with no random access.

## What was learned

1. **Most of the store was already in git.** 4,242 of the 5,111 objects (83%, 68.2 MB) are byte-identical to blobs in the documented repository's history; 2,474 match a file at the head of the default branch. Storing them as pinned references is most of the 105x. The remaining 869 objects (118.8 MB, mostly snapshots and bundles) borrow repeated chunks from the git objects and pack to about 1.3 MB.
2. **Opaque containers hide redundancy.** 1.04 MB of the corpus is four ZIP archives embedded as base64 in JSON, which no coder shrinks as stored. Every DEFLATE member re-creates bit for bit with stock zlib, so an archive can be stored as its members plus a recipe and rebuilt exactly. That alone saved 735 KB self-contained.
3. **Random identifiers are a floor.** About 9,100 distinct SHA-256 digests, 1,260 forty-character hex ids and 3,060 UUIDs cost their entropy in any coder: 366 KB as fixed-width binary dictionaries. They shrink only when the decoder can look them up or recompute them.
4. **New text is the self-contained limit.** After removing everything seen before, 33.5 MB of the 119.3 MB of text is new, and it sits in whole new documents, not small edits. The best classical coder (PPMd) stores all text in 7.0 MB. An arithmetic coder driven by a 0.6B language model would need about 4.7 MB (1.12 bits per byte; code length measured by teacher-forced scoring, decoder not built), at about 170 tokens per second to decode. Code blocks and paths cost under 0.5 bits per byte; ordinary prose costs 1.23 and carries 55% of the bits.
5. **Structural JSON coding did not beat long-window compression** on snapshot documents: schemas, columns and record deduplication recover what xz already finds.
6. **Classic compressed self-indexes do not fit.** The corpus has 13.2 million BWT runs, so an FM-index or r-index costs 9.7 MB for counting alone. A hybrid bit-plane index of 786 KB answers exact literal search in 43 ms, faster than ripgrep on the raw files (68 ms) and 493 times smaller than SQLite FTS5 with trigrams (387.7 MB). In project-conditional mode an 82 KB index covers the git-held documents.
7. **Ratio follows version density.** The same self-contained codec scores 19x on corpus-v1 and 61x on corpus-v2.

No lossless codec beats the entropy of what is new to its decoder. Every result above the classical 22x came from giving the decoder something it already had.

## Codec contract

One executable; see the docstring in `harness.py` for `pack`, `unpack`, `getmany`, `get` and the optional `search`. `identity_codec.py` is the reference entry.

    python3 harness.py --codec ./identity_codec.py --corpus ~/.cache/llmtxt-bench/corpus-v1-small

Rules: lossless or nothing; count every asset; no network at decode time; no corpus bytes in source, commits or reports; label any number computed without a working decoder as a code length.

## Entries

| Directory | Author | Line of attack |
|---|---|---|
| `entries/grammar-cm` | Codex | Classical maximum: archive unwrapping, typed identifier columns, object references, PPMd and xz, SQLite layout, git references |
| `entries/self-index` | Antigravity | Rust codec with chunk graph, word transform, identifier dictionary, search indexes, corpus map, project-conditional mode |
| `entries/json-columnar` | Kimi | Byte-exact structural JSON |
