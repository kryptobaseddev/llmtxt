#!/usr/bin/env python3
import hashlib
import json
import lzma
import os
import struct
import sys
import uuid
from compression import zstd

import brotli
import pyppmd

MAGIC = b"JCOLUMN1"
HEADER = struct.Struct(">8sQQIIQ")
BLOCK_HEADER = struct.Struct(">QQQI")
OBJECT_META = struct.Struct(">32sI")
RAW_BLOCK_SIZE = 16 << 20
NO_DEDUP = os.environ.get("JC_NO_DEDUP") == "1"
NO_RECORD_DEDUP = os.environ.get("JC_NO_RECORD_DEDUP") == "1"
NO_COLUMNAR = os.environ.get("JC_NO_COLUMNAR") == "1"
LOCAL_DICT = os.environ.get("JC_LOCAL_DICT") == "1"
DELTA = os.environ.get("JC_NO_DELTA") != "1"
SORT_RECORDS = os.environ.get("JC_SORT_RECORDS") == "1"
NO_TEXT_SPLIT = os.environ.get("JC_NO_TEXT_SPLIT") == "1"
NO_TYPED_STRINGS = os.environ.get("JC_NO_TYPED_STRINGS") == "1"
NO_FRONT = os.environ.get("JC_NO_FRONT") == "1"
LEX_STRINGS = os.environ.get("JC_LEX_STRINGS") == "1"
RAW_JSON = os.environ.get("JC_RAW_JSON") == "1"
HASH_ORDER = os.environ.get("JC_HASH_ORDER") == "1"
SECTION_NAMES = ("roots", "tags", "payload", "schemas", "keys", "numbers", "short_strings", "long_strings", "raw_json")


def varint(value):
    out = bytearray()
    while value >= 128:
        out.append((value & 127) | 128)
        value >>= 7
    out.append(value)
    return bytes(out)


def read_varint(data, pos):
    value = 0
    shift = 0
    while True:
        byte = data[pos]
        pos += 1
        value |= (byte & 127) << shift
        if byte < 128:
            return value, pos
        shift += 7


def xz(data):
    return lzma.compress(data, format=lzma.FORMAT_XZ, preset=9 | lzma.PRESET_EXTREME)


def compress_stream(data):
    candidates = (
        xz(data),
        brotli.compress(data, quality=11, lgwin=24),
        pyppmd.compress(data, max_order=16, mem_size=64 << 20, variant="I"),
        pyppmd.compress(data, max_order=8, mem_size=64 << 20, variant="I"),
    )
    coder, compressed = min(enumerate(candidates), key=lambda item: len(item[1]))
    return bytes([coder]) + compressed


def decompress_stream(data):
    coder, payload = data[0], data[1:]
    if coder == 0:
        return lzma.decompress(payload, format=lzma.FORMAT_XZ)
    if coder == 1:
        return brotli.decompress(payload)
    if coder == 2:
        return pyppmd.decompress(payload, max_order=16, mem_size=64 << 20, variant="I")
    if coder == 3:
        return pyppmd.decompress(payload, max_order=8, mem_size=64 << 20, variant="I")
    raise ValueError("unknown stream coder")


def json_style(obj, original):
    for indent in (None, 0, 1, 2, 4):
        for ensure in (True, False):
            if indent is None:
                text = json.dumps(obj, ensure_ascii=ensure, separators=(",", ":"))
                code = 7
            else:
                text = json.dumps(obj, ensure_ascii=ensure, indent=indent)
                code = indent
            encoded = text.encode()
            if original == encoded:
                return code | (8 if ensure else 0)
            if original == encoded + b"\n":
                return code | (8 if ensure else 0) | 16
    return None


def dump_json(obj, style):
    ensure = bool(style & 8)
    indent = style & 7
    if (style & 7) == 7:
        data = json.dumps(obj, ensure_ascii=ensure, separators=(",", ":")).encode()
    else:
        data = json.dumps(obj, ensure_ascii=ensure, indent=indent).encode()
    return data + (b"\n" if style & 16 else b"")


