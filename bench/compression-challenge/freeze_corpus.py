#!/usr/bin/env python3
"""Freeze a directory of content-addressed blobs into a benchmark corpus.

Copies every UTF-8 text file (no NUL bytes) to DEST/<sha256>, so each file's
name is the SHA-256 of its bytes. Also writes DEST-small with every 20th file.
The corpus stays on this machine: never commit or upload it.
"""
import hashlib, os, shutil, sys

def main(src, dest):
    os.makedirs(dest, exist_ok=True)
    small = dest.rstrip("/") + "-small"
    os.makedirs(small, exist_ok=True)
    kept = []
    for root, _dirs, files in os.walk(src):
        for name in sorted(files):
            path = os.path.join(root, name)
            try:
                data = open(path, "rb").read()
            except OSError:
                continue
            if b"\0" in data:
                continue
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                continue
            digest = hashlib.sha256(data).hexdigest()
            out = os.path.join(dest, digest)
            if not os.path.exists(out):
                shutil.copyfile(path, out)
            kept.append((digest, len(data)))
    kept.sort()
    for i, (digest, _n) in enumerate(kept):
        if i % 20 == 0:
            out = os.path.join(small, digest)
            if not os.path.exists(out):
                shutil.copyfile(os.path.join(dest, digest), out)
    print(f"{len(kept)} objects, {sum(n for _d, n in kept)} bytes -> {dest}")

if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
