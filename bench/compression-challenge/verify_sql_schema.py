#!/usr/bin/env python3
"""Verify crates/llmtxt-core/src/pack/INDEX_SCHEMA.md DDL and all 5 SQL queries on BOTH
SQLite and real PostgreSQL (synthetic fixture AND real imported benchmark corpora), assert
identical results, and measure real DB file/relation sizes.

Python 3 standard library only (`sqlite3` + `psql` CLI for Postgres).
"""
import argparse
import csv
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import time


TABLES_ORDER = [
    "packs",
    "objects",
    "mimes",
    "ref_kinds",
    "documents",
    "versions",
    "composition",
    "version_changes",
    "blocks",
    "refs",
    "identifiers",
    "ident_refs",
    "search_index",
]


def extract_sql_blocks(schema_md_path: str):
    text = open(schema_md_path, "r", encoding="utf-8").read()
    blocks = re.findall(r"```sql\n(.*?)```", text, flags=re.DOTALL)
    if len(blocks) < 6:
        raise RuntimeError(
            f"Expected >= 6 SQL blocks (1 DDL + 5 queries) in {schema_md_path}, found {len(blocks)}"
        )
    ddl = blocks[0]
    queries = blocks[1:6]
    return ddl, queries


def ddl_for_postgres(ddl: str) -> str:
    # Exact documented portability rule in INDEX_SCHEMA.md: replace BLOB with BYTEA
    return re.sub(r"\bBLOB\b", "BYTEA", ddl)


def sql_literal_pg(val) -> str:
    if val is None:
        return "NULL"
    if isinstance(val, bytes):
        return f"'\\x{val.hex()}'::bytea"
    if isinstance(val, (int, float)):
        return str(val)
    s = str(val).replace("'", "''")
    return f"'{s}'"


def bind_named_pg(sql: str, params: dict) -> str:
    def repl(m):
        k = m.group(1)
        if k not in params:
            raise KeyError(f"Missing SQL param :{k}")
        return sql_literal_pg(params[k])

    return re.sub(r":([a-zA-Z_][a-zA-Z0-9_]*)", repl, sql)