class Graph:
    def __init__(self):
        self.nodes = []
        self.node_map = {}
        self.strings = []
        self.string_map = {}
        self.keys = []
        self.key_map = {}
        self.numbers = []
        self.int_map = {}
        self.float_map = {}
        self.schemas = []
        self.schema_map = {}
        self.roots = []
        self.raw = []
        self.null = self.node(0, None)
        self.false = self.node(1, None)
        self.true = self.node(2, None)

    def node(self, tag, payload, key=None):
        identity = (tag, key if key is not None else payload)
        dedup = not NO_DEDUP and not (NO_RECORD_DEDUP and tag in (6, 7))
        if dedup and identity in self.node_map:
            return self.node_map[identity]
        result = len(self.nodes)
        self.nodes.append((tag, payload))
        if dedup:
            self.node_map[identity] = result
        return result

    def pool(self, value, values, mapping):
        if not NO_DEDUP and value in mapping:
            return mapping[value]
        result = len(values)
        values.append(value)
        if not NO_DEDUP:
            mapping[value] = result
        return result

    def intern(self, value):
        if value is None:
            return self.null
        if value is False:
            return self.false
        if value is True:
            return self.true
        if isinstance(value, str):
            sid = self.pool(value, self.strings, self.string_map)
            return self.node(3, sid)
        if isinstance(value, int):
            nid = self.pool(value, self.numbers, self.int_map)
            return self.node(4, nid)
        if isinstance(value, float):
            identity = struct.pack(">d", value)
            if not NO_DEDUP and identity in self.float_map:
                nid = self.float_map[identity]
            else:
                nid = len(self.numbers)
                self.numbers.append(value)
                if not NO_DEDUP:
                    self.float_map[identity] = nid
            return self.node(5, nid)
        if isinstance(value, list):
            items = tuple(self.intern(item) for item in value)
            return self.node(7, items)
        if isinstance(value, dict):
            key_ids = tuple(self.pool(key, self.keys, self.key_map) for key in value)
            if not NO_DEDUP and key_ids in self.schema_map:
                schema = self.schema_map[key_ids]
            else:
                schema = len(self.schemas)
                self.schemas.append(key_ids)
                if not NO_DEDUP:
                    self.schema_map[key_ids] = schema
            values = tuple(self.intern(item) for item in value.values())
            return self.node(6, (schema, values))
        raise TypeError(type(value))

    def add(self, obj, style):
        if style is None:
            self.roots.append((255, len(self.raw)))
            self.raw.append(obj)
        else:
            self.roots.append((style, self.intern(obj)))

    def encode(self):
        string_order = sorted(range(len(self.strings)), key=lambda i: (
            len(self.strings[i].encode()) >= 100 and not NO_TEXT_SPLIT,
            self.strings[i].encode() if LEX_STRINGS else i,
        ))
        string_ids = [0] * len(self.strings)
        for new, old in enumerate(string_order):
            string_ids[old] = new
        key_order = sorted(range(len(self.keys)), key=lambda i: self.keys[i].encode())
        key_ids = [0] * len(self.keys)
        for new, old in enumerate(key_order):
            key_ids[old] = new
        number_order = sorted(range(len(self.numbers)), key=lambda i: (isinstance(self.numbers[i], float), self.numbers[i]))
        number_ids = [0] * len(self.numbers)
        for new, old in enumerate(number_order):
            number_ids[old] = new

        if NO_COLUMNAR:
            node_order = list(range(len(self.nodes)))
        else:
            def node_sort(i):
                tag, payload = self.nodes[i]
                group = payload[0] if tag == 6 else len(payload) if tag == 7 else 0
                return tag, group, payload[1] if tag == 6 and SORT_RECORDS else i
            node_order = sorted(range(len(self.nodes)), key=node_sort)
        node_ids = [0] * len(self.nodes)
        for new, old in enumerate(node_order):
            node_ids[old] = new

        tags = bytearray(self.nodes[old][0] for old in node_order)
        payload = bytearray()
        position = 0
        while position < len(node_order):
            old = node_order[position]
            tag, value = self.nodes[old]
            if tag == 3:
                payload += varint(string_ids[value])
                position += 1
            elif tag in (4, 5):
                payload += varint(number_ids[value])
                position += 1
            elif tag == 6 and not NO_COLUMNAR:
                schema = value[0]
                end = position + 1
                while end < len(node_order):
                    other_tag, other = self.nodes[node_order[end]]
                    if other_tag != 6 or other[0] != schema:
                        break
                    end += 1
                rows = [self.nodes[node_order[i]][1][1] for i in range(position, end)]
                payload += varint(schema) + varint(len(rows)) + varint(len(value[1]))
                for column in range(len(value[1])):
                    column_values = [node_ids[row[column]] for row in rows]
                    if not LOCAL_DICT:
                        previous = 0
                        for item in column_values:
                            delta = item - previous
                            payload += varint((delta << 1) if delta >= 0 else ((-delta << 1) - 1)) if DELTA else varint(item)
                            previous = item
                    else:
                        local = {}
                        dictionary = []
                        for item in column_values:
                            if item not in local:
                                local[item] = len(dictionary)
                                dictionary.append(item)
                        payload += varint(len(dictionary))
                        for item in dictionary:
                            payload += varint(item)
                        for item in column_values:
                            payload += varint(local[item])
                position = end
            elif tag == 7 and not NO_COLUMNAR:
                width = len(value)
                end = position + 1
                while end < len(node_order):
                    other_tag, other = self.nodes[node_order[end]]
                    if other_tag != 7 or len(other) != width:
                        break
                    end += 1
                rows = [self.nodes[node_order[i]][1] for i in range(position, end)]
                payload += varint(len(rows)) + varint(width)
                for column in range(width):
                    previous = 0
                    for row in rows:
                        item = node_ids[row[column]]
                        delta = item - previous
                        payload += varint((delta << 1) if delta >= 0 else ((-delta << 1) - 1)) if DELTA else varint(item)
                        previous = item
                position = end
            elif tag == 6:
                schema, values = value
                payload += varint(schema) + varint(len(values))
                for item in values:
                    payload += varint(node_ids[item])
                position += 1
            elif tag == 7:
                payload += varint(len(value))
                for item in value:
                    payload += varint(node_ids[item])
                position += 1
            else:
                position += 1

        roots = bytearray()
        for style, node in self.roots:
            roots.append(style)
            roots += varint(node if style == 255 else node_ids[node])
        schemas = bytearray()
        for schema in self.schemas:
            schemas += varint(len(schema))
            for key in schema:
                schemas += varint(key_ids[key])
        keys = encode_strings([self.keys[i].encode() for i in key_order], typed=False)
        numbers = bytearray()
        for old in number_order:
            value = self.numbers[old]
            if isinstance(value, int):
                numbers.append(0)
                numbers += varint(value << 1 if value >= 0 else (-value << 1) - 1)
            else:
                numbers.append(1)
                numbers += struct.pack(">d", value)
        short = []
        long = []
        for old in string_order:
            encoded = self.strings[old].encode()
            if len(encoded) >= 100 and not NO_TEXT_SPLIT:
                long.append(encoded)
            else:
                short.append(encoded)
        raw = bytearray()
        for data in self.raw:
            raw += varint(len(data)) + data
        sections = (bytes(roots), bytes(tags), bytes(payload), bytes(schemas), keys, bytes(numbers), encode_strings(short, typed=True), encode_strings(long, typed=True), bytes(raw))
        output = bytearray(b"JCG5")
        output += struct.pack(">I", len(sections))
        output.append((0 if NO_COLUMNAR else 1) | (2 if LOCAL_DICT else 0) | (4 if DELTA else 0))
        stats = {}
        for name, data in zip(SECTION_NAMES, sections):
            compressed = compress_stream(data)
            stats[name] = {"raw": len(data), "compressed": len(compressed), "coder": compressed[0]}
            output += struct.pack(">QQ", len(data), len(compressed)) + compressed
        return bytes(output), stats


