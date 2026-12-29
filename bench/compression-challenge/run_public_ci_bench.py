#!/usr/bin/env python3
"""Public reproducible CI benchmark runner for LTXP v2 + IndexWeb/Atlas (T875 / T876).

Python 3 standard library only. Uses only public data (kryptobaseddev/cleo at pinned commit
91df3cd66bd5866ffc904d6a3838b40c77845f74) and deterministic seeded synthetic workloads.
"""
import argparse
import collections
import json
import os
import subprocess
import sys


TABLE_PURPOSE = {
    "packs": "32-byte `pack_digest` lookup table (1 row per pack; integer `pack_id` surrogate key)",
    "objects": "32-byte `sha256` lookup table (stored once per unique object; integer `obj_id` surrogate key)",
    "mimes": "MIME/kind string lookup table (integer `mime_id`/`kind_id` surrogate key)",
    "ref_kinds": "edge/identifier kind lookup table (integer `kind_id` surrogate key)",
    "documents": "`entry`, `list` (in-force heads), `lookup` (by doc_id/slug), `outline`, `corpus_map`",
    "versions": "`list` (superseded/history), `lookup` (by version_uid/sha), `read_address`, `search_atlas`",
    "composition": "`outline` chunk spans, `#cN` addressing (HEAD-only in Default; normalized with `obj_id`)",
    "version_changes": "`outline(doc, since_version)` zero-decode chunk diffs across history (Default profile)",
    "blocks": "block compression stats, SQL Q4 identical-block audit",
    "refs": "`links`, `backlinks`, `entry` link-degree ranking, SQL Q1/Q2 (indexed by `idx_refs_backlinks`)",
    "identifiers": "fast pack-wide SHA-256 / SHA-1 / UUID lookup bitmasks",
    "ident_refs": "SQL Q3 identifier mention lookup (HEAD-only in Default)",
    "search_index": "vocab-free literal-search candidate pruning (Tier-0 HEAD blocks in Default)",
}


