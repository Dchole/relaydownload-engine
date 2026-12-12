#!/usr/bin/env python3
"""pydm - a small multi-connection, multi-source download accelerator.

Techniques:
  * Parallel HTTP Range requests (N connections per server).
  * Multi-source: pieces of one file come from several mirrors at once.
  * Mirror discovery: Metalink files (RFC 5854) and Metalink/HTTP response
    headers (RFC 6249: `Link: <...>; rel=duplicate`, `Digest: SHA-256=...`).
  * Mirror verification: size check + byte spot-checks against a reference
    before a mirror is trusted, and a whole-file SHA-256 check when known.
  * Failover: a mirror that keeps failing is dropped and its connections
    move to the remaining mirrors.
  * Per-piece verification: with Metalink piece hashes, every piece is hashed
    as soon as it is complete; a bad piece is re-downloaded from a different
    mirror, and a mirror that keeps sending bad pieces is dropped.
  * Dynamic segmentation: a connection that finishes steals half of the
    largest remaining segment, so the tail of the download never stalls.
  * Automatic connection tuning: per mirror, connections double while that
    adds speed, are trimmed while fewer keep the same speed, and stay under
    any limit the server signals with 429/503.
  * Preallocated output file; each worker pwrite()s at its own offset.
  * Resumable: segment progress is checkpointed to a .pydm sidecar file.
  * Falls back to a single stream when no source supports Range.

Standard library only.
"""
from __future__ import annotations

import argparse
import base64
import concurrent.futures as cf
import hashlib
import json
import os
import re
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET

CHUNK = 64 * 1024               # bytes per read()
MIN_SPLIT = 512 * 1024          # don't steal segments smaller than 2*this
CHECKPOINT_EVERY = 1.0          # seconds between state saves
MAX_RETRIES = 5                 # per segment
SOURCE_MAX_FAILURES = 3         # consecutive failures before a mirror is dropped
SOURCE_MAX_BAD_PIECES = 3       # corrupt pieces before a mirror is dropped
MAX_PIECE_FAILURES = 5          # give up if one piece fails verification this often

# Automatic connection tuning (per mirror).
AUTO_START = 4                  # connections each mirror starts with
AUTO_SETTLE = 0.3               # seconds to let new/closed connections settle before measuring
AUTO_RAMP_WINDOW = 0.5          # seconds measured per ramp-up decision (big, easy-to-see gains)
AUTO_WINDOW = 1.0               # seconds measured per trim/steady decision (5-10% differences)
AUTO_RAMP_GAIN = 0.15           # keep doubling while a doubling adds at least 15% speed
AUTO_TRIM_KEEP = 0.95           # drop 25% of connections if speed stays within 5%
AUTO_PROBE_GAIN = 0.10          # in steady state, a probe must add 10% to be kept
AUTO_REPROBE = 10.0             # seconds between steady-state probes for more speed
AUTO_FREEZE = 1.5               # stop re-tuning when the rest would take less than this
SPOT_BYTES = 16 * 1024          # bytes compared per spot-check
UA = "pydm/0.4"


# --------------------------------------------------------------------------- #
# Positional file I/O. os.pwrite/os.pread are Unix-only; on Windows, emulate
# them with seek + read/write under a lock (the fd's offset is shared).
# --------------------------------------------------------------------------- #
if hasattr(os, "pwrite") and hasattr(os, "pread"):
    def write_at(fd: int, data: bytes, offset: int):
        view = memoryview(data)
        while view:
            n = os.pwrite(fd, view, offset)
            view, offset = view[n:], offset + n

    def read_at(fd: int, length: int, offset: int) -> bytes:
        parts = []
        while length > 0:
            b = os.pread(fd, length, offset)
            if not b:
                break
            parts.append(b)
            length, offset = length - len(b), offset + len(b)
        return b"".join(parts)
else:
    _seek_lock = threading.Lock()

    def write_at(fd: int, data: bytes, offset: int):
        with _seek_lock:
            os.lseek(fd, offset, os.SEEK_SET)
            view = memoryview(data)
            while view:
                view = view[os.write(fd, view):]

    def read_at(fd: int, length: int, offset: int) -> bytes:
        with _seek_lock:
            os.lseek(fd, offset, os.SEEK_SET)
            parts = []
            while length > 0:
                b = os.read(fd, length)
                if not b:
                    break
                parts.append(b)
                length -= len(b)
            return b"".join(parts)

# Windows opens files in text mode unless told otherwise, which mangles bytes.
O_BINARY = getattr(os, "O_BINARY", 0)


# --------------------------------------------------------------------------- #
# Probing
# --------------------------------------------------------------------------- #
class Info:
    def __init__(self, url, size, ranges, filename, validator, mirrors=(), sha256=None):
        self.url = url              # final URL after redirects
        self.size = size            # int or None
        self.ranges = ranges        # server honours Range?
        self.filename = filename
        self.validator = validator  # ETag / Last-Modified, used on resume
        self.mirrors = list(mirrors)  # from Link: rel=duplicate
        self.sha256 = sha256        # hex, from Digest header


def _filename_from(resp, url):
    cd = resp.headers.get("Content-Disposition", "")
    m = re.search(r"filename\*=UTF-8''([^;]+)", cd) or re.search(r'filename="?([^";]+)"?', cd)
    if m:
        return os.path.basename(urllib.parse.unquote(m.group(1)))
    name = os.path.basename(urllib.parse.urlparse(url).path)
    return urllib.parse.unquote(name) or "download.bin"