def encode_strings(values, typed=True):
    output = bytearray(varint(len(values)))
    previous = b""
    hex_digits = b"0123456789abcdef"
    for value in values:
        kind = 0
        if typed and not NO_TYPED_STRINGS:
            if len(value) in (40, 64) and all(byte in hex_digits for byte in value):
                kind = 1 if len(value) == 64 else 2
            elif len(value) == 36 and value[23:24] == b"-" and value.lower() == value:
                try:
                    packed = uuid.UUID(value.decode()).bytes
                    kind = 3
                except ValueError:
                    pass
        output.append(kind)
        if kind in (1, 2):
            output += bytes.fromhex(value.decode())
        elif kind == 3:
            output += packed
        else:
            common = 0
            if not NO_FRONT:
                limit = min(len(previous), len(value))
                while common < limit and previous[common] == value[common]:
                    common += 1
            suffix = value[common:]
            output += varint(common) + varint(len(suffix)) + suffix
        previous = value
    return bytes(output)


def decode_strings(data, typed=True):
    count, pos = read_varint(data, 0)
    values = []
    previous = b""
    for _ in range(count):
        kind = data[pos]
        pos += 1
        if kind in (1, 2):
            size = 32 if kind == 1 else 20
            value = data[pos:pos + size].hex().encode()
            pos += size
        elif kind == 3:
            value = str(uuid.UUID(bytes=data[pos:pos + 16])).encode()
            pos += 16
        else:
            common, pos = read_varint(data, pos)
            size, pos = read_varint(data, pos)
            value = previous[:common] + data[pos:pos + size]
            pos += size
        values.append(value)
        previous = value
    return values


