#!/usr/bin/env python3
"""Test HTTP server: serves one file, supports Range, throttles each connection.

    python3 testserver.py FILE [--port 8765] [--rate 2] [--no-ranges]
                               [--link URL ...] [--digest] [--corrupt-at OFFSET ...]
                               [--total-rate MB/s] [--max-conns N]

--rate is MB/s *per connection*, mimicking real servers/CDNs that cap
individual connections - the situation where multi-connection downloads win.
"""
import argparse
import base64
import hashlib
import os
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def make_handler(path, rate, ranges, links=(), digest=False, corrupt_at=(),
                 total_rate=None, max_conns=None):
    size = os.path.getsize(path)
    lock = threading.Lock()
    shared = {"next_send": time.monotonic(), "active": 0}   # total-rate schedule, live transfers
    name = os.path.basename(path)
    digest_value = None
    if digest:
        with open(path, "rb") as f:
            digest_value = base64.b64encode(hashlib.sha256(f.read()).digest()).decode()

    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_GET(self):
            with lock:
                if max_conns is not None and shared["active"] >= max_conns:
                    refuse = True
                else:
                    refuse = False
                    shared["active"] += 1
            if refuse:                                  # like servers that cap connections per client
                self.send_response(503)
                self.send_header("Retry-After", "1")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            try:
                self._serve()
            finally:
                with lock:
                    shared["active"] -= 1

        def _serve(self):
            start, end, status = 0, size - 1, 200
            m = re.match(r"bytes=(\d+)-(\d*)$", self.headers.get("Range", ""))
            if ranges and m:
                start = int(m.group(1))
                end = min(int(m.group(2)) if m.group(2) else size - 1, size - 1)
                if start > end:
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{size}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                status = 206
            length = end - start + 1
            self.send_response(status)
            self.send_header("Content-Length", str(length))
            self.send_header("Content-Disposition", f'attachment; filename="{name}"')
            self.send_header("ETag", f'"{size}-{int(os.path.getmtime(path))}"')
            if ranges:
                self.send_header("Accept-Ranges", "bytes")
            if status == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            for i, link in enumerate(links, 1):      # RFC 6249 mirror advertisement
                self.send_header("Link", f"<{link}>; rel=duplicate; pri={i}")
            if digest_value:
                self.send_header("Digest", f"SHA-256={digest_value}")
            self.end_headers()

            block = 16 * 1024
            per_block = block / (rate * 1_000_000)
            try:
                with open(path, "rb") as f:
                    f.seek(start)
                    left, next_ok = length, time.monotonic()
                    pos = start
                    while left:
                        data = f.read(min(block, left))
                        bad = [o for o in corrupt_at if pos <= o < pos + len(data)]
                        if bad:                      # simulate a subtly broken mirror
                            buf = bytearray(data)
                            for o in bad:
                                buf[o - pos] ^= 0xFF
                            data = bytes(buf)
                        pos += len(data)
                        wake = next_ok                  # this connection's own speed cap
                        if total_rate:                  # server-wide speed cap, shared by all
                            with lock:
                                slot = max(time.monotonic(), shared["next_send"])
                                shared["next_send"] = slot + len(data) / (total_rate * 1_000_000)
                            wake = max(wake, slot)
                        delay = wake - time.monotonic()
                        if delay > 0:
                            time.sleep(delay)
                        self.wfile.write(data)
                        left -= len(data)
                        # Next block is due one block-time after this one was actually sent,
                        # so a connection held back by the total cap can't burst to catch up.
                        next_ok = max(wake, time.monotonic()) + per_block
            except (BrokenPipeError, ConnectionResetError):
                pass

    return H


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("file")
    ap.add_argument("--port", type=int, default=8765)
    ap.add_argument("--rate", type=float, default=2.0, help="MB/s per connection")
    ap.add_argument("--total-rate", type=float, help="MB/s for the whole server, shared by all connections")
    ap.add_argument("--max-conns", type=int, help="answer 503 beyond this many simultaneous transfers")
    ap.add_argument("--no-ranges", action="store_true")
    ap.add_argument("--link", action="append", default=[],
                    help="advertise a mirror URL via 'Link: rel=duplicate' (repeatable)")
    ap.add_argument("--digest", action="store_true", help="send a 'Digest: SHA-256=' header")
    ap.add_argument("--corrupt-at", type=int, action="append", default=[], metavar="OFFSET",
                    help="flip the byte at OFFSET when serving it (repeatable)")
    a = ap.parse_args()
    srv = ThreadingHTTPServer(("127.0.0.1", a.port),
                              make_handler(a.file, a.rate, not a.no_ranges, a.link, a.digest,
                                           a.corrupt_at, a.total_rate, a.max_conns))
    srv.daemon_threads = True
    print(f"serving {a.file} on http://127.0.0.1:{a.port}/ at {a.rate} MB/s per connection", flush=True)
    srv.serve_forever()