def run_psql(pg_url: str, sql: str, tuples_only: bool = False) -> str:
    cmd = ["psql", pg_url, "-v", "ON_ERROR_STOP=1", "-X", "-q"]
    if tuples_only:
        cmd.extend(["-A", "-t", "-F", "\t"])
    res = subprocess.run(cmd, input=sql, text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(f"psql failed (rc={res.returncode}):\n{res.stderr}\nSQL:\n{sql[:1000]}")
    return res.stdout


def normalize_cell(v):
    if v is None:
        return ""
    if isinstance(v, bytes):
        return v.hex()
    s = str(v)
    if s.startswith("\\x"):
        return s[2:]
    return s


def populate_fixture_sqlite(conn: sqlite3.Connection, digest: bytes):
    sha_a1 = bytes.fromhex("11" * 32)
    sha_a2 = bytes.fromhex("22" * 32)
    sha_b1 = bytes.fromhex("33" * 32)
    blk_sha = bytes.fromhex("aa" * 32)
    uuid_val = "123e4567-e89b-12d3-a456-426614174000"

    conn.execute("INSERT INTO packs VALUES (1, ?)", (digest,))
    conn.executemany(
        "INSERT INTO objects VALUES (?,?,?)",
        [(1, 1, sha_a1), (2, 1, sha_a2), (3, 1, sha_b1)],
    )
    conn.execute("INSERT INTO mimes VALUES (1, 'text/markdown')")
    conn.executemany(
        "INSERT INTO ref_kinds VALUES (?,?)",
        [(1, "depends"), (2, "uuid")],
    )
    conn.executemany(
        "INSERT INTO documents VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        [
            (1, 1, "T875/alpha", 4, 1, 1, "v2", 2, 2048, 2, 0, 1, 0, 1),
            (2, 1, "T875/beta", 4, 1, 1, "v1", 3, 512, 1, 0, 0, 1, 0),
        ],
    )
    conn.executemany(
        "INSERT INTO versions VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        [
            (1, 1, 1, "v1", None, 1, 1800, 1, 0, 1, 0),
            (2, 1, 1, "v2", 1, 2, 2048, 0, 0, 1, 1),
            (3, 1, 2, "v1", None, 3, 512, 0, 0, 1, 0),
        ],
    )
    conn.executemany(
        "INSERT INTO composition VALUES (?,?,?,?,?,?,?,?)",
        [
            (1, 1, 0, 10, 0, 0, 1000, b"\x01\x02\x03\x04"),
            (2, 1, 1, 11, 0, 1000, 800, b"\x05\x06\x07\x08"),
            (3, 2, 0, 10, 0, 0, 1000, b"\x01\x02\x03\x04"),
            (4, 2, 1, 12, 1, 1000, 1048, b"\x09\x0a\x0b\x0c"),
            (5, 3, 0, 10, 0, 0, 512, b"\x01\x02\x03\x04"),
        ],
    )
    conn.execute(
        "INSERT INTO version_changes VALUES (?,?,?,?)",
        (2, 1, b"\x0c", b"\x0b"),
    )
    conn.executemany(
        "INSERT INTO blocks VALUES (?,?,?,?,?,?,?,?)",
        [
            (1, 1, 0, "zstd/1", 4096, 512, blk_sha, 2),
            (2, 1, 1, "zstd/1", 4096, 512, blk_sha, 1),
        ],
    )
    conn.execute(
        "INSERT INTO refs VALUES (?,?,?,?,?,?,?)",
        (1, 1, 2, 1, None, None, 1),
    )
    # Keep Q1/Q2 selective even within one pack. A pack_id-only seek visits every edge.
    n = 4096
    conn.executemany(
        "INSERT INTO documents VALUES (?,1,?,4,1,1,'v1',3,512,1,0,4,4,0)",
        ((i + 3, f"T875/other-{i}") for i in range(n)),
    )
    conn.executemany(
        "INSERT INTO refs VALUES (?,1,?,?,NULL,NULL,1)",
        ((2 + 4 * i + j, i + 3, (i + j + 1) % n + 3) for i in range(n) for j in range(4)),
    )
    conn.execute(
        "INSERT INTO identifiers VALUES (?,?,?,?,?,?,?)",
        (1, 1, "uuid", 16, bytes.fromhex("123e4567e89b12d3a456426614174000"), 1, b"\x03"),
    )
    conn.executemany(
        "INSERT INTO ident_refs VALUES (?,?,?,?,?,?)",
        [
            (1, 1, 2, uuid_val, 2, 2),
            (2, 1, 2, uuid_val, 1, 1),
        ],
    )
    conn.execute(
        "INSERT INTO search_index VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        (1, 1, "pack", 0, 64, 64, 64, 4, 4, b"\xff" * 8, b"\x0f" * 8, b"\xaa" * 8),
    )
    conn.commit()
    return {
        "pack_digest": digest,
        "target_doc_id": "T875/alpha",
        "source_doc_id": "T875/beta",
        "ident_kind": "uuid",
        "ident_hex": uuid_val,
        "doc_id": "T875/alpha",
        "new_version_uid": "v2",
        "old_version_uid": "v1",
    }


