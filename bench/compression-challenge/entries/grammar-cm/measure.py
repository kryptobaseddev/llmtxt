"""Profile an in-memory compressor. No harness checks and no persisted corpus."""

import json
import random
import struct
import sys
from contextlib import nullcontext
from time import perf_counter

import derive
import versions
from codec import directory, open_reader, pack
from unwrap import unwrap

mode, source, *flags = sys.argv[1:]


def resident_ms(rows, get):
    sample = random.Random(1).sample(range(len(rows)), min(300, len(rows)))
    start = perf_counter()
    for i in sample:
        get(i)
    return (perf_counter() - start) * 1000 / len(sample)


if mode == "versions":
    report = {
        "harness_verified": False,
        "mode": mode,
        "scoring_mode": "self-contained",
        "asset_bytes": 0,
    }
    start = perf_counter()
    db = versions.pack(source, ":memory:")
    report["pack_seconds"] = perf_counter() - start
    report["sqlite_bytes"] = len(db.serialize())
    report["payload_bytes"] = dict(
        db.execute("SELECT kind,length(payload) FROM blocks")
    )
    start = perf_counter()
    rows, get = versions.open_reader(db)
    report["load_seconds"] = perf_counter() - start
    start = perf_counter()
    report["expanded_bytes"] = sum(len(get(i)) for i in range(len(rows)))
    report["objects"] = len(rows)
    report["expand_seconds"] = perf_counter() - start
    report["size_ratio"] = report["expanded_bytes"] / report["sqlite_bytes"]
    report["resident_slice_ms_avg"] = resident_ms(rows, get)
    print(json.dumps(report, indent=2))
    sys.exit(0)

project = mode.endswith("-git")
start = perf_counter()
db = pack(
    source,
    ":memory:",
    mode.removesuffix("-git") == "archive",
    (lambda x: x) if "--plain" in flags else unwrap,
    project=project,
)
elapsed = perf_counter() - start
report = {
    "harness_verified": False,
    "mode": mode,
    "asset_bytes": 0,
    "pack_seconds": elapsed,
    "sqlite_bytes": len(db.serialize()),
    "blocks": [],
}
refs = derive.references(db) if project else ()
rows = directory(db, refs)
flat_bytes = 0
if project:
    report["scoring_mode"] = "project-conditional"
    report["external_reference"] = "cleocode Git history (excluded)"
    report["reference_count"] = len(refs)
    report["reference_bytes"] = len(refs) * derive.PAIR.size
    flat_bytes = 4 + report["reference_bytes"]
columns = {}
for tag, width, n in db.execute("SELECT tag,width,length(entries) FROM identifiers"):
    columns[width] = n
    flat_bytes += struct.calcsize("<BBI") + n
report["column_bytes_by_width"] = columns
with derive.batch() if project else nullcontext() as read:
    get, load = open_reader(db, rows, refs, read)
    if project:
        start = perf_counter()
        report["reference_expanded_bytes"] = sum(len(get(k)) for k in range(len(refs)))
        report["reference_read_seconds"] = perf_counter() - start
    for bid, method, size, digest, length in db.execute(
        "SELECT id,method,bytes,digest,length(payload) FROM blocks ORDER BY id"
    ):
        keys = [k for k, r in enumerate(rows) if r[0] == bid]
        # Flat comparator uses a method tag, sizes, count, digest and fixed-width directory.
        header = struct.pack(
            "<cIII32s", method[0].encode(), size, length, len(keys), digest
        )
        flat_bytes += (
            len(header)
            + sum(
                len(struct.pack("<hI", p, b - a))
                for block, p, a, b in rows
                if block == bid
            )
            + length
        )
        start = perf_counter()
        load(bid)
        report["blocks"].append(
            {
                "method": method,
                "objects": len(keys),
                "template_bytes": size,
                "payload_bytes": length,
                "load_seconds": perf_counter() - start,
            }
        )
    for bid, block in enumerate(report["blocks"]):
        start = perf_counter()
        block["expanded_bytes"] = sum(
            len(get(k)) for k, r in enumerate(rows) if r[0] == bid
        )
        block["expand_seconds"] = perf_counter() - start
    report["resident_slice_ms_avg"] = resident_ms(rows, get)
report["flat_bytes"] = flat_bytes
report["sqlite_extra_bytes"] = report["sqlite_bytes"] - flat_bytes
report["expanded_bytes"] = sum(
    b["expanded_bytes"] for b in report["blocks"]
) + report.get("reference_expanded_bytes", 0)
report["directory_and_sqlite_bytes"] = (
    report["sqlite_bytes"]
    - sum(columns.values())
    - sum(b["payload_bytes"] for b in report["blocks"])
    - report.get("reference_bytes", 0)
)
report["size_ratio"] = report["expanded_bytes"] / report["sqlite_bytes"]
print(json.dumps(report, indent=2))
