#!/usr/bin/env python3
"""Freeze every version of every Markdown file in a git repository's history.

    freeze_git_history.py <repo> <dest> [ext ...]      (default extensions: .md .mdx)

Writes each distinct blob to DEST/<sha256> and a manifest DEST.manifest.tsv
(sha256, git blob id, size, first path seen). This is the version-dense
counterpart to a blob-store snapshot: what a documentation store holds when it
keeps every edit. Reads the repository only.
"""
import hashlib, os, subprocess, sys, threading


def main(repo, dest, exts):
    os.makedirs(dest, exist_ok=True)
    listing = subprocess.run(["git", "-C", repo, "rev-list", "--objects", "--all"],
                             capture_output=True, check=True).stdout.decode("utf-8", "replace")
    paths = {}
    for line in listing.splitlines():
        oid, _, path = line.partition(" ")
        if path and os.path.splitext(path)[1].lower() in exts:
            paths.setdefault(oid, path)
    oids = sorted(paths)
    proc = subprocess.Popen(["git", "-C", repo, "cat-file", "--batch"],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def feed():
        proc.stdin.write(("\n".join(oids) + "\n").encode())
        proc.stdin.close()

    threading.Thread(target=feed, daemon=True).start()
    kept, total, rows = 0, 0, []
    for oid in oids:
        header = proc.stdout.readline().split()
        if len(header) != 3 or header[1] != b"blob":
            continue
        data = proc.stdout.read(int(header[2]))
        proc.stdout.read(1)
        if not data or b"\0" in data:
            continue
        try:
            data.decode("utf-8")
        except UnicodeDecodeError:
            continue
        digest = hashlib.sha256(data).hexdigest()
        out = os.path.join(dest, digest)
        if not os.path.exists(out):
            with open(out, "wb") as f:
                f.write(data)
            kept += 1
            total += len(data)
            rows.append(f"{digest}\t{oid}\t{len(data)}\t{paths[oid]}\n")
    with open(dest.rstrip("/") + ".manifest.tsv", "w") as f:
        f.writelines(sorted(rows))
    print(f"{kept} objects, {total} bytes -> {dest}")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], set(sys.argv[3:]) or {".md", ".mdx"})
