#!/usr/bin/env python3
"""Compression challenge harness. Python 3 standard library only.

    harness.py --codec ./codec --corpus ~/.cache/llmtxt-bench/corpus-v1 [--asset PATH ...] [--json out.json]

The codec is one executable with these subcommands (exit 0 on success):

    codec pack    <corpus_dir> <store>           build the store (a file or a directory)
    codec unpack  <store> <out_dir>              write every object to out_dir/<sha256>
    codec getmany <store> <hashes_file> <out_dir> write the listed objects to out_dir/<sha256>
    codec get     <store> <sha256>               write one object to stdout
    codec search  <store> <literal>              optional: print the sha256 of every object
                                                 that contains the literal bytes, one per line

Score = corpus bytes / (store bytes + bytes of every --asset). An asset is
anything the decoder needs that is not source code or a public package:
trained dictionaries, model weights, lookup tables. Hiding corpus data in an
undeclared asset disqualifies the entry.
"""
import argparse, hashlib, json, os, random, shutil, subprocess, sys, tempfile, time


def sha_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def tree_size(path):
    if os.path.isfile(path):
        return os.path.getsize(path)
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            total += os.path.getsize(os.path.join(root, name))
    return total


def timed(cmd, **kw):
    start = time.perf_counter()
    proc = subprocess.run(cmd, **kw)
    return proc, time.perf_counter() - start


def pct(values, p):
    values = sorted(values)
    return values[int((len(values) - 1) * p)]


def pick_queries(corpus, names, rng, count):
    """Literal lines of 16 to 48 bytes drawn from random objects."""
    queries = []
    tries = 0
    while len(queries) < count and tries < count * 50:
        tries += 1
        data = open(os.path.join(corpus, rng.choice(names)), "rb").read()
        lines = [l.strip() for l in data.split(b"\n")]
        lines = [l for l in lines if 16 <= len(l) <= 48 and l.isascii() and b"\r" not in l]
        if lines:
            q = rng.choice(lines)
            if q not in queries:
                queries.append(q)
    return queries


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--codec", required=True)
    ap.add_argument("--corpus", required=True)
    ap.add_argument("--asset", action="append", default=[])
    ap.add_argument("--json")
    ap.add_argument("--gets", type=int, default=300)
    ap.add_argument("--queries", type=int, default=20)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    codec = os.path.abspath(args.codec)
    corpus = os.path.abspath(os.path.expanduser(args.corpus))
    names = sorted(os.listdir(corpus))
    raw = sum(os.path.getsize(os.path.join(corpus, n)) for n in names)
    rng = random.Random(1)
    work = tempfile.mkdtemp(prefix="llmtxt-bench-")
    store = os.path.join(work, "store")
    result = {"codec": args.codec, "objects": len(names), "raw_bytes": raw, "lossless": False}

    def fail(why):
        result["failed"] = why
        print(json.dumps(result, indent=2))
        if args.json:
            json.dump(result, open(args.json, "w"), indent=2)
        sys.exit(1)

    try:
        proc, secs = timed([codec, "pack", corpus, store])
        if proc.returncode != 0 or not os.path.exists(store):
            fail("pack failed")
        result["pack_seconds"] = round(secs, 2)
        store_bytes = tree_size(store)
        asset_bytes = sum(tree_size(a) for a in args.asset)
        result.update(store_bytes=store_bytes, asset_bytes=asset_bytes,
                      ratio=round(raw / (store_bytes + asset_bytes), 2),
                      ratio_store_only=round(raw / store_bytes, 2))
        with open(store, "rb") if os.path.isfile(store) else open(os.devnull, "rb") as f:
            result["sqlite_store"] = f.read(16) == b"SQLite format 3\0"

        out = os.path.join(work, "unpack")
        os.makedirs(out)
        proc, secs = timed([codec, "unpack", store, out])
        if proc.returncode != 0:
            fail("unpack failed")
        result["unpack_seconds"] = round(secs, 2)
        got = sorted(os.listdir(out))
        if got != names:
            fail(f"unpack returned {len(got)} objects, expected {len(names)}")
        for n in names:
            if sha_file(os.path.join(out, n)) != n:
                fail(f"object {n} does not match its SHA-256")
        result["lossless"] = True
        shutil.rmtree(out)

        sample = rng.sample(names, min(args.gets, len(names)))
        listing = os.path.join(work, "hashes.txt")
        open(listing, "w").write("\n".join(sample) + "\n")
        out = os.path.join(work, "getmany")
        os.makedirs(out)
        proc, secs = timed([codec, "getmany", store, listing, out])
        if proc.returncode != 0:
            fail("getmany failed")
        for n in sample:
            if sha_file(os.path.join(out, n)) != n:
                fail(f"getmany object {n} does not match")
        result["warm_get_ms_avg"] = round(secs * 1000 / len(sample), 3)

        cold = []
        for n in sample[:20]:
            proc, secs = timed([codec, "get", store, n], stdout=subprocess.PIPE)
            if proc.returncode != 0 or hashlib.sha256(proc.stdout).hexdigest() != n:
                fail(f"get {n} failed")
            cold.append(secs * 1000)
        result["cold_get_ms_p50"] = round(pct(cold, 0.5), 2)
        result["cold_get_ms_max"] = round(max(cold), 2)

        queries = pick_queries(corpus, names, rng, args.queries)
        truth = {q: set() for q in queries}
        for n in names:
            data = open(os.path.join(corpus, n), "rb").read()
            for q in queries:
                if q in data:
                    truth[q].add(n)
        times, wrong, supported = [], 0, True
        for q in queries:
            proc, secs = timed([codec, "search", store, q.decode("ascii")], stdout=subprocess.PIPE)
            if proc.returncode != 0:
                supported = False
                break
            hits = set(proc.stdout.decode().split())
            wrong += hits != truth[q]
            times.append(secs * 1000)
        if supported:
            result.update(search_queries=len(queries), search_wrong=wrong,
                          search_ms_p50=round(pct(times, 0.5), 2), search_ms_max=round(max(times), 2))
        else:
            result["search_supported"] = False
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            result["work_dir"] = work

    print(json.dumps(result, indent=2))
    if args.json:
        json.dump(result, open(args.json, "w"), indent=2)


if __name__ == "__main__":
    main()
