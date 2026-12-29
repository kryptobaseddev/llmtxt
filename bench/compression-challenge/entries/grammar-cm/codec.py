"""SQLite codec for the compact field experiment. All model state is per block."""

import hashlib
import lzma
import sqlite3
import sys
from contextlib import nullcontext
from functools import cache
from pathlib import Path

import pyppmd
import zstandard as zstd

import derive
from fields import WIDTH, compact, reader
from unwrap import unwrap


def prefix_for(name):
    # Two signed bytes fit a SQLite integer. Full hashes disambiguate collisions.
    return int(name[:4], 16) - 32768


def history(method, context):
    if method == "zstd-dict":
        return zstd.ZstdCompressionDict(
            bytes(context), dict_type=zstd.DICT_TYPE_RAWCONTENT
        )
    return None


GIT_ORDER = 52
PRIMER_BYTES = 1 << 20


def encode(block, method, context=b""):
    if method == "ppm-git":
        enc = pyppmd.Ppmd7Encoder(GIT_ORDER, 1024 << 20)
        enc.encode(context[-PRIMER_BYTES:])
        return enc.encode(block) + enc.flush()
    if method == "xz":
        return lzma.compress(
            block,
            filters=[
                {
                    "id": lzma.FILTER_LZMA2,
                    "preset": 9 | lzma.PRESET_EXTREME,
                    "lc": 4,
                    "pb": 0,
                }
            ],
        )
    if method == "ppm":
        return pyppmd.compress(block, max_order=24, mem_size=1024 << 20, variant="H")
    options = zstd.ZstdCompressionParameters.from_level(22, window_log=27)
    return zstd.ZstdCompressor(
        compression_params=options, dict_data=history(method, context)
    ).compress(block)


def decode(payload, method, n, context=b""):
    if not 0 <= n <= 128 << 20:
        raise ValueError("invalid block size")
    if method == "ppm-git":
        # Replay the encoder to regenerate the bytes emitted before the residual.
        primer = context[-PRIMER_BYTES:]
        prefix = pyppmd.Ppmd7Encoder(GIT_ORDER, 1024 << 20).encode(primer)
        raw = pyppmd.Ppmd7Decoder(GIT_ORDER, 1024 << 20).decode(
            prefix + payload, len(primer) + n
        )
        if not raw.startswith(primer):
            raise ValueError("PPMd primer mismatch")
        return raw[len(primer) :]
    if method == "xz":
        return lzma.LZMADecompressor(memlimit=128 << 20).decompress(
            payload, max_length=n + 1
        )
    if method == "ppm":
        return pyppmd.Ppmd7Decoder(24, 1024 << 20).decode(payload, n)
    if method in ("zstd", "zstd-dict"):
        return zstd.ZstdDecompressor(dict_data=history(method, context)).decompress(
            payload, max_output_size=n
        )
    raise ValueError("invalid method")


def pack(source, target, archive, transform=unwrap, *, project=False):
    docs = []
    for path in sorted(Path(source).iterdir()):
        raw = path.read_bytes()
        if len(raw) > 128 << 20:
            raise ValueError("object exceeds block limit")
        if hashlib.sha256(raw).hexdigest() != path.name:
            raise ValueError("invalid content address")
        docs.append((raw.lstrip()[:1] in (b"[", b"{"), path.name, raw))
    docs.sort(key=lambda d: (d[0], -len(d[2])))
    if len(docs) > 65536:
        raise ValueError("16-bit object id space exhausted")
    refs = []
    if project:
        refs, docs = derive.split(docs)
    with derive.batch() if refs else nullcontext() as read:
        pools, context, lookup = derive.prime(refs, read)
    base = {tag: len(pool) for tag, pool in pools.items()}
    lookup.update({name.encode(): k for k, (_, name, _) in enumerate(docs, len(refs))})
    if target != ":memory:":
        Path(target).touch(exist_ok=False)
    with sqlite3.connect(target) as db:
        db.executescript("""
        PRAGMA page_size=2048;
        CREATE TABLE identifiers(tag INTEGER PRIMARY KEY, width, entries);
        CREATE TABLE blocks(id INTEGER PRIMARY KEY, is_json, method, bytes, digest, payload);
        CREATE TABLE objects(id INTEGER PRIMARY KEY, block REFERENCES blocks(id), prefix, length);
        CREATE VIEW composition AS SELECT id,block,prefix,
          stop-length AS start,stop FROM (
            SELECT *,sum(length) OVER (PARTITION BY block ORDER BY id) AS stop FROM objects
          );
        """)
        if project:
            derive.store(db, refs)
        i = 0
        bid = 0
        while i < len(docs):
            json = docs[i][0]
            j, n = i, 0
            while j < len(docs) and docs[j][0] == json and j - i < 65536:
                if j > i and n + len(docs[j][2]) > 128 << 20:
                    break
                n += len(docs[j][2])
                j += 1
            group = docs[i:j]
            raw = bytearray()
            rows = []
            for _, name, content in group:
                field = compact(transform(content), lookup, pools)
                raw.extend(field)
                rows.append((bid, prefix_for(name), len(field)))
            if len(raw) > 128 << 20:
                raise ValueError("template block too large")
            method = ("xz" if json else "ppm") if archive else "zstd"
            if context[json]:
                method = "ppm-git" if archive and not json else "zstd-dict"
            payload = encode(raw, method, context[json])
            print(
                "block",
                bid,
                json,
                method,
                len(rows),
                n,
                len(raw),
                len(payload),
                file=sys.stderr,
            )
            db.execute(
                "INSERT INTO blocks VALUES (?,?,?,?,?,?)",
                (bid, json, method, len(raw), hashlib.sha256(raw).digest(), payload),
            )
            db.executemany(
                "INSERT INTO objects(block,prefix,length) VALUES(?,?,?)", rows
            )
            i, bid = j, bid + 1
        db.executemany(
            "INSERT INTO identifiers VALUES (?,?,?)",
            (
                (tag, WIDTH[tag], b"".join(pool)[base[tag] * WIDTH[tag] :])
                for tag, pool in pools.items()
            ),
        )
    return db


