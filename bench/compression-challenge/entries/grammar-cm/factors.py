"""Sparse-anchor LZ77 vs one-representative RLZ. Code lengths, decoder not built."""

import re
import sys
from array import array
from collections import Counter, defaultdict
from pathlib import Path
from zlib import crc32

from ablate import cost, put

# Sampling bounds lookup cost, never the byte distance to a match.
ANCHOR = re.compile(rb'[\n ,"]')
SHINGLE = re.compile(rb"[a-zA-Z_./-]{10,}")


def cluster(docs):
    # Greedy star clusters. Any short, unrelated document is its own representative.
    groups = []
    bins = defaultdict(list)
    for data in docs:
        sketch = sorted({crc32(m[0]) for m in SHINGLE.finditer(data)})[:96]
        hits = Counter(i for h in sketch for i in bins[h][:64])
        if hits:
            rep, n = hits.most_common(1)[0]
            if n >= max(3, len(sketch) // 5):
                groups[rep].append(data)
                continue
        for h in sketch:
            bins[h].append(len(groups))
        groups.append([data])
    return groups


def parse(groups, relative):
    data = b"".join(d for group in groups for d in group)
    last = array("I", [0]) * (1 << 23)
    body, lengths, offsets, flags = (bytearray() for _ in range(4))
    i = 0
    for group in groups:
        base = i
        limit = i + len(group[0])
        for ordinal, doc in enumerate(group):
            end = i + len(doc)
            if relative:
                flags.append(int(not ordinal))
            for anchor in ANCHOR.finditer(data, i, end - 15):
                p = anchor.start()
                h = crc32(data[p : p + 16]) & (len(last) - 1)
                src = last[h] - 1
                if not relative or not ordinal:
                    last[h] = p + 1
                if p < i or src < 0 or (relative and (not ordinal or src < base)):
                    continue
                if data[p : p + 16] != data[src : src + 16]:
                    continue
                maximum = min(end - p, limit - src) if relative else end - p
                n = 16
                while (
                    n + 128 <= maximum
                    and data[p + n : p + n + 128] == data[src + n : src + n + 128]
                ):
                    n += 128
                while n < maximum and data[p + n] == data[src + n]:
                    n += 1
                body.extend(data[i:p])
                body.append(0)
                put(lengths, n - 16)
                put(offsets, src - base if relative else p - src)
                i = p + n
            body.extend(data[i:end])
            i = end
    sizes = [cost(s) for s in (body, lengths, offsets, flags)]
    print(
        "relative",
        relative,
        "body",
        len(body),
        "streams",
        sizes,
        "sum",
        sum(sizes),
        flush=True,
    )


if __name__ == "__main__":
    docs = sorted(
        (p.read_bytes() for p in sorted(Path(sys.argv[1]).iterdir())),
        key=lambda d: (d.lstrip()[:1] in (b"[", b"{"), -len(d)),
    )
    groups = cluster(docs)
    print(
        "representatives",
        len(groups),
        "ordered",
        cost(b"".join(d for group in groups for d in group)),
        flush=True,
    )
    parse(groups, False)
    parse(groups, True)
