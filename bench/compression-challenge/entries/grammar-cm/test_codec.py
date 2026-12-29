"""Small synthetic roundtrip independent of the private corpus."""

import base64
import hashlib
import io
import tempfile
import unittest
import zipfile
from pathlib import Path

from codec import contains, directory, open_reader, pack
from unwrap import unwrap


class FieldsTest(unittest.TestCase):
    def test_cross_block_reference_and_zip(self):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as archive:
            archive.writestr("member", b"f" * 64 + b"\n" * 100)
        encoded = base64.b64encode(buf.getvalue())
        self.assertIn(b"\0", unwrap(encoded))
        target = b"f" * 64 + b"face" * 10 + b"\n" + "☀".encode()
        digest = hashlib.sha256(target).hexdigest().encode()
        docs = [
            b"",
            target,
            b'["' + digest + b'","' + encoded + b'"]',
            b"0" * 8 + b"-1111-2222-3333-444444444444",
        ]
        with tempfile.TemporaryDirectory() as folder:
            for d in docs:
                (Path(folder) / hashlib.sha256(d).hexdigest()).write_bytes(d)
            db = pack(folder, ":memory:", False)
            rows = directory(db)
            get, _ = open_reader(db, rows)
            self.assertCountEqual(docs, [get(i) for i in range(len(rows))])
            db.close()
        self.assertTrue(contains(target, b"ce\n", {}))
        self.assertFalse(contains(target, b"missing", {}))
        self.assertTrue(contains(b"", b"", {}))