def _parse_links(headers, base):
    """RFC 6249: Link: <url>; rel=duplicate; pri=N  ->  mirror URLs by priority."""
    found = []
    for value in headers.get_all("Link") or []:
        for m in re.finditer(r"<([^>]+)>((?:\s*;\s*[^;,]+)*)", value):
            params = dict(
                (k.strip().lower(), v.strip().strip('"'))
                for k, _, v in (p.partition("=") for p in m.group(2).split(";") if p.strip()))
            if "duplicate" in params.get("rel", "").split():
                pri = int(params["pri"]) if params.get("pri", "").isdigit() else 999999
                found.append((pri, urllib.parse.urljoin(base, m.group(1))))
    return [u for _, u in sorted(found)]


def _parse_digest(headers):
    """RFC 3230 Digest: SHA-256=<base64>  ->  hex string."""
    for part in (headers.get("Digest") or "").split(","):
        alg, _, val = part.strip().partition("=")
        if alg.lower() == "sha-256" and val:
            try:
                return base64.b64decode(val).hex()
            except ValueError:
                pass
    return None


def probe(url: str, timeout: float) -> Info:
    """Ask for byte 0 only: a 206 reply tells us size + Range support."""
    req = urllib.request.Request(url, headers={
        "Range": "bytes=0-0", "User-Agent": UA, "Want-Digest": "SHA-256"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        final = r.geturl()
        validator = r.headers.get("ETag") or r.headers.get("Last-Modified")
        name = _filename_from(r, final)
        mirrors, sha = _parse_links(r.headers, final), _parse_digest(r.headers)
        if r.status == 206:
            m = re.match(r"bytes \d+-\d+/(\d+)", r.headers.get("Content-Range", ""))
            size = int(m.group(1)) if m else None
            return Info(final, size, size is not None, name, validator, mirrors, sha)
        cl = r.headers.get("Content-Length")
        return Info(final, int(cl) if cl else None, False, name, validator, mirrors, sha)


def fetch_range(url: str, start: int, length: int, timeout: float) -> bytes:
    req = urllib.request.Request(url, headers={
        "Range": f"bytes={start}-{start + length - 1}", "User-Agent": UA})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        if r.status != 206:
            raise IOError(f"HTTP {r.status} instead of 206")
        return r.read(length)


# --------------------------------------------------------------------------- #
# Metalink (RFC 5854, and the older v3 format)
# --------------------------------------------------------------------------- #
class Pieces:
    """Per-piece checksums: piece i covers bytes [i*length, (i+1)*length)."""

    def __init__(self, algorithm: str, length: int, hashes: list[str]):
        self.algorithm = algorithm      # hashlib name, e.g. "sha256"
        self.length = length
        self.hashes = hashes

    def bounds(self, i: int, size: int):
        start = i * self.length
        return start, min(start + self.length, size)

    def size_of(self, i: int, size: int) -> int:
        start, end = self.bounds(i, size)
        return end - start


class Metalink:
    def __init__(self, name, size, sha256, urls, pieces=None):
        self.name, self.size, self.sha256, self.urls = name, size, sha256, urls
        self.pieces: Pieces | None = pieces


# Metalink hash type -> hashlib name, strongest first.
PIECE_ALGORITHMS = {"sha-256": "sha256", "sha256": "sha256", "sha-1": "sha1", "sha1": "sha1",
                    "md5": "md5"}
_ALGO_RANK = ["sha256", "sha1", "md5"]


def parse_metalink(data: bytes) -> Metalink:
    root = ET.fromstring(data)

    def local(tag):
        return tag.rsplit("}", 1)[-1]

    file_el = next((e for e in root.iter() if local(e.tag) == "file"), None)
    if file_el is None:
        raise ValueError("metalink has no <file>")
    size, sha, urls, piece_sets = None, None, [], []
    parent = {c: p for p in file_el.iter() for c in p}
    for e in file_el.iter():
        t = local(e.tag)
        if t == "size" and e.text:
            size = int(e.text.strip())
        elif t == "hash" and (e.get("type") or "").lower() in ("sha-256", "sha256") and e.text:
            if local(parent.get(e, file_el).tag) != "pieces":     # skip per-piece hashes
                sha = e.text.strip().lower()
        elif t == "pieces":
            algo = PIECE_ALGORITHMS.get((e.get("type") or "").lower())
            length = e.get("length")
            if algo and length and length.isdigit() and int(length) > 0:
                hashes = [h for h in e if local(h.tag) == "hash" and h.text]
                # v3 numbers its hashes with piece="N"; v4 relies on document order
                if all((h.get("piece") or "").isdigit() for h in hashes):
                    hashes.sort(key=lambda h: int(h.get("piece")))
                piece_sets.append(Pieces(algo, int(length),
                                         [h.text.strip().lower() for h in hashes]))
        elif t == "url" and e.text and e.text.strip().startswith(("http://", "https://")):
            pri = e.get("priority") or e.get("preference")
            # v4: lower priority = better; v3 "preference": higher = better
            key = int(pri) if pri and pri.isdigit() else 999999
            if e.get("preference"):
                key = -key
            urls.append((key, e.text.strip()))

    pieces = None
    if size is not None:
        valid = [p for p in piece_sets if len(p.hashes) == -(-size // p.length)]
        valid.sort(key=lambda p: _ALGO_RANK.index(p.algorithm))
        pieces = valid[0] if valid else None
    return Metalink(file_el.get("name"), size, sha, [u for _, u in sorted(urls)], pieces)


def load_metalink(src: str, timeout: float) -> Metalink:
    if re.match(r"https?://", src):
        req = urllib.request.Request(src, headers={"User-Agent": UA})
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return parse_metalink(r.read(4 * 1024 * 1024))
    with open(src, "rb") as f:
        return parse_metalink(f.read())


# --------------------------------------------------------------------------- #
# Mirror verification
# --------------------------------------------------------------------------- #
def select_sources(candidates: list[str], timeout: float, expected_size, log):
    """Probe every candidate; keep those serving the same file as the reference.

    Returns (reference Info, [usable urls]).  The reference is the first
    candidate that answers and supports Range.  Other mirrors must match its
    size (and the metalink size if given) and pass byte spot-checks.
    """
    with cf.ThreadPoolExecutor(max_workers=min(16, len(candidates))) as ex:
        futs = {u: ex.submit(probe, u, timeout) for u in candidates}
        infos = {}
        for u in candidates:
            try:
                infos[u] = futs[u].result()
            except Exception as e:  # noqa: BLE001
                log(f"  ✗ {u}  unreachable ({e})")

    ref = next((infos[u] for u in candidates if u in infos and infos[u].ranges), None)
    if ref is None:
        first = next((infos[u] for u in candidates if u in infos), None)
        if first is None:
            raise IOError("no source could be reached")
        return first, [first.url]
    if expected_size is not None and ref.size != expected_size:
        raise IOError(f"reference size {ref.size} != metalink size {expected_size}")

    offsets = sorted({0, max(0, ref.size // 2 - SPOT_BYTES // 2), max(0, ref.size - SPOT_BYTES)})
    length = min(SPOT_BYTES, ref.size)
    ref_samples = {o: fetch_range(ref.url, o, min(length, ref.size - o), timeout) for o in offsets}

    def check(u):
        info = infos[u]
        if info is ref:
            return None
        if not info.ranges:
            return "no Range support"
        if info.size != ref.size:
            return f"size {info.size} != {ref.size}"
        for o, want in ref_samples.items():
            if fetch_range(info.url, o, len(want), timeout) != want:
                return f"content differs at byte {o}"
        return None

    usable = []
    with cf.ThreadPoolExecutor(max_workers=min(16, len(infos))) as ex:
        results = {u: ex.submit(check, u) for u in candidates if u in infos}
        for u, fut in results.items():
            try:
                problem = fut.result()
            except Exception as e:  # noqa: BLE001
                problem = f"spot-check failed ({e})"
            if problem:
                log(f"  ✗ {u}  rejected: {problem}")
            else:
                usable.append(infos[u].url)
                log(f"  ✓ {u}")
    return ref, usable


# --------------------------------------------------------------------------- #
# Segmented, multi-source download
# --------------------------------------------------------------------------- #
class Segment:
    __slots__ = ("pos", "end", "owner", "avoid")

    def __init__(self, pos, end, avoid=frozenset()):
        self.pos = pos      # next byte to write
        self.end = end      # exclusive; may shrink when another worker steals
        self.owner = None
        self.avoid = avoid  # mirror URLs that already sent bad data for this range

    @property
    def remaining(self):
        return max(0, self.end - self.pos)


class Tuning:
    """Connection-count search state for one mirror (see Downloader._tune)."""

    def __init__(self):
        self.phase = "ramp"         # ramp -> trim -> steady (-> ramp if a probe pays off)
        self.trial = False          # is the current level an experiment being measured?
        self.best_rate = None       # bytes/s at best_want
        self.best_want = None
        self.changed = time.monotonic()
        self.sample_t = None        # start of the current measurement window
        self.sample_bytes = 0
        self.next_probe = 0.0


class Source:
    def __init__(self, url):
        self.url = url
        self.bytes = 0
        self.failures = 0   # consecutive network failures
        self.dead = False
        self.workers = 0        # live connections (threads) using this mirror
        self.want = 0           # how many it should have
        self.peak = 0
        self.ceiling = None     # connection limit learned from 429/503 replies
        self.requested = 0      # fixed mode: the connection count asked for
        self.streaming = 0      # connections currently receiving data
        self.max_streaming = 0  # most the server has ever served at once
        self.tune = Tuning()
        self.good_pieces = 0
        self.bad_pieces = 0     # corrupt pieces this mirror contributed to
        self.blame = 0.0        # shared equally among a bad piece's contributors


class Downloader:
    def __init__(self, info: Info, sources: list[str], out_path: str, per_server: int | None,
                 max_total: int, timeout: float, quiet: bool, pieces: Pieces | None = None,
                 max_per_server: int = 16, verbose: bool = False):
        """per_server=None tunes each mirror's connection count automatically."""
        self.info = info
        self.sources = [Source(u) for u in sources]
        self.out_path = out_path
        self.part_path = out_path + ".part"
        self.state_path = out_path + ".pydm"
        self.auto = per_server is None
        self.max_total = max(1, max_total)
        self.max_per_server = max(1, max_per_server)
        self.verbose = verbose
        # Starting connections per mirror, shared out round-robin under the total cap.
        desired = min(AUTO_START, self.max_per_server) if self.auto else max(1, per_server)
        budget = self.max_total
        while budget and any(s.want < desired for s in self.sources):
            for s in self.sources:
                if budget and s.want < desired:
                    s.want += 1
                    budget -= 1
        for s in self.sources:
            s.requested = s.want
        self.threads: list[threading.Thread] = []
        self.next_wid = 0
        self.speed = 0.0                    # overall bytes/s, updated by the main loop
        self._speed_mark = None
        self.timeout = timeout
        self.quiet = quiet
        self.lock = threading.Lock()
        self.segments: list[Segment] = []
        self.done_bytes = 0
        self.error: BaseException | None = None
        self.active = 0
        self.fd = -1
        # Per-piece verification state (only when the metalink has piece hashes).
        self.pieces = pieces
        count = len(pieces.hashes) if pieces else 0
        self.piece_written = [0] * count                       # bytes written this round
        self.piece_from: list[set[Source]] = [set() for _ in range(count)]
        self.verified = [False] * count
        self.piece_failures = [0] * count
        self.bad_pieces = 0                                     # total pieces re-downloaded

    def log(self, msg):
        if not self.quiet:
            sys.stderr.write("\r\033[K" + msg + "\n")

    def _piece_signature(self):
        p = self.pieces
        return [p.algorithm, p.length, len(p.hashes)] if p else None

    # ---- state ------------------------------------------------------------ #
    def _load_state(self) -> bool:
        try:
            with open(self.state_path) as f:
                st = json.load(f)
        except (OSError, ValueError):
            return False
        if (st.get("size") != self.info.size or st.get("validator") != self.info.validator
                or not os.path.exists(self.part_path)):
            return False
        self.segments = [Segment(p, e) for p, e in st["segments"] if e > p]
        self.done_bytes = self.info.size - sum(s.remaining for s in self.segments)
        if self.pieces:
            flags = st.get("verified", "")
            if st.get("pieces") == self._piece_signature() and len(flags) == len(self.verified):
                self.verified = [c == "1" for c in flags]
            # Work out how much of each piece is on disk from the remaining segments.
            size = self.info.size
            self.piece_written = [e - s for s, e in
                                  (self.pieces.bounds(i, size) for i in range(len(self.verified)))]
            for seg in self.segments:
                self._count_bytes(seg.pos, seg.end, None, sign=-1)
        return True

    def _save_state(self):
        with self.lock:
            segs = [[s.pos, s.end] for s in self.segments if s.remaining]
            verified = "".join("1" if v else "0" for v in self.verified)
        state = {"url": self.info.url, "sources": [s.url for s in self.sources],
                 "size": self.info.size, "validator": self.info.validator, "segments": segs}
        if self.pieces:
            state["pieces"] = self._piece_signature()
            state["verified"] = verified
        tmp = self.state_path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(state, f)
        os.replace(tmp, self.state_path)

    # ---- piece verification ---------------------------------------------- #
    def _count_bytes(self, start, end, src, sign=1) -> list[int]:
        """Add (or subtract) bytes [start, end) to the pieces they fall in.

        Returns pieces that just became complete.  Call with the lock held.
        """
        if not self.pieces or start >= end:
            return []
        complete = []
        i = start // self.pieces.length
        while i < len(self.piece_written):
            s, e = self.pieces.bounds(i, self.info.size)
            if s >= end:
                break
            self.piece_written[i] += sign * (min(e, end) - max(s, start))
            if sign > 0:
                self.piece_from[i].add(src)
                if self.piece_written[i] == e - s:
                    complete.append(i)
            i += 1
        return complete

    def _verify(self, i: int):
        """Hash piece i from disk; on mismatch, blame its mirrors and queue a re-download."""
        s, e = self.pieces.bounds(i, self.info.size)
        data = read_at(self.fd, e - s, s)
        ok = hashlib.new(self.pieces.algorithm, data).hexdigest() == self.pieces.hashes[i]
        with self.lock:
            contributors, self.piece_from[i] = self.piece_from[i], set()
            if ok:
                self.verified[i] = True
                for c in contributors:
                    c.good_pieces += 1
                return
            self.bad_pieces += 1
            self.piece_failures[i] += 1
            self.piece_written[i] = 0
            self.done_bytes -= e - s
            names = ", ".join(sorted(c.url for c in contributors)) or "a previous session"
            self.log(f"  piece {i} failed its {self.pieces.algorithm} check (data from {names}); "
                     f"re-downloading")
            # A piece can mix data from several mirrors; split the blame so a
            # good mirror sharing pieces with a bad one isn't dropped with it.
            for c in contributors:
                c.bad_pieces += 1
                c.blame += 1 / len(contributors)
                if (c.blame >= SOURCE_MAX_BAD_PIECES and not c.dead
                        and any(o is not c and not o.dead for o in self.sources)):
                    c.dead = True
                    self.log(f"  dropping mirror {c.url}: it sent {c.bad_pieces} corrupt pieces")
            if self.piece_failures[i] > MAX_PIECE_FAILURES:
                self.error = IOError(f"piece {i} failed verification {self.piece_failures[i]} "
                                     f"times: no mirror serves it correctly")
                return
            self.segments.append(Segment(s, e, frozenset(c.url for c in contributors)))

    # ---- scheduling ------------------------------------------------------- #
    def _move(self, old: Source, new: Source) -> Source:
        """Reassign one worker from `old` to `new` (call with lock held)."""
        old.workers -= 1
        new.workers += 1
        return new

    def _best_source(self, exclude=frozenset()) -> Source | None:
        """Alive source with the fewest workers, not in `exclude` (call with lock held)."""
        alive = [s for s in self.sources if not s.dead and s.url not in exclude]
        return min(alive, key=lambda s: s.workers, default=None)

    def _claim(self, worker_id, src: Source):
        """Take an unowned segment, or split the biggest one (work stealing).

        Returns (segment or None, source to fetch it from).  The worker moves to
        another mirror if its own is dead or already sent bad data for the range.
        """
        with self.lock:
            if src.dead:
                alt = self._best_source()
                if alt is not None:
                    src = self._move(src, alt)
            free = [s for s in self.segments if s.owner is None and s.remaining]
            if free:
                clean = [s for s in free if src.url not in s.avoid]
                seg = max(clean or free, key=lambda s: s.remaining)
            else:
                victim = max(self.segments, key=lambda s: s.remaining, default=None)
                if victim is None or victim.remaining < 2 * MIN_SPLIT:
                    return None, src
                mid = victim.pos + victim.remaining // 2
                seg = Segment(mid, victim.end, victim.avoid)
                victim.end = mid                   # victim's worker stops at mid
                self.segments.append(seg)
            if src.url in seg.avoid:
                alt = self._best_source(exclude=seg.avoid)
                if alt is not None:                # else every mirror is suspect: retry anyway
                    src = self._move(src, alt)
            seg.owner = worker_id
            return seg, src

    # ---- worker ----------------------------------------------------------- #
    def _fetch(self, seg: Segment, src: Source):
        with self.lock:
            start, end = seg.pos, seg.end
        if start >= end:
            return
        req = urllib.request.Request(src.url, headers={
            "Range": f"bytes={start}-{end - 1}", "User-Agent": UA})
        with urllib.request.urlopen(req, timeout=self.timeout) as r:
            if r.status != 206:
                raise IOError(f"server ignored Range (HTTP {r.status})")
            m = re.match(r"bytes (\d+)-", r.headers.get("Content-Range", ""))
            if not m or int(m.group(1)) != start:
                raise IOError("server returned the wrong byte range")
            with self.lock:
                src.streaming += 1
                src.max_streaming = max(src.max_streaming, src.streaming)
                if src.ceiling is not None and src.max_streaming > src.ceiling:
                    src.ceiling = src.max_streaming     # the limit was underestimated
                    self._fit_to_ceiling(src)
            try:
                return self._receive(r, seg, src)
            finally:
                with self.lock:
                    src.streaming -= 1

    def _receive(self, r, seg: Segment, src: Source):
        """Copy the response body into the file until the segment is done."""
        while True:
            if self.error is not None or src.dead:  # paused, fatal error, or mirror dropped
                return
            with self.lock:
                if seg.remaining == 0:      # finished, or tail was stolen
                    return None
                if self._try_retire(src):   # mirror has more connections than it should
                    return "retired"
            buf = r.read(CHUNK)
            if not buf:
                with self.lock:
                    if seg.remaining:
                        raise IOError("connection closed early")
                return
            with self.lock:
                n = min(len(buf), seg.remaining)
                write_at(self.fd, buf[:n] if n < len(buf) else buf, seg.pos)
                complete = self._count_bytes(seg.pos, seg.pos + n, src)
                seg.pos += n
                self.done_bytes += n
                src.bytes += n
                src.failures = 0
            for i in complete:              # hash outside the lock
                self._verify(i)

    def _try_retire(self, src: Source) -> bool:
        """If `src` has surplus connections, count this one out. Call with lock held."""
        if src.workers > src.want and not src.dead:
            src.workers -= 1
            return True
        return False

    def _too_many(self, src: Source, e: Exception):
        """Handle a 429/503 'too many connections / busy' reply.

        Returns None if `e` isn't one, True if this connection should stand down
        (the server's connection limit was exceeded), or False to retry after a
        pause (the server was briefly busy, e.g. still freeing a closed slot).
        Neither case counts against the mirror.
        """
        if not (isinstance(e, urllib.error.HTTPError) and e.code in (429, 503)):
            return None
        with self.lock:
            # The server has already served max_streaming at once, so its limit
            # is at least that; a refusal below it is a busy moment, not a limit.
            limit = max(1, src.max_streaming)
            if src.ceiling != limit:
                self.log(f"  {src.url} refused a connection (HTTP {e.code}); "
                         f"using at most {limit}")
            src.ceiling = limit
            self._fit_to_ceiling(src)
            return src.workers > src.want

    def _fit_to_ceiling(self, src: Source):
        """Keep `want` within the learned connection limit. Call with lock held."""
        if src.ceiling is None:
            return
        if self.auto:
            src.want = min(src.want, src.ceiling)
        else:
            src.want = min(src.requested, src.ceiling)

    def _worker(self, wid: int, src: Source):
        counted = True                      # _spawn already counted us in src.workers
        try:
            while self.error is None:
                with self.lock:
                    if self._try_retire(src):
                        counted = False
                        return
                seg, src = self._claim(wid, src)
                if seg is None:
                    return
                with self.lock:
                    self.active += 1
                try:
                    attempt = 0
                    while self.error is None:
                        try:
                            if self._fetch(seg, src) == "retired":
                                counted = False
                                return
                            break
                        except Exception as e:  # noqa: BLE001 - any network error
                            busy = self._too_many(src, e)
                            if busy is True:
                                break           # loop top retires this connection
                            attempt += 1
                            if busy is False:   # server briefly full: wait, don't blame it
                                if attempt > MAX_RETRIES:
                                    self.error = e
                                    return
                                time.sleep(0.5 * attempt)
                                continue
                            with self.lock:
                                src.failures += 1
                                if src.failures >= SOURCE_MAX_FAILURES and not src.dead:
                                    others = [s for s in self.sources if s is not src and not s.dead]
                                    if others:
                                        src.dead = True
                                        self.log(f"  dropping mirror {src.url} ({e})")
                                if src.dead:
                                    alt = self._best_source()
                                    if alt is not None:
                                        src = self._move(src, alt)
                            if attempt > MAX_RETRIES:
                                self.error = e
                                return
                            time.sleep(0.2 if attempt == 1 else min(2 ** (attempt - 1), 10))
                finally:
                    with self.lock:
                        self.active -= 1
                        seg.owner = None
        finally:
            if counted:
                with self.lock:
                    src.workers -= 1

    # ---- connection control ---------------------------------------------- #
    def _spawn(self, src: Source):
        """Start one more connection on `src`. Call with lock held."""
        src.workers += 1
        src.peak = max(src.peak, src.workers)
        t = threading.Thread(target=self._worker, args=(self.next_wid, src), daemon=True)
        self.next_wid += 1
        self.threads.append(t)
        t.start()

    def _work_left(self) -> bool:
        """Is there a segment a new connection could take? Call with lock held."""
        return any(s.remaining and (s.owner is None or s.remaining >= 2 * MIN_SPLIT)
                   for s in self.segments)

    def _cap(self, src: Source) -> int:
        """Most connections `src` may have right now. Call with lock held."""
        others = sum(s.want for s in self.sources if s is not src and not s.dead)
        cap = min(self.max_per_server, self.max_total - others)
        if src.ceiling is not None:
            cap = min(cap, src.ceiling)
        return max(1, cap)

    def _tune(self, src: Source, now: float, remaining: int):
        """One step of the per-mirror connection search. Call with lock held.

        ramp:   double connections while each doubling adds >= 15% speed;
                if it doesn't, go back to the last level that paid off.
        trim:   try 25% fewer; keep the cut while speed stays within 5%.
        steady: track speed; every 10 s try ~25% more and keep it if >= 10% faster.
        """
        t = src.tune
        if t.sample_t is None:                          # let new connections settle first
            if now - t.changed >= AUTO_SETTLE:
                t.sample_t, t.sample_bytes = now, src.bytes
            return
        if now - t.sample_t < (AUTO_RAMP_WINDOW if t.phase == "ramp" else AUTO_WINDOW):
            return
        rate = (src.bytes - t.sample_bytes) / (now - t.sample_t)
        t.sample_t, t.sample_bytes = now, src.bytes
        if remaining < self.speed * AUTO_FREEZE:
            return            # nearly done: speeds fall as work runs out, so stop deciding

        cur, cap = src.want, self._cap(src)
        new, why = cur, ""
        if t.phase == "ramp":
            if t.best_rate is None or rate >= t.best_rate * (1 + AUTO_RAMP_GAIN):
                t.best_rate, t.best_want = rate, cur
                new, why = min(cur * 2, cap), "faster, doubling"
                if new == cur:
                    t.phase = "trim"
            else:
                new, why = t.best_want, "no gain, back off"
                t.phase = "trim"
        elif t.phase == "trim":
            if t.trial:
                t.trial = False
                if rate >= t.best_rate * AUTO_TRIM_KEEP:
                    t.best_want, why = cur, "same speed with fewer"
                else:
                    new, why = t.best_want, "slower with fewer, restore"
                    t.phase, t.next_probe = "steady", now + AUTO_REPROBE
            if t.phase == "trim" and new == cur:
                smaller = max(1, int(cur * 0.75))
                if smaller < cur:
                    new, t.trial, why = smaller, True, why or "try fewer"
                else:
                    t.phase, t.next_probe = "steady", now + AUTO_REPROBE
        else:                                           # steady
            if t.trial:
                t.trial = False
                t.next_probe = now + AUTO_REPROBE
                if rate >= t.best_rate * (1 + AUTO_PROBE_GAIN):
                    t.best_rate, t.best_want = rate, cur
                    t.phase = "ramp"                    # conditions improved: keep climbing
                    new, why = min(cur * 2, cap), "probe paid off, doubling"
                    if new == cur:
                        t.phase = "steady"
                else:
                    new, why = min(t.best_want, cap), "probe didn't help, restore"
            elif now >= t.next_probe and cur < cap:
                new, t.trial, why = min(cap, cur + max(1, cur // 4)), True, "probe for more"
            else:
                t.best_rate = rate                      # follow the speed at this level
                t.best_want = cur
        new = max(1, min(new, cap))
        if new != cur:
            if self.verbose:
                self.log(f"  auto {src.url}: {cur} -> {new} connections "
                         f"({_human(rate).strip()}/s at {cur}; {why})")
            src.want = new
            t.changed, t.sample_t = now, None

    def _control(self, now: float):
        """Main-thread tick: tune connection counts, then start any that are missing."""
        if self._speed_mark is None:
            self._speed_mark = (now, self.done_bytes)
        elif now - self._speed_mark[0] >= 1.0:
            t0, b0 = self._speed_mark
            self.speed = (self.done_bytes - b0) / (now - t0)
            self._speed_mark = (now, self.done_bytes)
        with self.lock:
            if self.error is not None:
                return
            alive = [s for s in self.sources if not s.dead]
            for src in alive:
                src.want = min(src.want, self._cap(src)) if self.auto else src.want
                if self.auto:
                    self._tune(src, now, self.info.size - self.done_bytes)
            for src in alive:
                while src.workers < src.want and self._work_left():
                    self._spawn(src)

    # ---- main ------------------------------------------------------------- #
    def run(self):
        size = self.info.size
        resumed = self._load_state()
        if not resumed:
            with open(self.part_path, "wb") as f:
                f.truncate(size)                    # preallocate (sparse)
            n = max(1, sum(s.want for s in self.sources))
            step = max(1, -(-size // n))
            self.segments = [Segment(i, min(i + step, size)) for i in range(0, size, step)]
        elif not self.quiet:
            print(f"Resuming: {self.done_bytes / size:.1%} already downloaded")

        self.fd = os.open(self.part_path, os.O_RDWR | O_BINARY)  # read back pieces to verify

        if resumed and self.pieces:
            # Pieces that are fully on disk but were never verified (e.g. the
            # earlier run had no piece hashes, or stopped mid-check).
            todo = [i for i, v in enumerate(self.verified)
                    if not v and self.piece_written[i] == self.pieces.size_of(i, size)]
            if todo and not self.quiet:
                print(f"Checking {len(todo)} piece(s) already on disk")
            for i in todo:
                self._verify(i)

        start_bytes, t0 = self.done_bytes, time.monotonic()
        with self.lock:
            for src in self.sources:
                for _ in range(src.want):
                    self._spawn(src)
        try:
            last_ck = t0
            while True:
                time.sleep(0.25)
                now = time.monotonic()
                self._control(now)
                if not any(t.is_alive() for t in self.threads):
                    break
                if now - last_ck >= CHECKPOINT_EVERY:
                    self._save_state()
                    last_ck = now
                if not self.quiet:
                    alive = sum(not s.dead for s in self.sources)
                    extra = (f" verified {sum(self.verified)}/{len(self.verified)}"
                             if self.pieces else "")
                    _progress(self.done_bytes, size, self.done_bytes - start_bytes,
                              now - t0, self.active, alive, extra)
        except KeyboardInterrupt:
            self.error = KeyboardInterrupt()
            deadline = time.monotonic() + 3
            for t in self.threads:
                t.join(timeout=max(0, deadline - time.monotonic()))
            self._save_state()
            os.close(self.fd)
            print("\nPaused. Run the same command again to resume.")
            sys.exit(130)
        os.close(self.fd)

        if self.error:
            self._save_state()
            raise self.error
        if self.done_bytes != size or not all(self.verified):
            self._save_state()
            raise IOError(f"incomplete: {self.done_bytes}/{size} bytes, "
                          f"{sum(self.verified)}/{len(self.verified)} pieces verified")
        os.replace(self.part_path, self.out_path)
        try:
            os.remove(self.state_path)
        except FileNotFoundError:
            pass
        return self.done_bytes - start_bytes, time.monotonic() - t0


def single_stream(info: Info, out_path: str, timeout: float, quiet: bool):
    req = urllib.request.Request(info.url, headers={"User-Agent": UA})
    done, t0 = 0, time.monotonic()
    last = 0.0
    with urllib.request.urlopen(req, timeout=timeout) as r, open(out_path + ".part", "wb") as f:
        while buf := r.read(CHUNK):
            f.write(buf)
            done += len(buf)
            now = time.monotonic()
            if not quiet and now - last > 0.25:
                _progress(done, info.size, done, now - t0, 1, 1)
                last = now
    os.replace(out_path + ".part", out_path)
    return done, time.monotonic() - t0


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while b := f.read(1 << 20):
            h.update(b)
    return h.hexdigest()


# --------------------------------------------------------------------------- #
# UI
# --------------------------------------------------------------------------- #
def _human(n: float) -> str:
    for unit in ("B", "KiB", "MiB", "GiB"):
        if n < 1024:
            return f"{n:6.1f} {unit}"
        n /= 1024
    return f"{n:6.1f} TiB"


def _progress(done, total, session_bytes, elapsed, active, sources, extra=""):
    speed = session_bytes / elapsed if elapsed > 0 else 0
    if total:
        pct = done / total
        bar = "#" * int(pct * 30)
        eta = (total - done) / speed if speed else 0
        line = (f"[{bar:<30}] {pct:6.1%} {_human(done)}/{_human(total)} {_human(speed)}/s "
                f"ETA {eta:5.0f}s conns {active} mirrors {sources}{extra}")
    else:
        line = f"{_human(done)} {_human(speed)}/s"
    sys.stderr.write("\r\033[K" + line)
    sys.stderr.flush()


def _connections_arg(text: str):
    if text.lower() == "auto":
        return None
    if text.isdigit() and int(text) >= 1:
        return int(text)
    raise argparse.ArgumentTypeError("use a number of connections, or 'auto'")


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="Multi-connection, multi-source download accelerator",
        epilog="Several URLs = mirrors of the same file. A .meta4/.metalink path or URL "
               "is read as a Metalink.")
    ap.add_argument("urls", nargs="*", metavar="URL")
    ap.add_argument("-m", "--metalink", help="Metalink file or URL listing mirrors + checksum")
    ap.add_argument("-o", "--output", help="output file (default: from URL / server)")
    ap.add_argument("-c", "--connections", type=_connections_arg, default=None, metavar="N|auto",
                    help="connections per server, or 'auto' to tune them (default auto)")
    ap.add_argument("--max-per-server", type=int, default=16,
                    help="upper limit per server when tuning automatically (default 16)")
    ap.add_argument("--max-connections", type=int, default=32,
                    help="total connection cap across all mirrors (default 32)")
    ap.add_argument("--no-discover", action="store_true",
                    help="ignore mirrors advertised by the server")
    ap.add_argument("-t", "--timeout", type=float, default=30)
    ap.add_argument("-q", "--quiet", action="store_true")
    ap.add_argument("-v", "--verbose", action="store_true",
                    help="show connection-tuning decisions")
    a = ap.parse_args(argv)
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(errors="replace")

    def log(msg):
        if not a.quiet:
            print(msg, file=sys.stderr)

    urls = list(a.urls)
    meta_src = a.metalink
    if not meta_src and urls and re.search(r"\.(meta4|metalink)$", urllib.parse.urlparse(urls[0]).path):
        meta_src = urls.pop(0)
    if not urls and not meta_src:
        ap.error("give at least one URL or a metalink")

    expected_sha, expected_size, meta_name, pieces = None, None, None, None
    if meta_src:
        ml = load_metalink(meta_src, a.timeout)
        expected_sha, expected_size, meta_name, pieces = ml.sha256, ml.size, ml.name, ml.pieces
        urls += ml.urls
        piece_note = (f", {len(pieces.hashes)} piece hashes ({pieces.algorithm}, "
                      f"{_human(pieces.length).strip()} each)" if pieces else ", no piece hashes")
        log(f"Metalink: {len(ml.urls)} mirror(s), sha-256 {'yes' if ml.sha256 else 'no'}"
            f"{piece_note}")

    # Ask the first server whether it advertises mirrors (RFC 6249).
    if not a.no_discover:
        try:
            first = probe(urls[0], a.timeout)
            if first.mirrors:
                log(f"Server advertised {len(first.mirrors)} mirror(s)")
            urls += first.mirrors
            expected_sha = expected_sha or first.sha256
        except Exception:  # noqa: BLE001 - select_sources reports it
            pass
    urls = list(dict.fromkeys(urls))            # dedupe, keep order

    if len(urls) > 1:
        log(f"Verifying {len(urls)} source(s):")
    ref, sources = select_sources(urls, a.timeout, expected_size,
                                  log if len(urls) > 1 else (lambda _m: None))
    out = a.output or meta_name or ref.filename
    out = os.path.basename(out) if not a.output else out   # never let a server pick a path
    if not a.quiet:
        print(f"File: {out}  size: {_human(ref.size).strip() if ref.size else 'unknown'}  "
              f"ranges: {'yes' if ref.ranges else 'no'}  sources: {len(sources)}")

    if ref.ranges and ref.size and (a.connections != 1 or len(sources) > 1):
        dl = Downloader(ref, sources, out, a.connections, a.max_connections, a.timeout, a.quiet,
                        pieces, a.max_per_server, a.verbose)
        try:
            got, secs = dl.run()
        except OSError as e:
            sys.exit(f"\nDownload failed: {e}\nProgress is saved; run the same command to retry.")
    else:
        dl = None
        got, secs = single_stream(ref, out, a.timeout, a.quiet)
    if not a.quiet:
        sys.stderr.write("\n")
        print(f"Done: {_human(got).strip()} in {secs:.2f}s ({_human(got / max(secs, 1e-9)).strip()}/s)")
        if dl and dl.pieces:
            print(f"Pieces: {sum(dl.verified)}/{len(dl.verified)} verified, "
                  f"{dl.bad_pieces} corrupt piece(s) re-downloaded")
        if dl and (dl.auto or len(dl.sources) > 1):
            for s in dl.sources:
                bad = f"  {s.bad_pieces} bad piece(s)" if s.bad_pieces else ""
                conns = f"  {s.want} conn(s), peak {s.peak}" if dl.auto and not s.dead else ""
                limit = f", server limit {s.ceiling}" if s.ceiling is not None else ""
                print(f"  {_human(s.bytes)}  {s.url}{conns}{limit}{bad}"
                      f"{'  (dropped)' if s.dead else ''}")

    if expected_sha:
        actual = sha256_file(out)
        if actual != expected_sha:
            os.replace(out, out + ".corrupt")
            sys.exit(f"SHA-256 MISMATCH: expected {expected_sha}, got {actual}. "
                     f"File kept as {out}.corrupt")
        if not a.quiet:
            print("SHA-256 verified ✓")


if __name__ == "__main__":
    main()
