"""Pre-tokenization hook. The envelope is NUL-delimited in the NUL-free corpus."""

import base64
import binascii
import io
import re
import struct
import zipfile
import zlib

CANDIDATE = re.compile(rb"UEsDB[A-Za-z0-9+/]{128,}={0,2}")
MAX_EXPANDED = 8 << 20


def deflate(plain, level):
    compressor = zlib.compressobj(level, zlib.DEFLATED, -15, 8)
    return compressor.compress(plain) + compressor.flush()


def rebuild(envelope):
    data = bytearray()
    for part in envelope.split(b"\1"):
        if part[:1] == b"=":
            data.extend(base64.b64decode(part[1:], validate=True))
        else:
            data.extend(deflate(part[1:], int(part[:1])))
    return base64.b64encode(data)


def recipe(match):
    original = match[0]
    try:
        data = base64.b64decode(original, validate=True)
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            members = sorted(archive.infolist(), key=lambda item: item.header_offset)
        pieces = []
        cursor = 0
        left = MAX_EXPANDED
        for m in members:
            if m.compress_type != 8 or m.flag_bits & 1 or m.file_size > left:
                continue
            h = m.header_offset
            a, b = struct.unpack_from("<HH", data, h + 26)
            start = h + 30 + a + b
            end = start + m.compress_size
            if start < cursor or end > len(data):
                return original
            stream = data[start:end]
            plain = zlib.decompressobj(-15).decompress(stream, left + 1)
            left -= len(plain)
            if left < 0:
                return original
            if not plain.isascii():
                try:
                    plain.decode()
                except UnicodeDecodeError:
                    continue
            if b"\0" in plain or b"\1" in plain:
                continue
            for level in (6, 9, 1, 2, 3, 4, 5, 7, 8):
                if deflate(plain, level) == stream:
                    pieces += [
                        b"=" + base64.b64encode(data[cursor:start]),
                        str(level).encode() + plain,
                    ]
                    cursor = end
                    break
        if pieces:
            pieces.append(b"=" + base64.b64encode(data[cursor:]))
            envelope = b"\1".join(pieces)
            if rebuild(envelope) == original:
                return b"\0" + envelope + b"\0"
    except (zipfile.BadZipFile, ValueError, struct.error, zlib.error, binascii.Error):
        pass
    return original


def unwrap(raw):
    if b"\0" in raw:
        raise ValueError("expected NUL-free corpus")
    return CANDIDATE.sub(recipe, raw) if b"UEsDB" in raw else raw


def restore(raw):
    if b"\0" not in raw:
        return raw
    return re.sub(rb"\0([^\0]*)\0", lambda m: rebuild(m[1]), raw)
