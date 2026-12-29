"""Self-contained global line dictionary for a streamed history of text files."""

import hashlib
import sqlite3
import sys
from array import array
from pathlib import Path

import pyppmd
import zstandard as zstd

from ablate import put
from codec import fetch, prefix_for

ORDER = 16
MEMORY = 950 << 20
MAX_LINES = 64 << 20


def run(ids, first, count):
    put(ids, first << 1 | (count > 1))
    if count > 1:
        put(ids, count - 2)


def pack(source, target):
    root = Path(source)
    paths = {}
    manifest = root.with_suffix(".manifest.tsv")
    if manifest.exists():
        for row in manifest.read_bytes().splitlines():
            digest, _, _, path = row.split(b"\t", 3)
            paths[digest.decode("ascii")] = path

    def key(file):
        return paths.get(file.name, b""), -file.stat().st_size, file.name

    seen = {}
    ids = bytearray()
    objects = []
    total = 0
    for f in sorted(root.iterdir(), key=key):
        data = f.read_bytes()
        if hashlib.sha256(data).hexdigest() != f.name:
            raise ValueError("invalid content address")
        total += len(data)
        lines = data.split(b"\n")
        objects.append((prefix_for(f.name), len(lines)))
        first = count = 0
        for line in lines:
            k = seen.get(line)
            if k is None:
                seen[line] = len(seen) + 1
                k = 0
            # A zero run introduces new lines, a positive run copies consecutive IDs.
            if count and k != (first + count if first else 0):
                run(ids, first, count)
                count = 0
            if not count:
                first = k
            count += 1
        run(ids, first, count)
    body = b"\n".join(seen)
    if not 0 < sum(n for _, n in objects) <= MAX_LINES:
        raise ValueError("invalid history length")
    if max(len(body), len(ids)) > 256 << 20:
        raise ValueError("oversized history block")
    del seen
    vocabulary = pyppmd.compress(body, max_order=ORDER, mem_size=MEMORY, variant="H")
    program = zstd.ZstdCompressor(level=22).compress(ids)
    if target != ":memory:":
        Path(target).touch(exist_ok=False)
    with sqlite3.connect(target) as db:
        db.executescript("""
        CREATE TABLE blocks(kind TEXT PRIMARY KEY, bytes, payload);
        CREATE TABLE objects(id INTEGER PRIMARY KEY, prefix, lines);
        CREATE VIEW composition AS SELECT id,prefix,stop-lines AS start,stop FROM (
            SELECT *,sum(lines) OVER (ORDER BY id) AS stop FROM objects
        );
        """)
        db.executemany("INSERT INTO objects(prefix,lines) VALUES (?,?)", objects)
        db.executemany(
            "INSERT INTO blocks VALUES (?,?,?)",
            [("lines", len(body), vocabulary), ("ids", len(ids), program)],
        )
    print(
        "objects",
        len(objects),
        "source",
        total,
        "lines",
        len(body),
        len(vocabulary),
        "ids",
        len(ids),
        len(program),
        file=sys.stderr,
    )
    return db


def integers(data):
    value = shift = 0
    for byte in data:
        value |= (byte & 127) << shift
        if byte & 128:
            shift += 7
            if shift > 28:
                raise ValueError("invalid line ID")
        else:
            yield value
            value = shift = 0
    if shift:
        raise ValueError("incomplete line ID")


def open_reader(db):
    def block(kind):
        n, packed = db.execute(
            "SELECT bytes,payload FROM blocks WHERE kind=?", (kind,)
        ).fetchone()
        if not 0 <= n <= 256 << 20:
            raise ValueError("invalid history block size")
        if kind == "lines":
            data = pyppmd.Ppmd7Decoder(ORDER, MEMORY).decode(packed, n)
        else:
            if zstd.frame_content_size(packed) != n:
                raise ValueError("invalid sequence size")
            data = zstd.ZstdDecompressor().decompress(packed, max_output_size=n)
        if len(data) != n:
            raise ValueError("history block size mismatch")
        return data

    rows = db.execute(
        "SELECT 0,prefix,start,stop FROM composition ORDER BY id"
    ).fetchall()
    if not rows or not 0 < rows[-1][-1] <= MAX_LINES:
        raise ValueError("invalid history length")
    lines = block("lines").split(b"\n")
    tape = array("I")
    cursor = 0
    ids = integers(block("ids"))
    for code in ids:
        count = 1
        if code & 1:
            length = next(ids, None)
            if length is None:
                raise ValueError("missing run length")
            count = length + 2
        first = code >> 1
        if first == 0:
            first = cursor + 1
            cursor += count
        stop = first - 1 + count
        if stop > cursor or cursor > len(lines) or len(tape) + count > rows[-1][-1]:
            raise ValueError("invalid line run")
        tape.extend(range(first - 1, stop))
    if cursor != len(lines) or rows[-1][-1] != len(tape):
        raise ValueError("history length mismatch")

    def get(k):
        _, _, start, stop = rows[k]
        return b"\n".join(map(lines.__getitem__, tape[start:stop]))

    return rows, get


if __name__ == "__main__":
    command, source, *args = sys.argv[1:]
    if command == "pack":
        pack(source, args[0]).close()
    elif command in ("unpack", "get", "getmany", "search"):
        fetch(command, source, args, history_reader=open_reader)
    else:
        sys.exit(2)
