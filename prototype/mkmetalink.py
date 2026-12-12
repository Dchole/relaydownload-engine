#!/usr/bin/env python3
"""Create a Metalink 4 (RFC 5854) file with a whole-file and per-piece SHA-256.

    python3 mkmetalink.py FILE --url URL [--url URL ...] [--piece-size 1M] [-o FILE.meta4]

Mirrors are listed in the order given (first = highest priority).
"""
import argparse
import hashlib
import os
import re
import sys
from xml.sax.saxutils import escape, quoteattr


def parse_size(text: str) -> int:
    m = re.fullmatch(r"(\d+)([KkMm]?)", text)
    if not m:
        raise argparse.ArgumentTypeError(f"bad size {text!r} (use e.g. 262144, 256K, 1M)")
    return int(m.group(1)) * {"": 1, "k": 1024, "m": 1024 * 1024}[m.group(2).lower()]


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("file")
    ap.add_argument("--url", action="append", required=True, help="mirror URL (repeatable)")
    ap.add_argument("--piece-size", type=parse_size, default=1024 * 1024,
                    help="bytes per piece hash, e.g. 256K or 1M (default 1M)")
    ap.add_argument("--name", help="file name inside the metalink (default: basename)")
    ap.add_argument("-o", "--output", help="output path (default: FILE.meta4)")
    a = ap.parse_args(argv)

    whole = hashlib.sha256()
    pieces = []
    with open(a.file, "rb") as f:
        while chunk := f.read(a.piece_size):
            whole.update(chunk)
            pieces.append(hashlib.sha256(chunk).hexdigest())

    name = a.name or os.path.basename(a.file)
    lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<metalink xmlns="urn:ietf:params:xml:ns:metalink">',
        f"  <file name={quoteattr(name)}>",
        f"    <size>{os.path.getsize(a.file)}</size>",
        f'    <hash type="sha-256">{whole.hexdigest()}</hash>',
        f'    <pieces length="{a.piece_size}" type="sha-256">',
        *[f"      <hash>{h}</hash>" for h in pieces],
        "    </pieces>",
        *[f'    <url priority="{i}">{escape(u)}</url>' for i, u in enumerate(a.url, 1)],
        "  </file>",
        "</metalink>",
        "",
    ]
    out = a.output or a.file + ".meta4"
    with open(out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines))
    print(f"wrote {out}: {len(pieces)} pieces of {a.piece_size} bytes, {len(a.url)} mirror(s)",
          file=sys.stderr)


if __name__ == "__main__":
    main()
