"""Project-conditional reference table, read-only Git batch reader and context."""

import os
import re
import struct
import subprocess
from contextlib import contextmanager
from functools import cache
from hashlib import sha256
from pathlib import Path

from fields import WIDTH, compact
from unwrap import unwrap

PAIR = struct.Struct("32s20s")
DEFAULT_MAP = Path.home() / ".cache/llmtxt-bench/corpus-v1-git-identical.tsv"
DEFAULT_REPO = Path.home() / "projects/cleocode"


def mapping():
    blobs = {}
    path = Path(os.getenv("LLMTXT_GIT_MAP", DEFAULT_MAP))
    for line in path.read_bytes().splitlines():
        if not re.fullmatch(rb"[0-9a-f]{64}\t[0-9a-f]{40}\t[0-9]+", line):
            raise ValueError("invalid Git mapping record")
        name, oid, size = line.decode("ascii").split("\t")
        if name in blobs:
            raise ValueError("duplicate mapped SHA-256")
        blobs[name] = (bytes.fromhex(oid), int(size))
    return blobs


@contextmanager
def batch():
    repo = os.getenv("LLMTXT_GIT_REPO", DEFAULT_REPO)
    cmd = [
        "git",
        "--no-optional-locks",
        "--no-lazy-fetch",
        "--no-replace-objects",
        "-C",
        repo,
        "cat-file",
        "--batch",
    ]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as git:

        @cache
        def read(digest, oid):
            query = oid.hex().encode("ascii")
            git.stdin.write(query + b"\n")
            git.stdin.flush()
            header = git.stdout.readline().split()
            if len(header) != 3 or header[:2] != [query, b"blob"]:
                raise ValueError("required Git blob unavailable")
            size = int(header[2])
            if not 0 <= size <= 128 << 20:
                raise ValueError("invalid Git blob size")
            data = git.stdout.read(size)
            if (
                len(data) != size
                or git.stdout.read(1) != b"\n"
                or sha256(data).digest() != digest
            ):
                raise ValueError("Git blob failed SHA-256 verification")
            return data

        yield read
        git.stdin.close()
        if git.wait():
            raise RuntimeError("git cat-file failed")


def split(docs):
    blobs = mapping()
    refs = []
    local = []
    for doc in docs:
        _, name, raw = doc
        if name not in blobs:
            local.append(doc)
            continue
        oid, size = blobs[name]
        if size != len(raw):
            raise ValueError("mapped length mismatch")
        refs.append((bytes.fromhex(name), oid))
    return refs, local


def prime(refs, read):
    pools = {tag: {} for tag in WIDTH}
    context = (bytearray(), bytearray())
    lookup = {digest.hex().encode(): i for i, (digest, _) in enumerate(refs)}
    for ref in refs:
        data = read(*ref)
        kind = data.lstrip()[:1] in (b"[", b"{")
        context[kind].extend(compact(unwrap(data), lookup, pools))
    return pools, context, lookup


def store(db, refs):
    db.execute("CREATE TABLE git_refs(pairs BLOB NOT NULL)")
    db.execute(
        "INSERT INTO git_refs VALUES (?)", (b"".join(PAIR.pack(*r) for r in refs),)
    )


def references(db):
    (pairs,) = db.execute("SELECT pairs FROM git_refs").fetchone()
    return list(PAIR.iter_unpack(pairs))
