"""Size the same two transformed streams under the other backend and locate PPMd output."""

import subprocess
import sys
from pathlib import Path

import pyppmd

from codec import encode
from fields import WIDTH, compact
from unwrap import unwrap

docs = []
for p in sorted(Path(sys.argv[1]).iterdir()):
    d = p.read_bytes()
    docs.append((d.lstrip()[:1] in (b"[", b"{"), p.name.encode(), d))
docs.sort(key=lambda d: (d[0], -len(d[2])))
lookup = {name: k for k, (_, name, _) in enumerate(docs)}
pools = {tag: {} for tag in WIDTH}
for json in (False, True):
    raw = bytearray()
    breaks = []
    group = 0
    for kind, _, data in docs:
        if json != kind:
            continue
        while group < 3 and len(data) < (262144, 65536, 8192)[group]:
            breaks.append(len(raw))
            group += 1
        raw.extend(compact(unwrap(data), lookup, pools))
    print("JSON", json, "template", len(raw), flush=True)
    ppm = pyppmd.Ppmd7Encoder(24, 1024 << 20)
    start = 0
    lengths = []
    for end in [*breaks, len(raw)]:
        lengths.append(len(ppm.encode(raw[start:end])))
        start = end
    lengths.append(len(ppm.flush()))
    del ppm
    print("ppm", lengths, sum(lengths), flush=True)
    if not json:
        print("xz", len(encode(raw, "xz")), flush=True)
    if "--cm" in sys.argv[2:]:
        result = subprocess.run(
            ["target/release/grammar-cm", "cm"],
            input=raw,
            capture_output=True,
            check=True,
        )
        print("cm", int(result.stdout), flush=True)
