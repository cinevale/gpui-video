#!/usr/bin/env python3
"""Throttled HTTP file server with Range support and a per-request log, for measuring how a player reads a source.

Usage: throttled_server.py DIR PORT RATE_BYTES_PER_S RTT_MS LOG.jsonl
RATE is one link shared by every connection (token bucket; 0 = unthrottled); RTT_MS delays each response's first
byte. Each request is logged as JSON: client port, start, first byte, range asked, bytes sent.
"""
import json, os, re, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT, PORT, RATE, RTT, LOG = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4]) / 1000, sys.argv[5]
CHUNK = 16 * 1024
lock = threading.Lock()
bucket = {"t": time.monotonic(), "tokens": 0.0}
log_lock = threading.Lock()
active = [0]
# Optional 6th argument "cache": a shared read-through byte cache in front of the link. Each CHUNK crosses the link
# once (the first reader fetches it, readers wanting it meanwhile wait for that fetch); repeats are served at once.
CACHE = len(sys.argv) > 6 and sys.argv[6] == "cache"
fetched = {}
cache_lock = threading.Lock()


def take_chunk(index, n):
    """Takes the link for chunk `index` unless the cache already holds it (or another reader is fetching it)."""
    if not CACHE:
        take(n)
        return
    with cache_lock:
        event = fetched.get(index)
        mine = event is None
        if mine:
            event = fetched[index] = threading.Event()
    if mine:
        take(n)
        event.set()
    else:
        event.wait()


def take(n):
    """Blocks until the shared link may send n more bytes."""
    if RATE <= 0:
        return
    while True:
        with lock:
            now = time.monotonic()
            bucket["tokens"] = min(bucket["tokens"] + (now - bucket["t"]) * RATE, RATE * 0.05)
            bucket["t"] = now
            if bucket["tokens"] >= n:
                bucket["tokens"] -= n
                return
            wait = (n - bucket["tokens"]) / RATE
        time.sleep(wait)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        if self.path == "/_active":
            body = str(active[0]).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        with lock:
            active[0] += 1
        try:
            self.serve_file()
        finally:
            with lock:
                active[0] -= 1

    def serve_file(self):
        start = time.time()
        path = os.path.join(ROOT, os.path.basename(self.path.split("?")[0]))
        try:
            size = os.path.getsize(path)
        except OSError:
            self.send_error(404)
            return
        first, last, status = 0, size - 1, 200
        m = re.match(r"bytes=(\d*)-(\d*)", self.headers.get("Range", ""))
        if m and (m.group(1) or m.group(2)):
            if m.group(1):
                first = int(m.group(1))
                last = int(m.group(2)) if m.group(2) else size - 1
            else:
                first = size - int(m.group(2))
            status = 206
        if first >= size:
            self.send_response(416)
            self.send_header("Content-Range", f"bytes */{size}")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        time.sleep(RTT)
        self.send_response(status)
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(last - first + 1))
        if status == 206:
            self.send_header("Content-Range", f"bytes {first}-{last}/{size}")
        self.end_headers()
        sent, first_byte = 0, None
        try:
            with open(path, "rb") as f:
                f.seek(first)
                left = last - first + 1
                pos = first
                while left > 0:
                    # Aligned to CHUNK so cached chunks line up across readers.
                    n = min(CHUNK - pos % CHUNK, left)
                    take_chunk(pos // CHUNK, n)
                    pos += n
                    data = f.read(n)
                    self.wfile.write(data)
                    if first_byte is None:
                        first_byte = time.time()
                    sent += len(data)
                    left -= len(data)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True
        with log_lock, open(LOG, "a") as out:
            out.write(json.dumps({"port": self.client_address[1], "start": start, "end": time.time(),
                                  "first_byte": first_byte, "from": first, "to": last, "sent": sent}) + "\n")


ThreadingHTTPServer.daemon_threads = True
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
