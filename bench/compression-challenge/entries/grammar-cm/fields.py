"""Replace identifiers with fixed-width links into shared binary columns."""

import re
from functools import cache
from hashlib import sha256

from unwrap import restore

# UTF-8 excludes these lead bytes. Each reference carries a big-endian ordinal.
TOKEN = re.compile(
    rb"[a-f0-9]{64}|[a-f0-9]{40}|[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}"
)
EXPAND = re.compile(rb"([\xfc-\xff])(.{2})", re.DOTALL)
KINDS = {64: 254, 40: 253, 36: 252}
WIDTH = {254: 32, 253: 20, 252: 16}


def compact(raw, lookup, pools):
    def code(match):
        literal = match[0]
        if literal in lookup:
            return b"\xff" + lookup[literal].to_bytes(2, "big")
        tag = KINDS[len(literal)]
        pool = pools[tag]
        binary = bytes.fromhex(literal.replace(b"-", b"").decode())
        ordinal = pool.setdefault(binary, len(pool))
        return bytes([tag]) + ordinal.to_bytes(2, "big")

    raw.decode()
    return TOKEN.sub(code, raw)


def reader(columns, slice_for, refs=()):
    @cache
    def name(i):
        if i < len(refs):
            return refs[i][0].hex().encode()
        return sha256(expand(i)).hexdigest().encode()

    def decode(m):
        tag = m[1][0]
        i = int.from_bytes(m[2], "big")
        if tag == 255:
            return name(i)
        step = WIDTH[tag]
        binary = columns[tag][i * step : (i + 1) * step]
        if len(binary) != step:
            raise ValueError("invalid dictionary reference")
        s = binary.hex().encode()
        if tag == 252:
            return b"-".join((s[:8], s[8:12], s[12:16], s[16:20], s[20:]))
        return s

    def expand(i):
        return restore(EXPAND.sub(decode, slice_for(i)))

    return expand