def directory(db, refs=()):
    return [(-1, prefix_for(d.hex()), 0, 0) for d, _ in refs] + db.execute(
        "SELECT block,prefix,start,stop FROM composition ORDER BY id"
    ).fetchall()


def open_reader(db, rows, refs=(), read=None):
    @cache
    def setup():
        pools, context, _ = derive.prime(refs, read)
        columns = {
            tag: b"".join(pools[tag]) + entries
            for tag, entries in db.execute("SELECT tag,entries FROM identifiers")
        }
        return reader(columns, read_slice, refs), context

    @cache
    def load(bid):
        kind, method, n, digest, payload = db.execute(
            "SELECT is_json,method,bytes,digest,payload FROM blocks WHERE id=?", (bid,)
        ).fetchone()
        raw = decode(payload, method, n, setup()[1][kind])
        if len(raw) != n or hashlib.sha256(raw).digest() != digest:
            raise ValueError("block digest mismatch")
        return raw

    def read_slice(k):
        bid, _, start, stop = rows[k]
        return load(bid)[start:stop]

    def get(k):
        if k < len(refs):
            return read(*refs[k])
        return setup()[0](k)

    return get, load


def contains(data, query, hits):
    if b"\n" in query or not query:
        return query in data
    for line in data.split(b"\n"):
        if len(line) < len(query):
            continue
        if line not in hits:
            hits[line] = query in line
        if hits[line]:
            return True
    return False


def fetch(cmd, store, args, *, project=False, history_reader=None):
    wanted = None
    if cmd == "getmany":
        wanted = set(Path(args[0]).read_text().split())
    elif cmd == "get":
        wanted = {args[0]}
    prefixes = {prefix_for(n) for n in wanted or ()}
    query = args[0].encode() if cmd == "search" else None
    with (
        sqlite3.connect(Path(store).resolve().as_uri() + "?mode=ro", uri=True) as db,
        derive.batch() if project else nullcontext() as read,
    ):
        if history_reader:
            rows, get = history_reader(db)
        else:
            refs = derive.references(db) if project else ()
            rows = directory(db, refs)
            get, _ = open_reader(db, rows, refs, read)
        hits = {}
        for k, (_, prefix, _, _) in enumerate(rows):
            if wanted is not None and prefix not in prefixes:
                continue
            data = get(k)
            if query is not None and not contains(data, query, hits):
                continue
            name = hashlib.sha256(data).hexdigest()
            if prefix_for(name) != prefix:
                raise ValueError("corrupt composition")
            if wanted is not None:
                if name not in wanted:
                    continue
                wanted.remove(name)
            if cmd == "get":
                sys.stdout.buffer.write(data)
            elif cmd == "search":
                print(name)
            else:
                (Path(args[-1]) / name).write_bytes(data)
            if wanted is not None and not wanted:
                break
    if wanted:
        raise ValueError("object not found")


if __name__ == "__main__":
    variant, command, source, *args = sys.argv[1:]
    project = variant.endswith("-git")
    if command == "pack":
        pack(
            source, args[0], variant.removesuffix("-git") == "archive", project=project
        ).close()
    elif command in ("unpack", "get", "getmany", "search"):
        fetch(command, source, args, project=project)
    else:
        sys.exit(2)