def decode_graph(data):
    if data[:4] != b"JCG5":
        raise ValueError("bad JSON graph")
    count = struct.unpack_from(">I", data, 4)[0]
    columnar = bool(data[8] & 1)
    local_dict = bool(data[8] & 2)
    delta_coded = bool(data[8] & 4)
    pos = 9
    sections = []
    for _ in range(count):
        raw_size, compressed_size = struct.unpack_from(">QQ", data, pos)
        pos += 16
        section = decompress_stream(data[pos:pos + compressed_size])
        pos += compressed_size
        if len(section) != raw_size:
            raise ValueError("bad section size")
        sections.append(section)
    roots, tags, payload, schemas_data, keys_data, numbers, short_data, long_data, raw_data = sections
    keys = [value.decode() for value in decode_strings(keys_data, typed=False)]
    short = decode_strings(short_data)
    long = decode_strings(long_data)
    strings = short + long
    number_values = []
    number_pos = 0
    while number_pos < len(numbers):
        kind = numbers[number_pos]
        number_pos += 1
        if kind == 0:
            encoded, number_pos = read_varint(numbers, number_pos)
            number_values.append(-((encoded + 1) // 2) if encoded & 1 else encoded // 2)
        else:
            number_values.append(struct.unpack_from(">d", numbers, number_pos)[0])
            number_pos += 8
    schemas = []
    schema_pos = 0
    while schema_pos < len(schemas_data):
        size, schema_pos = read_varint(schemas_data, schema_pos)
        schema = []
        for _ in range(size):
            key, schema_pos = read_varint(schemas_data, schema_pos)
            schema.append(keys[key])
        schemas.append(schema)
    raw_values = []
    raw_pos = 0
    while raw_pos < len(raw_data):
        size, raw_pos = read_varint(raw_data, raw_pos)
        raw_values.append(raw_data[raw_pos:raw_pos + size])
        raw_pos += size

    payload_pos = 0
    node_payloads = [None] * len(tags)
    position = 0
    while position < len(tags):
        tag = tags[position]
        if tag in (3, 4, 5):
            value, payload_pos = read_varint(payload, payload_pos)
            node_payloads[position] = value
            position += 1
        elif tag == 6 and columnar:
            schema, payload_pos = read_varint(payload, payload_pos)
            row_count, payload_pos = read_varint(payload, payload_pos)
            width, payload_pos = read_varint(payload, payload_pos)
            rows = [[None] * width for _ in range(row_count)]
            for column in range(width):
                if local_dict:
                    size, payload_pos = read_varint(payload, payload_pos)
                    dictionary = []
                    for _ in range(size):
                        item, payload_pos = read_varint(payload, payload_pos)
                        dictionary.append(item)
                    for row in range(row_count):
                        item, payload_pos = read_varint(payload, payload_pos)
                        rows[row][column] = dictionary[item]
                else:
                    previous = 0
                    for row in range(row_count):
                        item, payload_pos = read_varint(payload, payload_pos)
                        if delta_coded:
                            item = previous + (-((item + 1) // 2) if item & 1 else item // 2)
                        rows[row][column] = item
                        previous = item
            for row in range(row_count):
                node_payloads[position + row] = (schema, rows[row])
            position += row_count
        elif tag == 7 and columnar:
            row_count, payload_pos = read_varint(payload, payload_pos)
            width, payload_pos = read_varint(payload, payload_pos)
            rows = [[None] * width for _ in range(row_count)]
            for column in range(width):
                previous = 0
                for row in range(row_count):
                    item, payload_pos = read_varint(payload, payload_pos)
                    if delta_coded:
                        item = previous + (-((item + 1) // 2) if item & 1 else item // 2)
                    rows[row][column] = item
                    previous = item
            for row in range(row_count):
                node_payloads[position + row] = rows[row]
            position += row_count
        elif tag == 6:
            schema, payload_pos = read_varint(payload, payload_pos)
            size, payload_pos = read_varint(payload, payload_pos)
            values = []
            for _ in range(size):
                item, payload_pos = read_varint(payload, payload_pos)
                values.append(item)
            node_payloads[position] = (schema, values)
            position += 1
        elif tag == 7:
            size, payload_pos = read_varint(payload, payload_pos)
            value = []
            for _ in range(size):
                item, payload_pos = read_varint(payload, payload_pos)
                value.append(item)
            node_payloads[position] = value
            position += 1
        else:
            position += 1

    cache = {}
    def build(node):
        if node in cache:
            return cache[node]
        tag = tags[node]
        value = node_payloads[node]
        if tag == 0:
            result = None
        elif tag == 1:
            result = False
        elif tag == 2:
            result = True
        elif tag == 3:
            result = strings[value].decode()
        elif tag in (4, 5):
            result = number_values[value]
        elif tag == 6:
            schema, values = value
            result = {key: build(item) for key, item in zip(schemas[schema], values)}
        elif tag == 7:
            result = [build(item) for item in value]
        else:
            raise ValueError("bad node tag")
        cache[node] = result
        return result

    output = []
    root_pos = 0
    while root_pos < len(roots):
        style = roots[root_pos]
        root_pos += 1
        node, root_pos = read_varint(roots, root_pos)
        output.append(raw_values[node] if style == 255 else dump_json(build(node), style))
    return output


def pack(corpus, store):
    names = sorted(os.listdir(corpus))
    graph = Graph()
    json_hashes = []
    json_bytes = 0
    json_items = []
    passthrough = []
    for name in names:
        data = open(os.path.join(corpus, name), "rb").read()
        try:
            obj = json.loads(data)
        except (json.JSONDecodeError, UnicodeDecodeError):
            passthrough.append((name, len(data)))
            continue
        family = tuple(obj.keys()) if isinstance(obj, dict) else (type(obj).__name__,)
        json_items.append((family, name, data))
        json_bytes += len(data)
    if not HASH_ORDER:
        json_items.sort(key=lambda item: (item[0], item[2]))
    for _, name, data in json_items:
        obj = json.loads(data)
        style = None if RAW_JSON else json_style(obj, data)
        json_hashes.append(name)
        graph.add(data if style is None else obj, style)
    if not HASH_ORDER:
        passthrough.sort(key=lambda item: open(os.path.join(corpus, item[0]), "rb").read(8192))
    json_data, stream_stats = graph.encode()
    block_input = []
    block_raw = 0
    blocks = []
    with open(store, "w+b") as output:
        output.write(b"\0" * HEADER.size)
        json_offset = output.tell()
        output.write(json_data)
        for name, size in passthrough:
            if block_raw + size > RAW_BLOCK_SIZE and block_input:
                write_block(output, block_input, blocks)
                block_input = []
                block_raw = 0
            data = open(os.path.join(corpus, name), "rb").read()
            block_input.append((name, data))
            block_raw += size
        if block_input:
            write_block(output, block_input, blocks)
        index_offset = output.tell()
        for name in json_hashes:
            output.write(bytes.fromhex(name))
        for offset, compressed_size, raw_size, objects in blocks:
            output.write(BLOCK_HEADER.pack(offset, compressed_size, raw_size, len(objects)))
            for name, data in objects:
                output.write(OBJECT_META.pack(bytes.fromhex(name), len(data)))
        output.seek(0)
        output.write(HEADER.pack(MAGIC, json_offset, len(json_data), len(json_hashes), len(blocks), index_offset))
    stats = {
        "json_objects": len(json_hashes),
        "json_raw_bytes": json_bytes,
        "json_section_bytes": len(json_data),
        "json_index_bytes": 32 * len(json_hashes),
        "json_total_bytes": len(json_data) + 32 * len(json_hashes),
        "json_ratio": round(json_bytes / (len(json_data) + 32 * len(json_hashes)), 3) if json_hashes else None,
        "json_streams": stream_stats,
        "other_objects": len(passthrough),
        "block_count": len(blocks),
        "store_bytes": os.path.getsize(store),
        "options": {"no_dedup": NO_DEDUP, "no_record_dedup": NO_RECORD_DEDUP, "no_columnar": NO_COLUMNAR, "local_dict": LOCAL_DICT, "delta": DELTA, "sort_records": SORT_RECORDS, "no_text_split": NO_TEXT_SPLIT, "no_typed_strings": NO_TYPED_STRINGS, "no_front": NO_FRONT, "lex_strings": LEX_STRINGS, "raw_json": RAW_JSON, "hash_order": HASH_ORDER, "block_size": RAW_BLOCK_SIZE},
    }
    stats_path = os.environ.get("JC_STATS")
    if stats_path:
        with open(stats_path, "w") as f:
            json.dump(stats, f, indent=2, sort_keys=True)


def write_block(output, objects, blocks):
    raw = b"".join(data for _, data in objects)
    compressed = zstd.compress(raw, level=22)
    offset = output.tell()
    output.write(compressed)
    blocks.append((offset, len(compressed), len(raw), objects))


def read_index(store):
    with open(store, "rb") as f:
        header = f.read(HEADER.size)
        magic, json_offset, json_size, json_count, block_count, index_offset = HEADER.unpack(header)
        if magic != MAGIC:
            raise ValueError("bad store")
        f.seek(index_offset)
        json_hashes = [f.read(32).hex() for _ in range(json_count)]
        blocks = []
        for _ in range(block_count):
            offset, compressed_size, raw_size, count = BLOCK_HEADER.unpack(f.read(BLOCK_HEADER.size))
            objects = [OBJECT_META.unpack(f.read(OBJECT_META.size)) for _ in range(count)]
            blocks.append((offset, compressed_size, raw_size, objects))
    return json_offset, json_size, json_hashes, blocks


def load_json(store):
    json_offset, json_size, hashes, _ = read_index(store)
    with open(store, "rb") as f:
        f.seek(json_offset)
        values = decode_graph(f.read(json_size))
    return dict(zip(hashes, values))


def iter_other(store, blocks):
    with open(store, "rb") as f:
        for offset, compressed_size, raw_size, objects in blocks:
            f.seek(offset)
            raw = zstd.decompress(f.read(compressed_size))
            if len(raw) != raw_size:
                raise ValueError("bad block size")
            pos = 0
            for digest, size in objects:
                yield digest.hex(), raw[pos:pos + size]
                pos += size


def selected(store, wanted):
    json_offset, json_size, hashes, blocks = read_index(store)
    wanted = set(wanted)
    json_wanted = wanted.intersection(hashes)
    if json_wanted:
        with open(store, "rb") as f:
            f.seek(json_offset)
            values = decode_graph(f.read(json_size))
        for name, data in zip(hashes, values):
            if name in json_wanted:
                yield name, data
    if wanted - json_wanted:
        for name, data in iter_other(store, blocks):
            if name in wanted:
                yield name, data


def main():
    command = sys.argv[1]
    if command == "pack":
        pack(sys.argv[2], sys.argv[3])
    elif command == "unpack":
        json_offset, json_size, hashes, blocks = read_index(sys.argv[2])
        with open(sys.argv[2], "rb") as f:
            f.seek(json_offset)
            values = decode_graph(f.read(json_size))
        for name, data in zip(hashes, values):
            with open(os.path.join(sys.argv[3], name), "wb") as output:
                output.write(data)
        for name, data in iter_other(sys.argv[2], blocks):
            with open(os.path.join(sys.argv[3], name), "wb") as output:
                output.write(data)
    elif command == "getmany":
        wanted = open(sys.argv[3]).read().split()
        for name, data in selected(sys.argv[2], wanted):
            with open(os.path.join(sys.argv[4], name), "wb") as output:
                output.write(data)
    elif command == "get":
        digest = sys.argv[3]
        for name, data in selected(sys.argv[2], (digest,)):
            if name == digest:
                sys.stdout.buffer.write(data)
                return
        raise KeyError(digest)
    elif command == "search":
        query = sys.argv[3].encode()
        json_offset, json_size, hashes, blocks = read_index(sys.argv[2])
        with open(sys.argv[2], "rb") as f:
            f.seek(json_offset)
            values = decode_graph(f.read(json_size))
        for name, data in zip(hashes, values):
            if query in data:
                print(name)
        for name, data in iter_other(sys.argv[2], blocks):
            if query in data:
                print(name)
    else:
        raise SystemExit(2)


if __name__ == "__main__":
    main()