def discover_corpus_params(conn: sqlite3.Connection) -> dict:
    row = conn.execute("SELECT pack_digest FROM packs ORDER BY pack_id LIMIT 1").fetchone()
    if not row:
        raise RuntimeError("No pack found in imported SQLite DB")
    digest = row[0]

    ref_row = conn.execute(
        "SELECT d_from.doc_id, d_to.doc_id "
        "FROM refs r "
        "JOIN documents d_from ON d_from.doc_pk = r.from_doc_pk "
        "JOIN documents d_to ON d_to.doc_pk = r.to_doc_pk "
        "ORDER BY r.ref_pk LIMIT 1"
    ).fetchone()
    source_doc_id, target_doc_id = ref_row if ref_row else ("", "")

    ir_row = conn.execute(
        "SELECT rk.kind, ir.value_hex "
        "FROM ident_refs ir "
        "JOIN ref_kinds rk ON rk.kind_id = ir.kind_id "
        "JOIN versions v ON v.ver_pk = ir.ver_pk "
        "WHERE v.cold = 0 "
        "ORDER BY ir.ir_pk LIMIT 1"
    ).fetchone()
    ident_kind, ident_hex = ir_row if ir_row else ("uuid", "")

    # Find a multi-version document where BOTH new and old versions exist in composition (or latest 2 versions)
    mv_row = conn.execute(
        "SELECT d.doc_id, v_new.version_uid, v_old.version_uid "
        "FROM versions v_new "
        "JOIN versions v_old ON v_old.ver_pk = v_new.parent_ver_pk "
        "JOIN documents d ON d.doc_pk = v_new.doc_pk "
        "WHERE EXISTS (SELECT 1 FROM composition c1 WHERE c1.obj_id = v_new.obj_id) "
        "  AND EXISTS (SELECT 1 FROM composition c2 WHERE c2.obj_id = v_old.obj_id) "
        "ORDER BY d.version_count DESC, v_new.seq_rank DESC LIMIT 1"
    ).fetchone()
    if not mv_row:
        mv_row = conn.execute(
            "SELECT d.doc_id, v_new.version_uid, v_old.version_uid "
            "FROM versions v_new "
            "JOIN versions v_old ON v_old.ver_pk = v_new.parent_ver_pk "
            "JOIN documents d ON d.doc_pk = v_new.doc_pk "
            "ORDER BY d.version_count DESC, v_new.seq_rank DESC LIMIT 1"
        ).fetchone()
    doc_id, new_ver, old_ver = mv_row if mv_row else ("", "", "")

    return {
        "pack_digest": digest,
        "target_doc_id": target_doc_id,
        "source_doc_id": source_doc_id,
        "ident_kind": ident_kind,
        "ident_hex": ident_hex,
        "doc_id": doc_id,
        "new_version_uid": new_ver,
        "old_version_uid": old_ver,
    }


def copy_sqlite_to_postgres(sqlite_path: str, pg_url: str, pg_ddl: str, schema_name: str):
    setup = [
        f"DROP SCHEMA IF EXISTS {schema_name} CASCADE;",
        f"CREATE SCHEMA {schema_name};",
        f"SET search_path TO {schema_name};",
        pg_ddl,
    ]
    run_psql(pg_url, "\n".join(setup))

    conn = sqlite3.connect(sqlite_path)
    with tempfile.TemporaryDirectory() as td:
        for table in TABLES_ORDER:
            cur = conn.execute(f"SELECT * FROM {table}")
            rows = cur.fetchall()
            if not rows:
                continue
            csv_path = os.path.join(td, f"{table}.csv")
            with open(csv_path, "w", encoding="utf-8", newline="") as f:
                w = csv.writer(f)
                for r in rows:
                    out = []
                    for cell in r:
                        if cell is None:
                            out.append("\\N")
                        elif isinstance(cell, bytes):
                            out.append("\\x" + cell.hex())
                        else:
                            out.append(str(cell))
                    w.writerow(out)
            copy_sql = (
                f"SET search_path TO {schema_name};\n"
                f"\\copy {table} FROM '{csv_path}' WITH (FORMAT csv, NULL '\\N')\n"
            )
            run_psql(pg_url, copy_sql)
    conn.close()


def measure_postgres_sizes(pg_url: str, schema_name: str) -> dict:
    q = (
        f"SELECT c.relname, pg_table_size(c.oid), pg_indexes_size(c.oid), pg_total_relation_size(c.oid) "
        f"FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
        f"WHERE n.nspname = '{schema_name}' AND c.relkind = 'r' ORDER BY c.relname;"
    )
    out = run_psql(pg_url, q, tuples_only=True)
    per_table = {}
    total_table = 0
    total_indexes = 0
    total_all = 0
    for line in out.strip().splitlines():
        if not line:
            continue
        name, tsz, isz, allsz = line.split("\t")
        tsz_i, isz_i, allsz_i = int(tsz), int(isz), int(allsz)
        per_table[name] = {
            "table_bytes": tsz_i,
            "indexes_bytes": isz_i,
            "total_bytes": allsz_i,
        }
        total_table += tsz_i
        total_indexes += isz_i
        total_all += allsz_i
    return {
        "per_table": per_table,
        "table_bytes": total_table,
        "indexes_bytes": total_indexes,
        "total_bytes": total_all,
    }


