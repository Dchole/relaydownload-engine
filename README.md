# pydm

A multi-connection, multi-source download accelerator, in the spirit of IDM and aria2.
Prototype in pure Python (standard library only).

## Features

- **Parallel connections** — splits a file into segments and downloads them at once with HTTP `Range` requests.
- **Dynamic segmentation** — a connection that finishes takes half of the largest remaining segment, so the end of a download never stalls on one slow piece.
- **Multi-source downloads** — pieces of one file come from several mirrors at the same time.
- **Automatic mirror discovery** — reads Metalink files (RFC 5854) and mirrors advertised by servers in `Link: rel=duplicate` headers (RFC 6249).
- **Mirror verification** — each mirror must match the reference size and pass byte spot-checks (start, middle, end) before it is used; the whole file is checked against a SHA-256 when the Metalink or a `Digest` header provides one.
- **Failover** — a mirror that keeps failing is dropped and its connections move to the others.
- **Pause / resume** — Ctrl+C saves progress to a `.pydm` file; run the same command again to continue.
- **Fallback** — servers without `Range` support are downloaded over a single connection.

## Usage

```bash
# 8 connections to one server (the default)
python3 pydm.py https://example.com/file.iso

# several mirrors of the same file
python3 pydm.py https://mirror-a.example/file.iso https://mirror-b.example/file.iso

# a Metalink file (local path or URL)
python3 pydm.py file.meta4
```

Options:

| Flag | Meaning |
|---|---|
| `-c N` | connections per server (default 8) |
| `--max-connections N` | total cap across all mirrors (default 32) |
| `-m FILE_OR_URL` | Metalink listing mirrors and checksum |
| `--no-discover` | ignore mirrors advertised by the server |
| `-o PATH` | output file |
| `-q` | quiet |

## Testing locally

`testserver.py` serves a file with `Range` support and a **per-connection speed cap**, which is
the situation where multi-connection downloads win. It can also advertise mirrors and a checksum.

```bash
head -c 40000000 /dev/urandom > big.bin
python3 testserver.py big.bin --port 8801 --rate 2 --digest \
    --link http://127.0.0.1:8802/big.bin
python3 testserver.py big.bin --port 8802 --rate 2
python3 pydm.py -c 4 http://127.0.0.1:8801/big.bin
```

Results on a 38 MiB file with servers capped at 2 MB/s per connection:

| Setup | Time |
|---|---|
| 1 connection | 20.0 s |
| 8 connections, one server | 2.5 s |
| 4 connections, one server | 5.0 s |
| 4 connections × 3 auto-discovered mirrors | 1.76 s |

## Known limitations

- Without a published checksum, mirror spot-checks are a sample, not proof that the whole file matches.
- Per-piece Metalink hashes are not used yet.
- No searching the internet for mirrors yet; only mirrors the site lists are used.
- Connection counts are fixed rather than tuned to each server's speed.
