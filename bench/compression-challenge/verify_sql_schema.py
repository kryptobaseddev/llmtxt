#!/usr/bin/env python3
"""Verify crates/llmtxt-core/src/pack/INDEX_SCHEMA.md DDL and all 5 SQL queries on BOTH
SQLite and real PostgreSQL, assert identical results, and measure real DB file/relation sizes.

Python 3 standard library only (`sqlite3` + `psql` CLI for Postgres).
"""
import argparse
import binascii
import csv
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile


TABLES_ORDER = [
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

    conn.execute(
        "INSERT INTO documents VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (digest, "T875/alpha", "T875", "alpha", "text/markdown", "text/markdown", "v2", sha_a2, 2048, 2, 0, 1, 0, 1),
    )
    conn.execute(
        "INSERT INTO documents VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (digest, "T875/beta", "T875", "beta", "text/markdown", "text/markdown", "v1", sha_b1, 512, 1, 0, 0, 1, 0),
    )
    conn.executemany(
        "INSERT INTO versions VALUES (?,?,?,?,?,?,?,?,?,?)",
        [
            (digest, "T875/alpha", "v1", None, sha_a1, 1800, 1, 0, "text/markdown", 0),
            (digest, "T875/alpha", "v2", "v1", sha_a2, 2048, 0, 0, "text/markdown", 1),
            (digest, "T875/beta", "v1", None, sha_b1, 512, 0, 0, "text/markdown", 0),
        ],
    )
    conn.executemany(
        "INSERT INTO composition VALUES (?,?,?,?,?,?,?,?)",
        [
            (digest, sha_a1, 0, 10, 0, 0, 1000, b"\x01\x02\x03\x04"),
            (digest, sha_a1, 1, 11, 0, 1000, 800, b"\x05\x06\x07\x08"),
            (digest, sha_a2, 0, 10, 0, 0, 1000, b"\x01\x02\x03\x04"),
            (digest, sha_a2, 1, 12, 1, 1000, 1048, b"\x09\x0a\x0b\x0c"),
            (digest, sha_b1, 0, 10, 0, 0, 512, b"\x01\x02\x03\x04"),
        ],
    )
    conn.execute(
        "INSERT INTO version_changes VALUES (?,?,?,?,?,?)",
        (digest, "T875/alpha", "v2", "v1", b"\x0c", b"\x0b"),
    )
    conn.executemany(
        "INSERT INTO blocks VALUES (?,?,?,?,?,?,?)",
        [
            (digest, 0, "zstd/1", 4096, 512, blk_sha, 2),
            (digest, 1, "zstd/1", 4096, 512, blk_sha, 1),
        ],
    )
    conn.execute(
        "INSERT INTO refs VALUES (?,?,?,?)",
        (digest, "T875/beta", "T875/alpha", "depends"),
    )
    conn.execute(
        "INSERT INTO identifiers VALUES (?,?,?,?,?,?)",
        (digest, "uuid", 16, bytes.fromhex("123e4567e89b12d3a456426614174000"), 1, b"\x03"),
    )
    conn.executemany(
        "INSERT INTO ident_refs VALUES (?,?,?,?,?,?)",
        [
            (digest, "uuid", uuid_val, sha_a2, "T875/alpha", "v2"),
            (digest, "uuid", uuid_val, sha_a1, "T875/alpha", "v1"),
        ],
    )
    conn.execute(
        "INSERT INTO search_index VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        (digest, "pack", 0, 64, 64, 64, 4, 4, b"\xff" * 8, b"\x0f" * 8, b"\xaa" * 8),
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


def copy_sqlite_to_postgres(sqlite_path: str, pg_url: str, pg_ddl: str, schema_name: str):
    setup = [f"DROP SCHEMA IF EXISTS {schema_name} CASCADE;", f"CREATE SCHEMA {schema_name};", f"SET search_path TO {schema_name};", pg_ddl]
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
        help="Optional label=path.sqlite pairs to import into Postgres and measure pg_total_relation_size",
    )
    ap.add_argument("--json-out", default="", help="Optional JSON report path")
    args = ap.parse_args()

    ddl, query_blocks = extract_sql_blocks(args.schema_md)
    pg_ddl = ddl_for_postgres(ddl)

    # 1. Verify DDL + all 5 queries on SQLite (and Postgres if --postgres-url provided)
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

        query_checks = []
        for q_idx, block in enumerate(query_blocks, start=1):
            stmts = split_statements(block)
            for s_idx, stmt in enumerate(stmts, start=1):
                sq_rows = [
                    [normalize_cell(c) for c in row]
                    for row in conn.execute(stmt, params).fetchall()
                ]
                assert len(sq_rows) > 0, f"Query {q_idx}.{s_idx} returned 0 rows on SQLite!"

                rec = {
                    "query": f"Q{q_idx}.{s_idx}",
                    "sqlite_rows": len(sq_rows),
                    "postgres_checked": False,
                    "identical": True,
                }
                if args.postgres_url:
                    pg_stmt = f"SET search_path TO {pg_schema};\n" + bind_named_pg(stmt, params)
                    pg_out = run_psql(args.postgres_url, pg_stmt, tuples_only=True)
                    pg_rows = [
                        [normalize_cell(c) for c in line.split("\t")]
                        for line in pg_out.splitlines()
                        if line != ""
                    ]
                    if sq_rows != pg_rows:
                        raise AssertionError(
                            f"Mismatch on Query {q_idx}.{s_idx}!\nSQLite:   {sq_rows}\nPostgres: {pg_rows}"
                        )
                    rec["postgres_checked"] = True
                    rec["postgres_rows"] = len(pg_rows)
                query_checks.append(rec)
        conn.close()

        report = {
            "schema_md": args.schema_md,
            "queries_verified": query_checks,
            "fixture_sqlite_bytes": sqlite_fixture_bytes,
            "fixture_postgres": (
                measure_postgres_sizes(args.postgres_url, pg_schema) if args.postgres_url else None
            ),
            "imported_databases": {},
        }

        # 2. Optional real corpus SQLite -> Postgres import & size measurement
        for item in args.import_sqlite:
            label, path = item.split("=", 1)
            sq_bytes = os.path.getsize(path)
            entry = {"sqlite_file_bytes": sq_bytes, "postgres": None}
            if args.postgres_url:
                sc_name = "ltxp_corpus_" + re.sub(r"[^a-z0-9_]", "_", label.lower())
                copy_sqlite_to_postgres(path, args.postgres_url, pg_ddl, sc_name)
                entry["postgres"] = measure_postgres_sizes(args.postgres_url, sc_name)
            report["imported_databases"][label] = entry

    summary = json.dumps(report, indent=2)
    if args.json_out:
        os.makedirs(os.path.dirname(os.path.abspath(args.json_out)), exist_ok=True)
        open(args.json_out, "w", encoding="utf-8").write(summary + "\n")
    print(summary)


if __name__ == "__main__":
    main()