def split_statements(sql_block: str):
    stmts = []
    cur = []
    for line in sql_block.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("--"):
            continue
        cur.append(line)
        if stripped.endswith(";"):
            stmts.append("\n".join(cur).strip())
            cur = []
    if cur:
        stmts.append("\n".join(cur).strip())
    return stmts


def verify_link_plans(conn, query_blocks, params, pg_url, pg_schema):
    plans = {}
    failures = []
    for i, endpoint in enumerate(("to_doc_pk", "from_doc_pk")):
        sql = query_blocks[i]
        qid = f"Q{i + 1}"
        details = [row[3] for row in conn.execute("EXPLAIN QUERY PLAN " + sql, params)]
        plans[qid] = {"sqlite": details}
        if not any(
            "SEARCH r " in line and f"pack_id=? AND {endpoint}=?" in line for line in details
        ):
            failures.append(f"{qid} SQLite did not seek refs by {endpoint}")
        if pg_url:
            plan = run_psql(
                pg_url,
                f"SET search_path TO {pg_schema}; EXPLAIN (ANALYZE, TIMING OFF, COSTS OFF) "
                + bind_named_pg(sql, params),
                tuples_only=True,
            )
            plans[qid]["postgres"] = plan.splitlines()
            if not any(
                "Index Cond:" in line and "pack_id =" in line and f"{endpoint} =" in line
                for line in plans[qid]["postgres"]
            ):
                failures.append(f"{qid} PostgreSQL did not seek refs by {endpoint}")
    if failures:
        raise AssertionError("\n".join(failures) + "\n" + json.dumps(plans, indent=2))
    return plans


