"""Profile an in-memory compressor. No harness checks and no persisted corpus."""

import json
import random
import struct
import sys
from time import perf_counter

from codec import directory, open_reader, pack
from unwrap import unwrap

mode, source, *flags = sys.argv[1:]
start = perf_counter()
db = pack(
    source,
    ":memory:",
    mode == "archive",
    (lambda x: x) if "--plain" in flags else unwrap,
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
rows = directory(db)
get, load = open_reader(db, rows)
flat_bytes = 0
columns = {}
for tag, width, n in db.execute("SELECT tag,width,length(entries) FROM identifiers"):
    columns[width] = n
    flat_bytes += struct.calcsize("<BBI") + n
report["column_bytes_by_width"] = columns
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
            len(struct.pack("<hI", p, b - a)) for block, p, a, b in rows if block == bid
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
sample = random.Random(1).sample(range(len(rows)), min(300, len(rows)))
start = perf_counter()
for i in sample:
    get(i)
report["resident_slice_ms_avg"] = (perf_counter() - start) * 1000 / len(sample)
report["flat_bytes"] = flat_bytes
report["sqlite_extra_bytes"] = report["sqlite_bytes"] - flat_bytes
report["expanded_bytes"] = sum(b["expanded_bytes"] for b in report["blocks"])
report["size_ratio"] = report["expanded_bytes"] / report["sqlite_bytes"]
print(json.dumps(report, indent=2))
