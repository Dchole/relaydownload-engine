# pydm — Python prototype

The original prototype of the download engine, in pure Python (standard library only). It is
the reference for behaviour while features are ported to the Rust engine in the repository root.

Run the commands below from this `prototype/` folder.

## Features

- **Parallel connections** — splits a file into segments and downloads them at once with HTTP `Range` requests.
- **Dynamic segmentation** — a connection that finishes takes half of the largest remaining segment, so the end of a download never stalls on one slow piece.
- **Automatic connection tuning** (default) — each mirror starts with 4 connections. They double while doubling adds at least 15% speed, are trimmed by a quarter while fewer keep the same speed, and every 10 s a few more are tried in case conditions changed. A server that answers `429`/`503` to extra connections has its limit learned (never below what it has actually served at once) instead of being treated as broken.
- **Multi-source downloads** — pieces of one file come from several mirrors at the same time.
- **Automatic mirror discovery** — reads Metalink files (RFC 5854) and mirrors advertised by servers in `Link: rel=duplicate` headers (RFC 6249).
- **Mirror verification** — each mirror must match the reference size and pass byte spot-checks (start, middle, end) before it is used; the whole file is checked against a SHA-256 when the Metalink or a `Digest` header provides one.
- **Failover** — a mirror that keeps failing is dropped and its connections move to the others.
- **Per-piece verification** — when a Metalink lists piece hashes (SHA-256, SHA-1 or MD5; Metalink 4 and 3), every piece is hashed as soon as it is complete. A bad piece is re-downloaded from a *different* mirror, and a mirror that keeps sending bad pieces is dropped. Blame for a piece that mixed data from several mirrors is shared between them, so a good mirror isn't dropped because of a bad neighbour. Verified pieces are remembered across pause/resume, and unverified pieces already on disk are re-checked when a download resumes.
- **Pause / resume** — Ctrl+C saves progress to a `.pydm` file; run the same command again to continue.
- **Fallback** — servers without `Range` support are downloaded over a single connection.

## Usage

```bash
# connections tuned automatically (the default); -v shows each decision
python3 pydm.py https://example.com/file.iso

# a fixed number of connections per server
python3 pydm.py -c 8 https://example.com/file.iso

# several mirrors of the same file
python3 pydm.py https://mirror-a.example/file.iso https://mirror-b.example/file.iso

# a Metalink file (local path or URL)
python3 pydm.py file.meta4
```

### Making a Metalink

`mkmetalink.py` writes a Metalink 4 file with a whole-file SHA-256, per-piece SHA-256 hashes, and your mirrors in priority order:

```bash
python3 mkmetalink.py file.iso --url https://mirror-a.example/file.iso \
    --url https://mirror-b.example/file.iso --piece-size 1M
```

Options:

| Flag | Meaning |
|---|---|
| `-c N` or `-c auto` | connections per server, or tune automatically (default `auto`) |
| `--max-per-server N` | upper limit per server when tuning (default 16) |
| `--max-connections N` | total cap across all mirrors (default 32) |
| `-v` | show connection-tuning decisions |
| `-m FILE_OR_URL` | Metalink listing mirrors and checksum |
| `--no-discover` | ignore mirrors advertised by the server |
| `-o PATH` | output file |
| `-q` | quiet |

## Quick test on Windows (PowerShell)

From the `prototype` folder. Needs Python 3.9+ (`python --version`; install from python.org or `winget install Python.Python.3.12`).
The test file lives in its own folder so the download doesn't overwrite the file being served.

```powershell
mkdir testdata
python -c "import os; open('testdata/big.bin','wb').write(os.urandom(40_000_000))"

# terminal 1: a local server capped at 2 MB/s per connection
python testserver.py testdata\big.bin --port 8801 --rate 2

# terminal 2: compare 1 connection with 8
python pydm.py -c 1 -o one.bin http://127.0.0.1:8801/big.bin
python pydm.py -c 8 -o eight.bin http://127.0.0.1:8801/big.bin
Get-FileHash testdata\big.bin, one.bin, eight.bin
```

## Testing locally

`testserver.py` serves a file with `Range` support and a **per-connection speed cap**, which is
the situation where multi-connection downloads win. It can also advertise mirrors and a checksum,
and `--corrupt-at OFFSET` flips single bytes to act as a subtly broken mirror. `--total-rate`
caps the whole server's bandwidth and `--max-conns` answers `503` beyond a number of connections.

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

Connection tuning on a 114 MiB file, against four kinds of server:

| Server | Fixed connections | Auto |
|---|---|---|
| 1 MB/s per connection, 12 MB/s total | `-c 4`: 30.6 s, `-c 16`: 10.0 s | 12.0 s, settled on **12** |
| 1 MB/s per connection, no total cap | `-c 8`: 15.3 s | 9.8 s, at the **16** maximum |
| No per-connection cap, 25 MB/s total | `-c 16`: 5.0 s | 5.0 s, with only **4** |
| 1 MB/s per connection, max 6 connections | `-c 4`: 30.6 s, `-c 16`: 21.0 s | 21.5 s, learned the limit of **6** |

Auto is never far from the best fixed setting, without having to know it in advance. The
searching costs a second or two, which matters most on short downloads.

A mirror that flips a few bytes mid-file passes the spot-checks. With only a whole-file hash the
corruption is found after the whole download and the file is thrown away; with piece hashes the
bad pieces are caught as they finish, re-fetched from the good mirror, and the download succeeds:

```bash
python3 testserver.py big.bin --port 8811
python3 testserver.py big.bin --port 8812 --corrupt-at 3000000 --corrupt-at 27000000
python3 mkmetalink.py big.bin --url http://127.0.0.1:8811/big.bin --url http://127.0.0.1:8812/big.bin
python3 pydm.py -c 4 big.bin.meta4
```
## Known limitations

- Without a Metalink (or a `Digest` header), mirror spot-checks are a sample, not proof that the whole file matches.
- No searching the internet for mirrors yet; only mirrors the site lists are used.
- Tuning decisions use one-second measurements, so on very noisy links they may be less steady than on the test server.