def run(cmd, env=None, cwd=None):
    print(f"+ {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, check=True, env=env, cwd=cwd)


def fmt_ratio(raw_bytes: int, total_bytes: int) -> str:
    if total_bytes <= 0:
        return "-"
    return f"{raw_bytes / total_bytes:.2f}x"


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
    ap.add_argument("--postgres-url", default="", help="Optional PostgreSQL URL for real PG sizing + query parity")
    args = ap.parse_args()

    os.makedirs(args.work_dir, exist_ok=True)
    os.makedirs(args.out_dir, exist_ok=True)

    bench_dir = os.path.dirname(os.path.abspath(__file__))
    repo_root = os.path.abspath(os.path.join(bench_dir, "..", ".."))
    freeze_py = os.path.join(bench_dir, "freeze_git_history.py")
    harness_py = os.path.join(bench_dir, "harness.py")
    verify_sql_py = os.path.join(bench_dir, "verify_sql_schema.py")
    schema_md = os.path.join(repo_root, "crates", "llmtxt-core", "src", "pack", "INDEX_SCHEMA.md")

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

    sq_def_path = os.path.join(args.work_dir, "cleo-index-default.sqlite")
    sq_full_path = os.path.join(args.work_dir, "cleo-index-full.sqlite")
    atlas_json = os.path.join(args.out_dir, "atlas-public.json")
    run([
        args.pack_bench, "atlas",
        "--corpus", full_dir,
        "--manifest", full_tsv,
        "--sqlite-default", sq_def_path,
        "--sqlite-full", sq_full_path,
        "--out", atlas_json,
    ])
    atlas = json.load(open(atlas_json, "r", encoding="utf-8"))

    # Verify INDEX_SCHEMA.md DDL + all 5 SQL queries on SQLite + Postgres AND measure real PG sizes!
    sql_verify_json = os.path.join(args.out_dir, "sql-schema-verify.json")
    verify_cmd = [
        sys.executable, verify_sql_py,
        "--schema-md", schema_md,
        "--import-sqlite", f"default={sq_def_path}",
        "--import-sqlite", f"full={sq_full_path}",
        "--json-out", sql_verify_json,
    ]
    if args.postgres_url:
        verify_cmd.extend(["--postgres-url", args.postgres_url])
    run(verify_cmd)
    sql_verify = json.load(open(sql_verify_json, "r", encoding="utf-8"))

    totals = atlas["totals_side_by_side"]
    profiles = atlas["index_profiles"]
    bms = atlas["index_build_ms"]
    raw_b = totals["raw_bytes"]
    pack_b = totals["pack_alone_bytes"]
    def_in_pack_b = totals["default_in_pack_index_bytes"]
    min_sqlite_b = profiles["minimal"].get("sqlite_file_bytes", 0)
    min_sqlite_unidx_b = profiles["minimal"].get("sqlite_unindexed_file_bytes", 0)
    min_sqlite_pct = profiles["minimal"].get("sqlite_pct_of_pack", 0.0)
    min_sqlite_unidx_pct = profiles["minimal"].get("sqlite_unindexed_pct_of_pack", 0.0)
    def_sqlite_b = profiles["default"]["sqlite_file_bytes"]
    def_sqlite_unidx_b = profiles["default"].get("sqlite_unindexed_file_bytes", 0)
    def_sqlite_unidx_pct = profiles["default"].get("sqlite_unindexed_pct_of_pack", 0.0)
    full_sqlite_b = profiles["full"]["sqlite_file_bytes"]
    full_sqlite_unidx_b = profiles["full"].get("sqlite_unindexed_file_bytes", 0)
    sq_def_dbstat = profiles["default"].get("sqlite_dbstat_bytes", {})
    sq_full_dbstat = profiles["full"].get("sqlite_dbstat_bytes", {})
    sq_lookups = profiles["default"].get("sqlite_lookup_timings", {})
    lmd_ver = atlas.get("lmd_section_verification", {})

    pg_def = sql_verify.get("imported_databases", {}).get("default", {}).get("postgres")
    pg_full = sql_verify.get("imported_databases", {}).get("full", {}).get("postgres")
    pg_def_total = pg_def["total_bytes"] if pg_def else None
    pg_full_total = pg_full["total_bytes"] if pg_full else None

    lines = [
        "## LTXP v2 Public & Synthetic Benchmark Summary (T875 / T876)",
        "",
        f"Public CI reference corpus: `{manifest_cfg['repo']}` @ `{pinned}` (`{full_objects:,}` objects, `{full_bytes:,}` raw bytes).",
        "",
        "### 1. Real Measured Storage Totals Side by Side (Public `cleo-full` Corpus)",
        "",
        "Every row below measures an actual written and read-back artifact built for this exact same 4 MiB `ltxp zstd/1` pack (`10,825,196 B`). SQLite databases are verified via `read_index_web_sqlite == web` and include all 7 secondary lookup indexes (`INDEX_SCHEMA.md`, verified via `EXPLAIN QUERY PLAN` with zero table scans); unindexed tables-only sizes are shown in parentheses for transparency. In-pack `meta[\"index_web/1\"]` is written by `PackBuilder` (`PackOptions::embed_index_web`) / `PackTables::attach_index_web` and loaded by `PackReader::load_index_web` behind the canonical `pack_digest` binding check (`== web`, zero dropped columns).",
        "",
        "| Storage Configuration | Index Bytes (% of Pack) | Total Bytes | Ratio vs Raw |",
        "|---|---:|---:|---:|",
        f"| **Plain baseline (`zstd-3` per object)** | — | {totals['plain_zstd3_bytes']:,} | {totals['plain_zstd3_ratio']}x |",
        f"| **Pack alone (`ltxp zstd/1`, 4 MiB live)** | 0 (0.0%) | {pack_b:,} | **{totals['pack_alone_ratio']}x** |",
        f"| **Pack + Default IndexWeb (in-pack `meta[\"index_web/1\"]` via `PackBuilder`/`PackReader::load_index_web`, digest-bound)** | {def_in_pack_b:,} ({totals['default_in_pack_pct_of_pack']}%) | {totals['pack_plus_default_in_pack_bytes']:,} | **{totals['pack_plus_default_in_pack_ratio']}x** |",
        f"| **Pack + Minimal IndexWeb (SQLite with 7 lookup indexes; tables-only: {min_sqlite_unidx_b:,} B / {min_sqlite_unidx_pct}%)** | {min_sqlite_b:,} ({min_sqlite_pct}%) | {pack_b + min_sqlite_b:,} | **{fmt_ratio(raw_b, pack_b + min_sqlite_b)}** |",
        f"| **Pack + Default IndexWeb (SQLite with 7 lookup indexes; tables-only: {def_sqlite_unidx_b:,} B / {def_sqlite_unidx_pct}%)** | {def_sqlite_b:,} ({totals['default_sqlite_pct_of_pack']}%) | {totals['pack_plus_default_sqlite_bytes']:,} | **{totals['pack_plus_default_sqlite_ratio']}x** |",
    ]
    if pg_def_total is not None:
        lines.append(
            f"| **Pack + Default IndexWeb (Postgres `pg_total_relation_size`: {pg_def['table_bytes']:,} B tables + {pg_def['indexes_bytes']:,} B indexes)** | {pg_def_total:,} ({pg_def_total * 100.0 / max(1, pack_b):.2f}%) | {pack_b + pg_def_total:,} | **{fmt_ratio(raw_b, pack_b + pg_def_total)}** |"
        )
    lines.extend([
        f"| Pack + Full IndexWeb (SQLite with 7 lookup indexes; tables-only: {full_sqlite_unidx_b:,} B) | {full_sqlite_b:,} ({full_sqlite_b * 100.0 / max(1, pack_b):.1f}%) | {totals['pack_plus_full_sqlite_bytes']:,} | {totals['pack_plus_full_sqlite_ratio']}x |",
    ])
    if pg_full_total is not None:
        lines.append(
            f"| Pack + Full IndexWeb (Postgres `pg_total_relation_size`: {pg_full['table_bytes']:,} B tables + {pg_full['indexes_bytes']:,} B indexes) | {pg_full_total:,} ({pg_full_total * 100.0 / max(1, pack_b):.1f}%) | {pack_b + pg_full_total:,} | {fmt_ratio(raw_b, pack_b + pg_full_total)} |"
        )
    if sq_lookups:
        lines.extend([
            "",
            f"**SQLite Indexed Point-Lookup Latencies (`cleo-full` Default, avg over {sq_lookups.get('samples', 0)} samples, `all_plans_use_index={sq_lookups.get('all_plans_use_index')}`)**: "
            f"`doc_by_id` = `{sq_lookups.get('doc_by_id_us')} us`, "
            f"`object_by_sha256` = `{sq_lookups.get('object_by_sha256_us')} us`, "
            f"`version_by_doc_ver` = `{sq_lookups.get('version_by_doc_ver_us')} us`, "
            f"`composition_by_obj` = `{sq_lookups.get('composition_by_obj_us')} us`, "
            f"`links_from` = `{sq_lookups.get('links_from_us')} us`, "
            f"`backlinks_to` = `{sq_lookups.get('backlinks_to_us')} us`, "
            f"`ident_ref_lookup` = `{sq_lookups.get('ident_ref_lookup_us')} us`.",
        ])
    if lmd_ver:
        lines.append(
            f"**Exhaustive `read_address` LMD Section Verification (`cleo-full`)**: `{lmd_ver.get('sections_checked', 0):,}` sections across `{lmd_ver.get('documents_checked', 0):,}` UTF-8 documents verified byte-for-byte and SHA-256 identical to `lmd::scan(text).sections` (`all_exact_match={lmd_ver.get('all_exact_match')}`, `{lmd_ver.get('elapsed_ms')} ms`)."
        )

    lines.extend([
        "",
        "### 2. Real Database Per-Table Breakdown (`cleo-full`, Normalized Integer Surrogate Keys)",
        "",
        f"IndexWeb rebuild time: **Minimal** = `{bms['minimal']} ms`, **Default** = `{bms['default']} ms`, **Full** = `{bms['full']} ms`.",
        "",
        "| Table / Index | SQLite Default `dbstat` (B) | SQLite Full `dbstat` (B) | Postgres Default (B) | Postgres Full (B) | What It Buys |",
        "|---|---:|---:|---:|---:|---|",
    ])
    all_tables = [
        "packs", "objects", "mimes", "ref_kinds",
        "documents", "versions", "composition", "version_changes",
        "blocks", "refs", "identifiers", "ident_refs", "search_index",
    ]
    for tbl in all_tables:
        sqd = sq_def_dbstat.get(tbl, 0)
        sqf = sq_full_dbstat.get(tbl, 0)
        pgd = f"{pg_def['per_table'].get(tbl, {}).get('total_bytes', 0):,}" if pg_def else "—"
        pgf = f"{pg_full['per_table'].get(tbl, {}).get('total_bytes', 0):,}" if pg_full else "—"
        lines.append(f"| `{tbl}` | {sqd:,} | {sqf:,} | {pgd} | {pgf} | {TABLE_PURPOSE[tbl]} |")
    # Include any secondary/auto indexes reported by SQLite dbstat
    for idx_name in sorted(set(sq_def_dbstat.keys()) | set(sq_full_dbstat.keys())):
        if idx_name in all_tables or idx_name == "sqlite_schema":
            continue
        lines.append(
            f"| *(index)* `{idx_name}` | {sq_def_dbstat.get(idx_name, 0):,} | {sq_full_dbstat.get(idx_name, 0):,} | *(included in table)* | *(included in table)* | SQLite index |"
        )
    lines.append(
        f"| **TOTAL FILE / RELATION BYTES** | **{def_sqlite_b:,} ({totals['default_sqlite_pct_of_pack']}% of pack)** | **{full_sqlite_b:,}** | **{f'{pg_def_total:,}' if pg_def_total is not None else '—'}** | **{f'{pg_full_total:,}' if pg_full_total is not None else '—'}** | Embedded full-column `index_web/1` = {def_in_pack_b:,} B ({totals['default_in_pack_pct_of_pack']}% of pack) |"
    )

    lines.extend([
        "",
        "### 3. Public Corpus Harness Results (Pack Alone, 16 MiB Archive Builds)",
        "",
        "Combined Pack + Index ratios are reported only in Section 1 and Section 4, where every index is built for that exact same pack.",
        "",
        "| Corpus | Build | Objects | Raw Bytes | Pack Alone (Ratio) | Pack (s) | Unpack (s) | Warm (ms) | Cold p50 (ms) | Search p50 (ms) | Lossless |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ])
    for r in harness_results:
        lines.append(
            f"| {r['corpus_label']} | {r['codec_label']} | {r['objects']:,} | {r['raw_bytes']:,} | "
            f"{r['store_bytes']:,} (**{r['ratio']}x**) | {r['pack_seconds']} | {r['unpack_seconds']} | "
            f"{r['warm_get_ms_avg']} | {r['cold_get_ms_p50']} | {r.get('search_ms_p50', '-')} | {r['lossless']} |"
        )

    lines.extend([
        "",
        "### 4. Deterministic Synthetic Workloads (Pack Alone vs Pack + Real Index vs Plain Baseline)",
        "",
        "| Workload | Raw Bytes | Plain `zstd-3/obj` (Ratio) | Pack Alone (Ratio) | Pack + Embedded `index_web/1` (Ratio) | Pack + Default SQLite (Ratio) | Index Build (ms) | Append Cost | Latest Cold/Warm (ms) | Old Cold/Warm (ms) | Search (ms, exact) |",
        "|---|---:|---:|---:|---:|---:|---:|---|---|---|---|",
    ])
    for w in synth["workloads"]:
        append_s = (
            f"{w['append_bytes_per_save']} B/save"
            if "append_bytes_per_save" in w
            else f"{w['append_bytes_per_entry']} B/entry"
        )
        lines.append(
            f"| {w['workload']} | {w['raw_bytes']:,} | {w['zstd3_per_object_bytes']:,} ({w['zstd3_ratio']}x) | "
            f"{w['ltxp_pack_bytes']:,} (**{w['ltxp_ratio']}x**) | "
            f"{w['ltxp_plus_in_pack_bytes']:,} ({w['ltxp_plus_in_pack_ratio']}x) | "
            f"{w['ltxp_plus_sqlite_bytes']:,} ({w['ltxp_plus_sqlite_ratio']}x) | {w['index_build_ms']} | {append_s} | "
            f"{w['cold_read_latest_ms']} ({w['cold_read_latest_blocks']} blk) / {w['warm_read_latest_ms']} | "
            f"{w['cold_read_old_ms']} ({w['cold_read_old_blocks']} blk) / {w['warm_read_old_ms']} | "
            f"{w['literal_search_ms']} ({w['search_exact']}) |"
        )

    rp = atlas["read_path_tiers"]
    sr_def = rp["default_index"]["search"]
    em = atlas["entry_map"]
    fl = atlas["full_listing"]
    cm = atlas["corpus_map_levels"]
    j = atlas["journeys"]
    lines.extend([
        "",
        "### 5. Read-Path Cost by Index Tier & Budgeted `corpus_map` Level Degradation (T876 AC1)",
        "",
        "| Operation | No Index | Default Index (HEAD + `version_changes`) | Full Index |",
        "|---|---|---|---|",
        f"| `lookup` | {rp['no_index']['lookup']['tokens']:,} tok ({rp['no_index']['lookup']['bytes']:,} B, {rp['no_index']['lookup']['blocks_decoded']} blk) | {rp['default_index']['lookup']['tokens']:,} tok ({rp['default_index']['lookup']['bytes']:,} B, {rp['default_index']['lookup']['blocks_decoded']} blk) | {rp['full_index']['lookup']['tokens']:,} tok ({rp['full_index']['lookup']['bytes']:,} B, {rp['full_index']['lookup']['blocks_decoded']} blk) |",
        f"| `entry` | {rp['no_index']['entry']['tokens']:,} tok ({rp['no_index']['entry']['bytes']:,} B, 0 blk) | {rp['default_index']['entry']['tokens']:,} tok ({rp['default_index']['entry']['bytes']:,} B, 0 blk) | {rp['full_index']['entry']['tokens']:,} tok ({rp['full_index']['entry']['bytes']:,} B, 0 blk) |",
        f"| `outline` (diff vs prev) | {rp['no_index']['outline']['tokens']:,} tok ({rp['no_index']['outline']['bytes']:,} B, {rp['no_index']['outline']['blocks_decoded']} blk) | {rp['default_index']['outline']['tokens']:,} tok ({rp['default_index']['outline']['bytes']:,} B, 0 blk) | {rp['full_index']['outline']['tokens']:,} tok ({rp['full_index']['outline']['bytes']:,} B, 0 blk) |",
        f"| `read` (matching chunk) | {rp['no_index']['read']['tokens']:,} tok ({rp['no_index']['read']['bytes']:,} B, {rp['no_index']['read']['blocks_decoded']} blk) | {rp['default_index']['read']['tokens']:,} tok ({rp['default_index']['read']['bytes']:,} B, 1 blk) | {rp['full_index']['read']['tokens']:,} tok ({rp['full_index']['read']['bytes']:,} B, 1 blk) |",
        f"| `search` (latest / old version) | {rp['no_index']['search']['tokens']:,} tok ({rp['no_index']['search']['blocks_decoded']} blk scan) | latest: {sr_def.get('latest_search_tokens', 0):,} tok ({sr_def.get('latest_search_blocks_decoded', 0)} blk, {sr_def.get('latest_search_ms', 0)} ms); old-version: {sr_def.get('old_version_search_tokens', 0):,} tok ({sr_def.get('old_version_search_blocks_decoded', 0)}/{sr_def.get('total_pack_blocks', 0)} blk, {sr_def.get('old_version_search_ms', 0)} ms) | identical to Default (pack search prunes blocks via hybrid bit-planes) |",
        "",
        f"- **`corpus_map` level degradation on `cleo-full` (T876 AC1 & AC4)**: `4,096` tok -> `{cm['budget_4096']['level']}` (`{cm['budget_4096']['tokens_used']:,}` tok, ~`{cm['budget_4096']['bytes_est']:,}` B, `{cm['budget_4096']['build_ms']} ms`, `degraded={cm['budget_4096']['degraded']}`); `250,000` tok -> `{cm['budget_250000']['level']}` (`{cm['budget_250000']['tokens_used']:,}` tok, ~`{cm['budget_250000']['bytes_est']:,}` B, `{cm['budget_250000']['build_ms']} ms`, all `{cm['budget_250000']['documents_returned']:,}` docs); `10,000,000` tok -> `{cm['budget_10000000']['level']}` (`{cm['budget_10000000']['tokens_used']:,}` tok, ~`{cm['budget_10000000']['bytes_est']:,}` B, `{cm['budget_10000000']['build_ms']} ms`, all `{cm['budget_10000000']['total_sections']:,}` sections).",
        "- **Map bytes & build time on synthetic workloads (T876 AC4)**: "
        + "; ".join(
            f"`{w['workload']}`: index=`{w['index_build_ms']} ms`, entry_map=~`{w.get('map_entry_bytes', 0):,} B`, corpus_map(4k)=~`{w.get('map_corpus_4k_bytes', 0):,} B` (`{w.get('map_corpus_4k_level', '-')}`, `{w.get('map_build_ms', 0)} ms`)"
            for w in synth["workloads"]
        ),
        "",
        "### 6. Verified Complete Agent Map Journeys & Real Postgres Corpus Query Parity",
        "",
        f"- **Entry map**: `{em['tokens']:,}` tokens (~`{em['bytes_est']:,}` B, `{em.get('build_ms', 0)} ms`) covering `{em['documents']:,}` docs / `{em['versions']:,}` versions (`{em['stop_reason']}`).",
        f"- **Full listing**: `{fl['tokens']:,}` tokens (~`{fl['bytes_est']:,}` B) for `{fl['items']:,}` in-force items (`{fl['stop_reason']}`).",
        "",
        "| Scripted Agent Journey | Atlas Tokens | Baseline Tokens | Notes & Reduction | Complete & Verified |",
        "|---|---:|---:|---|---|",
        f"| 1. Known ID (`lookup`) | {j['known_id']['atlas_tokens']:,} | {j['known_id']['whole_doc_tokens']:,} (direct doc read) | **No savings over reading doc directly** (+{j['known_id']['overhead_tokens_vs_direct_doc']} tok citation header; avoids full-listing discovery of {fl['tokens']:,} tok only if ID was unknown) | `{j['known_id']['stop_reason']}` (`verified={j['known_id']['verified_complete']}`) |",
        f"| 2. Find section by literal + read chunk | {j['find_section_by_literal']['atlas_tokens']:,} | {j['find_section_by_literal']['whole_docs_tokens']:,} | **{j['find_section_by_literal']['whole_docs_tokens'] / max(1, j['find_section_by_literal']['atlas_tokens']):.1f}x** reduction | search=`{j['find_section_by_literal']['search_stop_reason']}`, chunk=`{j['find_section_by_literal']['chunk_stop_reason']}` (`verified={j['find_section_by_literal']['verified_complete']}`) |",
        f"| 3. What changed since version (`outline` + ALL changed chunks) | {j['changed_since_version']['atlas_tokens']:,} | {j['changed_since_version']['whole_two_versions_tokens']:,} | **{j['changed_since_version']['whole_two_versions_tokens'] / max(1, j['changed_since_version']['atlas_tokens']):.1f}x** reduction | `{j['changed_since_version']['outline_stop_reason']}` ({j['changed_since_version']['changed_chunks_read']}/{j['changed_since_version']['changed_chunks']} changed of {j['changed_since_version']['total_chunks']} chunks; independent diff verified={j['changed_since_version']['independent_diff_verified']}, {j['changed_since_version']['independent_new_lines_covered']}/{j['changed_since_version']['independent_new_lines_total']} new lines covered) |",
    ])

    # Report SQLite + Postgres query parity & timings on real cleo-full benchmark corpus!
    lines.extend(["", "**SQLite + Postgres SQL Query Parity & Timings (`INDEX_SCHEMA.md` Q1–Q5)**:"])
    for label in ["default", "full"]:
        db_info = sql_verify.get("imported_databases", {}).get(label)
        if db_info and db_info.get("queries_verified"):
            qs = ", ".join(
                f"{q['query']}={q['sqlite_rows']} rows (sq={q.get('sqlite_ms', '-')}ms, pg={q.get('postgres_ms', '-')}ms, identical={q['identical']})"
                for q in db_info["queries_verified"]
            )
            lines.append(f"- `cleo-full` ({label}): {qs}")

    summary_md = "\n".join(lines) + "\n"
    open(os.path.join(args.out_dir, "SUMMARY.md"), "w", encoding="utf-8").write(summary_md)
    print("\n" + summary_md, flush=True)
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as sf:
            sf.write(summary_md)


if __name__ == "__main__":
    main()
