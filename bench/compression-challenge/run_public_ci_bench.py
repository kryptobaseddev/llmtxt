#!/usr/bin/env python3
"""Public reproducible CI benchmark runner for LTXP v2 + IndexWeb/Atlas (T875 / T876).

Python 3 standard library only. Uses only public data (kryptobaseddev/cleo at pinned commit
91df3cd66bd5866ffc904d6a3838b40c77845f74) and deterministic seeded synthetic workloads.
"""
import argparse
import collections
import json
import os
import shutil
import subprocess
import sys


def run(cmd, env=None, cwd=None):
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, check=True, env=env, cwd=cwd)


def build_subsets(full_dir, manifest_tsv, multi_dir, changelog_dir):
    os.makedirs(multi_dir, exist_ok=True)
    os.makedirs(changelog_dir, exist_ok=True)
    by_path = collections.defaultdict(list)
    with open(manifest_tsv, "r", encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) == 4:
                sha, oid, sz, path = parts
                by_path[path].append((sha, oid, int(sz), path))

    multi_rows = []
    changelog_rows = []
    for path, rows in by_path.items():
        if path == "CHANGELOG.md":
            changelog_rows.extend(rows)
        elif len(rows) >= 5:
            multi_rows.extend(rows)

    def materialize(rows, dest):
        seen = set()
        raw = 0
        for sha, _oid, sz, _path in rows:
            if sha in seen:
                continue
            seen.add(sha)
            src = os.path.join(full_dir, sha)
            dst = os.path.join(dest, sha)
            if not os.path.exists(dst):
                os.link(src, dst)
            raw += sz
        return len(seen), raw

    m_cnt, m_raw = materialize(multi_rows, multi_dir)
    c_cnt, c_raw = materialize(changelog_rows, changelog_dir)
    print(f"multi-save subset: {m_cnt} objects, {m_raw} bytes", flush=True)
    print(f"CHANGELOG.md chain: {c_cnt} objects, {c_raw} bytes", flush=True)
    return (m_cnt, m_raw), (c_cnt, c_raw)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repo", required=True, help="Shallow-free clone of kryptobaseddev/cleo")
    ap.add_argument("--manifest-json", required=True)
    ap.add_argument("--ltxp-zstd", required=True)
    ap.add_argument("--ltxp-full", required=True)
    ap.add_argument("--pack-bench", required=True)
    ap.add_argument("--work-dir", required=True)
    ap.add_argument("--out-dir", required=True)
    args = ap.parse_args()

    os.makedirs(args.work_dir, exist_ok=True)
    os.makedirs(args.out_dir, exist_ok=True)

    bench_dir = os.path.dirname(os.path.abspath(__file__))
    freeze_py = os.path.join(bench_dir, "freeze_git_history.py")
    harness_py = os.path.join(bench_dir, "harness.py")

    manifest_cfg = json.load(open(args.manifest_json, "r", encoding="utf-8"))
    pinned = manifest_cfg["pinned_commit"]

    # Prune all refs so `git rev-list --objects --all` walks strictly <= pinned commit!
    refs_out = subprocess.check_output(
        ["git", "-C", args.repo, "for-each-ref", "--format=%(refname)"],
        text=True,
    )
    for ref in refs_out.splitlines():
        ref = ref.strip()
        if ref:
            subprocess.run(["git", "-C", args.repo, "update-ref", "-d", ref], check=True)
    run(["git", "-C", args.repo, "update-ref", "refs/heads/pinned", pinned])
    run(["git", "-C", args.repo, "symbolic-ref", "HEAD", "refs/heads/pinned"])

    full_dir = os.path.join(args.work_dir, "cleo-full")
    full_tsv = full_dir + ".manifest.tsv"
    run([sys.executable, freeze_py, args.repo, full_dir])

    full_names = sorted(os.listdir(full_dir))
    full_objects = len(full_names)
    full_bytes = sum(os.path.getsize(os.path.join(full_dir, n)) for n in full_names)
    print(f"FROZEN PUBLIC CORPUS: objects={full_objects} bytes={full_bytes}", flush=True)

    exp_obj = manifest_cfg.get("expected_objects")
    exp_bytes = manifest_cfg.get("expected_raw_bytes")
    corpus_meta = {
        "repo": manifest_cfg["repo"],
        "pinned_commit": pinned,
        "objects": full_objects,
        "raw_bytes": full_bytes,
    }
    json.dump(corpus_meta, open(os.path.join(args.out_dir, "corpus-frozen.json"), "w"), indent=2)

    if exp_obj is not None and exp_bytes is not None:
        if full_objects != exp_obj or full_bytes != exp_bytes:
            sys.exit(
                f"ERROR: frozen corpus mismatch! got ({full_objects} objects, {full_bytes} bytes), "
                f"expected ({exp_obj} objects, {exp_bytes} bytes) from {args.manifest_json}"
            )
    else:
        print("NOTE: manifest expected_objects/expected_raw_bytes is null (bootstrap measurement).", flush=True)

    multi_dir = os.path.join(args.work_dir, "cleo-multi-save")
    changelog_dir = os.path.join(args.work_dir, "cleo-changelog")
    build_subsets(full_dir, full_tsv, multi_dir, changelog_dir)

    runs = [
        ("cleo-full", "ltxp (zstd-only)", args.ltxp_zstd, full_dir, {"LTXP_CODEC": "zstd/1", "LTXP_ZSTD_LEVEL": "19", "LTXP_BLOCK_KB": "16384"}),
        ("cleo-full", "ltxp (pack-full xz/1)", args.ltxp_full, full_dir, {"LTXP_CODEC": "xz/1", "LTXP_XZ_LEVEL": "6", "LTXP_XZ_EXTREME": "0", "LTXP_BLOCK_KB": "16384"}),
        ("cleo-multi-save (>=5v, excl CHANGELOG)", "ltxp (zstd-only)", args.ltxp_zstd, multi_dir, {"LTXP_CODEC": "zstd/1", "LTXP_ZSTD_LEVEL": "19", "LTXP_BLOCK_KB": "16384"}),
        ("cleo-multi-save (>=5v, excl CHANGELOG)", "ltxp (pack-full xz/1)", args.ltxp_full, multi_dir, {"LTXP_CODEC": "xz/1", "LTXP_XZ_LEVEL": "6", "LTXP_XZ_EXTREME": "0", "LTXP_BLOCK_KB": "16384"}),
        ("cleo-changelog (CHANGELOG.md)", "ltxp (zstd-only)", args.ltxp_zstd, changelog_dir, {"LTXP_CODEC": "zstd/1", "LTXP_ZSTD_LEVEL": "19", "LTXP_BLOCK_KB": "16384"}),
        ("cleo-changelog (CHANGELOG.md)", "ltxp (pack-full xz/1)", args.ltxp_full, changelog_dir, {"LTXP_CODEC": "xz/1", "LTXP_XZ_LEVEL": "6", "LTXP_XZ_EXTREME": "0", "LTXP_BLOCK_KB": "16384"}),
    ]

    harness_results = []
    for idx, (corpus_label, codec_label, bin_path, cdir, extra_env) in enumerate(runs):
        out_json = os.path.join(args.out_dir, f"harness-{idx:02d}.json")
        env = os.environ.copy()
        env.update(extra_env)
        run([sys.executable, harness_py, "--codec", bin_path, "--corpus", cdir, "--json", out_json], env=env)
        rec = json.load(open(out_json, "r", encoding="utf-8"))
        rec["corpus_label"] = corpus_label
        rec["codec_label"] = codec_label
        json.dump(rec, open(out_json, "w", encoding="utf-8"), indent=2)
        harness_results.append(rec)

    synth_json = os.path.join(args.out_dir, "synthetic.json")
    run([args.pack_bench, "synthetic", "--out", synth_json])
    synth = json.load(open(synth_json, "r", encoding="utf-8"))

    atlas_json = os.path.join(args.out_dir, "atlas-public.json")
    run([args.pack_bench, "atlas", "--corpus", full_dir, "--manifest", full_tsv, "--out", atlas_json])
    atlas = json.load(open(atlas_json, "r", encoding="utf-8"))

    # Build one consolidated Markdown summary table
    lines = [
        "## LTXP v2 Public & Synthetic Benchmark Summary (T875 / T876)",
        "",
        f"Public corpus: `{manifest_cfg['repo']}` @ `{pinned}` (`{full_objects:,}` objects, `{full_bytes:,}` raw bytes).",
        "",
        "### 1. Public Corpus Harness Results (Standalone, Zero Git Dependency)",
        "",
        "| Corpus | Build | Objects | Raw Bytes | Store Bytes | Ratio | Pack (s) | Unpack (s) | Warm Read (ms) | Cold p50 (ms) | Search p50 (ms) | Search Wrong | Lossless |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for r in harness_results:
        lines.append(
            f"| {r['corpus_label']} | {r['codec_label']} | {r['objects']:,} | {r['raw_bytes']:,} | "
            f"{r['store_bytes']:,} | **{r['ratio']}x** | {r['pack_seconds']} | {r['unpack_seconds']} | "
            f"{r['warm_get_ms_avg']} | {r['cold_get_ms_p50']} | {r.get('search_ms_p50', '-')} | "
            f"{r.get('search_wrong', '-')} | {r['lossless']} |"
        )

    lines.extend([
        "",
        "### 2. Deterministic Synthetic Workloads (Standalone zstd-only `pack`)",
        "",
        "| Workload | Raw Bytes | zstd-3/obj Bytes (Ratio) | ltxp Pack Bytes (Ratio) | +IndexWeb Bytes | Append Cost | Latest Cold/Warm (ms) | Old Cold/Warm (ms) | Search (ms, exact) | Truncation / Recovery | Peak RSS (KiB) |",
        "|---|---:|---:|---:|---:|---:|---|---|---|---|---:|",
    ])
    for w in synth["workloads"]:
        append_s = (
            f"{w['append_bytes_per_save']} B/save"
            if "append_bytes_per_save" in w
            else f"{w['append_bytes_per_entry']} B/entry"
        )
        lines.append(
            f"| {w['workload']} | {w['raw_bytes']:,} | {w['zstd3_per_object_bytes']:,} ({w['zstd3_ratio']}x) | "
            f"{w['ltxp_pack_bytes']:,} (**{w['ltxp_ratio']}x**) | {w['ltxp_plus_index_web_bytes']:,} | "
            f"{append_s} | {w['cold_read_latest_ms']} ({w['cold_read_latest_blocks']} blk) / {w['warm_read_latest_ms']} | "
            f"{w['cold_read_old_ms']} ({w['cold_read_old_blocks']} blk) / {w['warm_read_old_ms']} | "
            f"{w['literal_search_ms']} ({w['search_exact']}) | {w['truncation_failed_cleanly']} / {w['loose_recovery_exact']} | "
            f"{w['peak_rss_kb']:,} |"
        )

    tb = atlas["index_table_bytes"]
    em = atlas["entry_map"]
    fl = atlas["full_listing"]
    j = atlas["journeys"]
    lines.extend([
        "",
        "### 3. Index Web Bytes & Agent Map Token Journeys (Public Corpus)",
        "",
        f"- **Index table bytes** (total `{tb['total']:,}` B): `documents`={tb['documents']:,} B, `versions`={tb['versions']:,} B, `composition`={tb['composition']:,} B, `blocks`={tb['blocks']:,} B, `refs`={tb['refs']:,} B, `identifiers`={tb['identifiers']:,} B, `ident_refs`={tb['ident_refs']:,} B, `search_index`={tb['search_index']:,} B.",
        f"- **Entry map**: `{em['tokens']:,}` tokens (~`{em['bytes_est']:,}` B) covering `{em['documents']:,}` docs / `{em['versions']:,}` versions (`{em['stop_reason']}`).",
        f"- **Full listing**: `{fl['tokens']:,}` tokens (~`{fl['bytes_est']:,}` B) for `{fl['items']:,}` in-force items (`{fl['stop_reason']}`).",
        "",
        "| Scripted Agent Journey | Atlas Tokens | Whole-Doc Tokens | Reduction | Notes |",
        "|---|---:|---:|---:|---|",
        f"| 1. Known ID (`lookup`) | {j['known_id']['atlas_tokens']:,} | {j['known_id']['whole_doc_tokens']:,} | {j['known_id']['whole_doc_tokens'] / max(1, j['known_id']['atlas_tokens']):.1f}x | `{j['known_id']['doc_id']}` ({j['known_id']['stop_reason']}) |",
        f"| 2. Find section by literal + read chunk | {j['find_section_by_literal']['atlas_tokens']:,} | {j['find_section_by_literal']['whole_docs_tokens']:,} | {j['find_section_by_literal']['whole_docs_tokens'] / max(1, j['find_section_by_literal']['atlas_tokens']):.1f}x | {j['find_section_by_literal']['hits']} hits |",
        f"| 3. What changed since version (`outline` + changed chunks) | {j['changed_since_version']['atlas_tokens']:,} | {j['changed_since_version']['whole_two_versions_tokens']:,} | {j['changed_since_version']['whole_two_versions_tokens'] / max(1, j['changed_since_version']['atlas_tokens']):.1f}x | `{j['changed_since_version']['doc_id']}` ({j['changed_since_version']['changed_chunks']}/{j['changed_since_version']['total_chunks']} chunks changed) |",
    ])

    summary_md = "\n".join(lines) + "\n"
    open(os.path.join(args.out_dir, "SUMMARY.md"), "w", encoding="utf-8").write(summary_md)
    print("\n" + summary_md, flush=True)
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as sf:
            sf.write(summary_md)


if __name__ == "__main__":
    main()
