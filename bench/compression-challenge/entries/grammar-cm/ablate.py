"""In-memory structure screens. Byte counts only, never write a corpus sample."""

import itertools
import re
import sys
from collections import Counter
from pathlib import Path

import zstandard as zstd

compressor = zstd.ZstdCompressor(level=9)


def cost(data):
    return len(compressor.compress(data)) if data else 0


def put(buf, n):
    while n >= 128:
        buf.append(128 | n & 127)
        n >>= 7
    buf.append(n)


def ids(seq):
    buf = bytearray()
    for n in seq:
        put(buf, n)
    return buf


def grammar(data, delimiter):
    # Keep separators and final fragments. Each new terminal enters in first-use order.
    names, vocab, lens, seq = {}, bytearray(), bytearray(), []
    start = grammar_size = 0
    while start < len(data):
        stop = data.find(delimiter, start)
        stop = stop + len(delimiter) if stop >= 0 else len(data)
        chunk = data[start:stop]
        token = names.setdefault(chunk, len(names))
        if token == grammar_size:
            vocab.extend(chunk)
            put(lens, len(chunk))
            grammar_size += 1
        seq.append(token)
        start = stop
    terminals = len(names)
    del names
    fixed = cost(vocab) + cost(lens)
    print(
        "paragraph" if len(delimiter) == 2 else "line",
        len(vocab),
        terminals,
        "vocab+lens",
        fixed,
        "ids",
        cost(ids(seq)),
        "total",
        fixed + cost(ids(seq)),
        flush=True,
    )
    if len(delimiter) != 1:
        return
    rules = bytearray()
    # Batched RePair. Greedily replace non-overlapping frequent pairs left to right.
    for sweep in range(8):
        counts = Counter(itertools.pairwise(seq))
        moves = {}
        out = []
        i = 0
        while i < len(seq):
            if i + 1 < len(seq) and counts[pair := (seq[i], seq[i + 1])] >= 4:
                if pair not in moves:
                    moves[pair] = terminals + len(moves)
                    put(rules, pair[0])
                    put(rules, pair[1])
                out.append(moves[pair])
                i += 2
            else:
                out.append(seq[i])
                i += 1
        if not moves:
            break
        terminals += len(moves)
        seq = out
        print(
            "repair",
            sweep + 1,
            len(moves),
            "rules",
            cost(rules),
            "ids",
            cost(ids(seq)),
            "total",
            fixed + cost(rules) + cost(ids(seq)),
            flush=True,
        )


patterns = [
    ("sha", rb"[a-f0-9]{64}"),
    ("hex", rb"[a-f0-9]{40,63}"),
    ("uuid", rb"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}"),
    ("time", rb"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z"),
    ("task", rb"T[0-9]{1,9}"),
    ("path", rb"(?:[\w.-]{1,80}/){2,}[\w.-]{1,80}"),
    ("num", rb"[0-9]{1,15}"),
]


def split_column(template, pattern, tag, marker, hashes):
    pool, indices, entries = {}, bytearray(), bytearray()
    hits = last = 0

    def replace(match):
        nonlocal hits, last
        word = match[0]
        if tag == "sha" and word in hashes:
            hits += 1
            put(indices, 2 * hashes[word] + 1)
        elif tag in ("num", "task"):
            digits = word[1:] if tag == "task" else word
            n = int(digits)
            put(indices, len(digits))
            put(indices, 2 * (n - last) if n >= last else 2 * (last - n) - 1)
            last = n
        else:
            if word not in pool:
                pool[word] = len(pool)
                if tag in ("sha", "uuid", "hex"):
                    digits = word.replace(b"-", b"")
                    entries.append(len(digits))
                    entries.extend(
                        bytes.fromhex((digits + b"0" * (len(digits) % 2)).decode())
                    )
                else:
                    put(entries, len(word))
                    entries.extend(word)
            put(indices, 2 * pool[word] if tag == "sha" else pool[word])
        return bytes([marker])

    template = re.sub(pattern, replace, template)
    packed = cost(entries) + cost(indices)
    return template, packed, hits, len(pool)


def columns(data, hashes):
    # Split progressively so every row is a true one-feature marginal.
    template = data
    overhead = 0
    for marker, (tag, pattern) in enumerate(patterns, 249):
        assert marker not in data
        template, packed, hits, count = split_column(
            template, pattern, tag, marker, hashes
        )
        overhead += packed
        body = cost(template)
        print(
            tag,
            "hash_refs",
            hits,
            "entries",
            count,
            "packed",
            packed,
            "template",
            body,
            "total",
            body + overhead,
            flush=True,
        )


if __name__ == "__main__":
    files = sorted(Path(sys.argv[2]).iterdir())
    hashes = {f.name.encode(): i for i, f in enumerate(files)}

    def key(d):
        return (d.lstrip()[:1] in (b"[", b"{"), -len(d))

    data = b"".join(sorted((f.read_bytes() for f in files), key=key))
    print("raw", len(data), cost(data), flush=True)
    if sys.argv[1] == "grammar":
        grammar(data, b"\n\n")
        grammar(data, b"\n")
    else:
        columns(data, hashes)