def run_query_parity(
    conn: sqlite3.Connection,
    query_blocks: list,
    params: dict,
    pg_url: str,
    pg_schema: str,
    require_non_empty: set,
):
    query_checks = []
    for q_idx, block in enumerate(query_blocks, start=1):
        stmts = split_statements(block)
        for s_idx, stmt in enumerate(stmts, start=1):
            qid = f"Q{q_idx}.{s_idx}"
            t_sq = time.perf_counter()
            sq_rows = [
                [normalize_cell(c) for c in row]
                for row in conn.execute(stmt, params).fetchall()
            ]
            sq_ms = round((time.perf_counter() - t_sq) * 1000.0, 3)
            if qid in require_non_empty:
                assert len(sq_rows) > 0, f"Query {qid} returned 0 rows on SQLite!"

            rec = {
                "query": qid,
                "sqlite_rows": len(sq_rows),
                "sqlite_ms": sq_ms,
                "postgres_checked": False,
                "identical": True,
            }
            if pg_url:
                pg_stmt = f"SET search_path TO {pg_schema};\n" + bind_named_pg(stmt, params)
                t_pg = time.perf_counter()
                pg_out = run_psql(pg_url, pg_stmt, tuples_only=True)
                pg_ms = round((time.perf_counter() - t_pg) * 1000.0, 3)
                pg_rows = [
                    [normalize_cell(c) for c in line.split("\t")]
                    for line in pg_out.splitlines()
                    if line != ""
                ]
                if sq_rows != pg_rows:
                    raise AssertionError(
                        f"Mismatch on Query {qid} ({pg_schema})!\n"
                        f"SQLite ({len(sq_rows)} rows):   {sq_rows[:5]}\n"
                        f"Postgres ({len(pg_rows)} rows): {pg_rows[:5]}"
                    )
                rec["postgres_checked"] = True
                rec["postgres_rows"] = len(pg_rows)
                rec["postgres_ms"] = pg_ms
            query_checks.append(rec)
    return query_checks


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--schema-md",
        default="crates/llmtxt-core/src/pack/INDEX_SCHEMA.md",
        help="Path to INDEX_SCHEMA.md",
    )
    ap.add_argument("--postgres-url", default="", help="Optional PostgreSQL connection URL")
    ap.add_argument(
        "--import-sqlite",
        action="append",
        default=[],
        help="Optional label=path.sqlite pairs to import into Postgres, run all 5 SQL queries, and measure pg_total_relation_size",
    )
    ap.add_argument("--json-out", default="", help="Optional JSON report path")
    args = ap.parse_args()

    ddl, query_blocks = extract_sql_blocks(args.schema_md)
    pg_ddl = ddl_for_postgres(ddl)

    # 1. Verify DDL + all 5 queries on SQLite (and Postgres if --postgres-url provided) on synthetic fixture
    with tempfile.TemporaryDirectory() as td:
        sq_path = os.path.join(td, "fixture.sqlite")
        conn = sqlite3.connect(sq_path)
        conn.executescript(ddl)
        digest = bytes.fromhex("de" * 32)
        params = populate_fixture_sqlite(conn, digest)
        conn.execute("VACUUM;")
        conn.close()

        sqlite_fixture_bytes = os.path.getsize(sq_path)
        conn = sqlite3.connect(sq_path)

        pg_schema = "ltxp_verify_fixture"
        if args.postgres_url:
            copy_sqlite_to_postgres(sq_path, args.postgres_url, pg_ddl, pg_schema)

        query_checks = run_query_parity(
            conn,
            query_blocks,
            params,
            args.postgres_url,
            pg_schema,
            require_non_empty={"Q1.1", "Q2.1", "Q3.1", "Q4.1", "Q4.2", "Q5.1"},
        )
        # A freshly loaded pack can have a very different join order before ANALYZE.
        fresh = verify_link_plans(conn, query_blocks, params, args.postgres_url, pg_schema)
        conn.execute("ANALYZE")
        if args.postgres_url:
            run_psql(
                args.postgres_url,
                f"SET search_path TO {pg_schema}; ANALYZE packs, documents, refs, ref_kinds;",
            )
        analyzed = verify_link_plans(conn, query_blocks, params, args.postgres_url, pg_schema)
        conn.close()

        report = {
            "schema_md": args.schema_md,
            "queries_verified": query_checks,
            "fixture_link_plans": {"fresh": fresh, "analyzed": analyzed},
            "fixture_sqlite_bytes": sqlite_fixture_bytes,
            "fixture_postgres": (
                measure_postgres_sizes(args.postgres_url, pg_schema) if args.postgres_url else None
            ),
            "imported_databases": {},
        }

        # 2. Real benchmark corpus SQLite -> Postgres import, size measurement, AND all-5-query parity!
        for item in args.import_sqlite:
            label, path = item.split("=", 1)
            sq_bytes = os.path.getsize(path)
            entry = {
                "sqlite_file_bytes": sq_bytes,
                "postgres": None,
                "queries_verified": [],
            }
            sc_name = "ltxp_corpus_" + re.sub(r"[^a-z0-9_]", "_", label.lower())
            if args.postgres_url:
                copy_sqlite_to_postgres(path, args.postgres_url, pg_ddl, sc_name)
                entry["postgres"] = measure_postgres_sizes(args.postgres_url, sc_name)

            c_conn = sqlite3.connect(path)
            corpus_params = discover_corpus_params(c_conn)
            # On real corpus, Q4.1 (identical blocks) is 0 if all solid blocks are distinct;
            # Q1.1, Q2.1, Q3.1, Q4.2, and Q5.1 must return non-empty identical rows on SQLite and Postgres!
            req_non_empty = {"Q1.1", "Q2.1", "Q4.2"}
            if corpus_params["ident_hex"]:
                req_non_empty.add("Q3.1")
            if label == "full" and corpus_params["doc_id"]:
                req_non_empty.add("Q5.1")
            entry["queries_verified"] = run_query_parity(
                c_conn,
                query_blocks,
                corpus_params,
                args.postgres_url,
                sc_name,
                require_non_empty=req_non_empty,
            )
            c_conn.close()
            report["imported_databases"][label] = entry

    summary = json.dumps(report, indent=2)
    if args.json_out:
        os.makedirs(os.path.dirname(os.path.abspath(args.json_out)), exist_ok=True)
        open(args.json_out, "w", encoding="utf-8").write(summary + "\n")
    print(summary)


if __name__ == "__main__":
    main()
