# downloadmanager

A download accelerator in the spirit of IDM and aria2: one file, many connections, from one
server or several mirrors at once. (Working name; the project will be renamed.)

The engine is written in **Rust** (`crates/`). A Python **prototype** (`prototype/`) came first
and is used to try ideas quickly; features are ported to Rust one at a time, each with tests.

## Status

| Feature | Python prototype | Rust engine |
|---|---|---|
| Parallel connections with HTTP `Range` | ✓ | ✓ |
| Dynamic segmentation (idle connections take half of the largest segment) | ✓ | ✓ |
| Preallocated file, each connection writes at its own offset | ✓ | ✓ |
| Pause / resume | ✓ | ✓ |
| Retries with backoff | ✓ | ✓ |
| Single-stream fallback when the server has no `Range` support | ✓ | ✓ |
| Connection reuse (keep-alive, HTTP/2) | — | ✓ |
| Staggered connection start (avoids overflowing small servers' accept queues) | — | ✓ |
| Metalink files (v3 and v4): URL, size, whole-file and piece hashes | ✓ | ✓ |
| Per-piece checksum verification and repair | ✓ | ✓ |
| Whole-file checksum (from a Metalink or `--checksum`) | ✓ | ✓ |
| Multiple mirrors, mirror discovery and verification | ✓ | planned |
| Automatic connection tuning, learned server limits | ✓ | planned |

## Building and using the Rust engine

Needs Rust from [rustup.rs](https://rustup.rs). On Windows the installer also sets up the
Microsoft C++ build tools, which the TLS library needs.

```bash
cargo build --release
```

HTTPS uses rustls with the **aws-lc** crypto library, which supports post-quantum key
exchange (X25519MLKEM768) and uses it with servers that offer it. aws-lc is compiled from C
during the first build, which takes a minute or two. On 64-bit Windows it ships ready-made
assembly code, so NASM is not needed.

If aws-lc will not build on your machine, use the **ring** library instead (no post-quantum
key exchange):

```bash
cargo build --release -p dm --no-default-features --features ring
```

On Windows, if the build stops with `fatal error C1056: cannot update the time date stamp
field`, run it again. Usually antivirus software briefly locked a file the compiler had
just written; excluding the `target` folder from real-time scanning avoids it.

The `dm` program is then in `target/release/` (`dm.exe` on Windows):

```bash
# 8 connections (the default)
target/release/dm https://example.com/file.iso

# 16 connections, chosen output name
target/release/dm -c 16 -o file.iso https://example.com/file.iso
```

With a Metalink file, `dm` checks the download against its hashes. When the Metalink has
piece hashes, every piece is checked as soon as it is on disk, and a damaged piece is fetched
again on its own instead of the whole file. Mirrors listed in the Metalink are not used yet:
`dm` downloads from the best-ranked URL.

```bash
# a Metalink file or URL (recognised by .meta4 or .metalink; -m for other names)
target/release/dm file.iso.meta4
target/release/dm https://example.com/file.iso.meta4

# check the whole file against a known hash
target/release/dm --checksum sha-256=9f86d081884c7d65... https://example.com/file.iso
```

Press Ctrl+C to pause; run the same command again to resume. Progress is kept in
`<file>.part` and `<file>.dmstate` until the download completes.

| Flag | Meaning |
|---|---|
| `-c N` | parallel connections (default 8; 1 = single stream) |
| `-o PATH` | output file (default: the name the server gives, made safe for every OS) |
| `-t SECONDS` | retry a connection that sends nothing for this long (default 30) |
| `-q` | no progress output |
| `-m` | the argument is a Metalink file or URL, whatever its name |
| `--checksum ALGO=HEX` | expected hash of the whole file: `sha-256`, `sha-1` or `md5` |

### Tests

```bash
cargo test
```

The tests start their own small HTTP server, so they need no network access. They check that
many connections produce an identical file, that kept-alive connections carry several requests,
pause and resume, the single-stream fallback, retries when connections drop mid-transfer,
and checksums: damaged pieces are fetched again, a piece that is always damaged ends the download,
a wrong whole-file hash fails it, and pieces left on disk by a paused download are checked on
resume.
`scripts/check.sh` runs everything CI checks (formatting, Clippy, tests, release build; add
`--windows` to also cross-compile for Windows). The GitHub Actions workflow, which runs the
same checks on Linux, Windows and macOS, is currently started by hand only.

### Compared with the prototype

114 MiB from a local server that limits each connection to 2 MB/s (`prototype/testserver.py`),
best of three runs, release build:

| | Time, 16 connections | CPU time |
|---|---|---|
| Python prototype | 4.0 s | 0.48 s |
| Rust `dm` | 4.2 s | 0.32 s |

At these speeds both are limited by the server, so times are close; Rust uses about a third less
CPU. The bigger differences are expected at high speeds and with many downloads at once, which
will be measured properly once there is a test server fast enough to show them.

## Repository layout

```
crates/engine/   the download engine (library), with its tests in crates/engine/tests/
crates/cli/      the `dm` command-line program
prototype/       Python prototype, its test server and Metalink tool (see prototype/README.md)
```

## Roadmap

1. Port the rest of the prototype to Rust: mirrors (several sources at once, discovery,
   dropping mirrors that send damaged pieces), automatic connection tuning.
2. A background service with a local control API, so other programs can add and control downloads.
3. A browser extension that hands downloads to it.
4. A desktop app.
