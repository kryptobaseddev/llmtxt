#!/usr/bin/env python3
"""Reference codec: stores every object unchanged. Ratio 1.0. Proves the harness.

Set LLMTXT_BENCH_CORRUPT=1 to flip one byte on unpack; the harness must reject it.
"""
import os, shutil, sys

def main():
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "pack":
        shutil.copytree(args[0], args[1])
    elif cmd == "unpack":
        names = sorted(os.listdir(args[0]))
        for i, n in enumerate(names):
            data = open(os.path.join(args[0], n), "rb").read()
            if i == 0 and data and os.environ.get("LLMTXT_BENCH_CORRUPT"):
                data = bytes([data[0] ^ 1]) + data[1:]
            open(os.path.join(args[1], n), "wb").write(data)
    elif cmd == "getmany":
        for n in open(args[1]).read().split():
            shutil.copyfile(os.path.join(args[0], n), os.path.join(args[2], n))
    elif cmd == "get":
        sys.stdout.buffer.write(open(os.path.join(args[0], args[1]), "rb").read())
    elif cmd == "search":
        q = args[1].encode()
        for n in sorted(os.listdir(args[0])):
            if q in open(os.path.join(args[0], n), "rb").read():
                print(n)
    else:
        sys.exit(2)

if __name__ == "__main__":
    main()
