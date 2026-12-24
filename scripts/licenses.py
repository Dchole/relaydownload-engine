#!/usr/bin/env python3
"""Write the licences of every library inside `relay`, for the ready-made downloads.

Usage: scripts/licenses.py OUTPUT TARGET...
"""
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
NAMES = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)", re.I)
RULE = "=" * 78


def packages(target):
    """The packages linked into relay for `target`, by id."""
    out = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version=1", f"--filter-platform={target}"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE,
    ).stdout
    meta = json.loads(out)
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    info = {p["id"]: p for p in meta["packages"]}
    todo = [p["id"] for p in meta["packages"] if p["name"] == "relay-cli"]
    seen = {}
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen[i] = info[i]
        for d in nodes[i]["deps"]:
            if any(k["kind"] is None for k in d["dep_kinds"]):  # not build or dev
                todo.append(d["pkg"])
    return seen


def texts(package):
    folder = pathlib.Path(package["manifest_path"]).parent
    files = [f for f in folder.iterdir() if f.is_file() and NAMES.match(f.name)]
    if package.get("license_file"):
        files.append(folder / package["license_file"])
    found = {}
    for f in files:
        text = f.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip()
        # Some packages hold only the path of a file outside them.
        if len(text) > 100:
            found[text] = True
    return list(found)


def main():
    output, targets = sys.argv[1], sys.argv[2:]
    linked = {}
    for t in targets:
        linked.update(packages(t))
    ours = {"relay-cli", "relay-engine", "relay-manager", "relay-ipc"}
    crates = sorted((p for p in linked.values() if p["name"] not in ours),
                    key=lambda p: (p["name"], p["version"]))
    by_text, without = {}, []
    for p in crates:
        if not p.get("license") and not p.get("license_file"):
            sys.exit(f"{p['name']} {p['version']} has no licence")
        found = texts(p)
        for t in found:
            by_text.setdefault(t, []).append(p)
        if not found:
            without.append(p)

    def line(p):
        return f"{p['name']} {p['version']}"

    out = ["LICENCES OF THE LIBRARIES IN RELAY", "",
           "Relay itself is under the MIT or the Apache 2.0 licence, whichever you prefer:",
           "see LICENSE-MIT and LICENSE-APACHE. It contains the libraries below. The source",
           "of each one is at https://crates.io/crates/NAME/VERSION.", "",
           "It also contains the Rust standard library (MIT or Apache 2.0) and, on Windows,",
           "the MinGW-w64 runtime (https://www.mingw-w64.org).", ""]
    for p in crates:
        out.append(f"  {line(p)}: {p.get('license') or 'see its text below'}")
    if without:
        out += ["", RULE, "These come without a licence text of their own. The full text of the licence",
                "named here is LICENSE-APACHE, or one of those below.", ""]
        for p in without:
            authors = ", ".join(re.sub(r"\s*<[^>]*>", "", a) for a in p["authors"])
            out.append(f"  {line(p)}: {p['license']}" + (f", by {authors}" if authors else "")
                       + (f"\n    {p['repository']}" if p.get("repository") else ""))
    for text, users in sorted(by_text.items(), key=lambda x: line(x[1][0])):
        out += ["", RULE, *(line(p) for p in users), "-" * 78, "", text]
    pathlib.Path(output).write_text("\n".join(out) + "\n", encoding="utf-8")
    print(f"{len(crates)} libraries, {len(by_text)} licence texts, {len(without)} without one")
    for p in without:
        print(f"  no text: {line(p)} ({p['license']})")


main()
