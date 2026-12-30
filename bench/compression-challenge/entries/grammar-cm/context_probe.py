"""Compare conditional residuals in memory. Print only aggregate byte counts."""

import sys
from pathlib import Path

import pyppmd

from codec import encode
from derive import batch, prime, split
from fields import WIDTH, compact
from unwrap import unwrap

docs = []
for path in sorted(Path(sys.argv[1]).iterdir()):
    data = path.read_bytes()
    docs.append((data.lstrip()[:1] in (b"[", b"{"), path.name, data))
docs.sort(key=lambda d: (d[0], -len(d[2])))
refs, docs = split(docs)
with batch() as read:
    pools, context, lookup = prime(refs, read)
    lookup.update({name.encode(): i for i, (_, name, _) in enumerate(docs, len(refs))})
    # Use the same full set of digest names on both sides for the incidence counts.
    git_ids = {tag: {} for tag in WIDTH}
    for ref in refs:
        compact(unwrap(read(*ref)), lookup, git_ids)

local_ids = {tag: {} for tag in WIDTH}
for kind in (False, True):
    raw = bytearray()
    for json, _, data in docs:
        if json == kind:
            expanded = unwrap(data)
            compact(expanded, lookup, local_ids)
            raw.extend(compact(expanded, lookup, pools))
    print("JSON", kind, "residual", len(raw), "context", len(context[kind]), flush=True)
    for method in ("zstd", "zstd-dict", "ppm", "xz", "ppm-git"):
        if kind and method == "ppm-git":
            continue
        print(method, len(encode(raw, method, context[kind])), flush=True)
    for order in [24] if kind else [24, 48, 52]:
        for primer in (b"", context[kind]):
            enc = pyppmd.Ppmd7Encoder(order, 1024 << 20)
            if primer:
                enc.encode(primer)
            print(
                "ppm order",
                order,
                "primer",
                len(primer),
                "bytes",
                len(enc.encode(raw) + enc.flush()),
                flush=True,
            )
            del enc

for tag, width in WIDTH.items():
    git, local = git_ids[tag].keys(), local_ids[tag].keys()
    print(
        "width",
        width,
        "Git only",
        len(git - local),
        "shared",
        len(git & local),
        "stored",
        len(local - git),
    )
