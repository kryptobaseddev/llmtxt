"""Small synthetic roundtrip independent of the private corpus."""

import base64
import hashlib
import io
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import derive
import versions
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

    def test_git_dictionary_and_sha_guard(self):
        # Emulate the batch wire protocol without writing a repository.
        shared = b"a" * 40
        external = shared + b"\nshared history for a test dictionary\n"
        digest = hashlib.sha256(external).digest()
        oid = b"\x12" * 20
        local = shared + b" " + digest.hex().encode()
        with (
            tempfile.TemporaryDirectory() as folder,
            patch("derive.subprocess.Popen") as popen,
        ):
            for data in (local, external):
                (Path(folder) / hashlib.sha256(data).hexdigest()).write_bytes(data)
            process = popen.return_value.__enter__.return_value
            process.wait.return_value = 0
            line = f"{oid.hex()} blob {len(external)}\n".encode() + external + b"\n"
            process.stdout = io.BytesIO(line * 3)
            with patch(
                "derive.mapping", return_value={digest.hex(): (oid, len(external))}
            ):
                db = pack(folder, ":memory:", False, project=True)
            refs = derive.references(db)
            self.assertEqual(refs, [(digest, oid)])
            self.assertEqual(
                db.execute("SELECT sum(length(entries)) FROM identifiers").fetchone()[
                    0
                ],
                0,
            )
            with derive.batch() as read:
                get, _ = open_reader(db, directory(db, refs), refs, read)
                self.assertEqual(get(0), external)
                self.assertEqual(get(1), local)
                self.assertEqual(process.stdout.tell(), 2 * len(line))
                with self.assertRaisesRegex(ValueError, "SHA-256"):
                    read(bytes(32), oid)
            db.close()

    def test_global_lines(self):
        common = b"\n".join(str(i).encode() for i in range(150))
        docs = [common + b"\n", b"\n" + common, common + b"\n149\n", b""]
        with tempfile.TemporaryDirectory() as folder:
            for data in docs:
                (Path(folder) / hashlib.sha256(data).hexdigest()).write_bytes(data)
            db = versions.pack(folder, ":memory:")
        rows, get = versions.open_reader(db)
        self.assertCountEqual(docs, [get(i) for i in range(len(rows))])
        db.close()
