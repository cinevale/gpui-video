#!/usr/bin/env python3
"""Measures what opening one source costs gpui-video: opens, bytes read, time to the first frame.

Usage: measure.py OUT.jsonl RUNS [local] [slow] [net] [cache]   (default: local slow net)
Needs: `cargo build --release --example source_reads` (or SOURCE_READS_BIN), the reference media
(CINEVALE_MEDIA, scripts/fetch-media.sh), strace, and for `slow` passwordless sudo, systemd and cgroup v2 io
(SLOW_DEVICE, default /dev/nvme0n1: the disk holding the media).
Cases: local file (strace for opens/bytes), slow drive (cgroup v2 io.max read limit, the file evicted from the page
cache first; bytes from the cgroup's I/O count), network (throttled_server.py: one shared link, per-request RTT).
Configs: play (video+audio+colour probe), +subs (a subtitle track shown), +subs+rec (and recording).
Baseline: ffmpeg's CLI opening the source once and decoding one video frame (the floor a single demuxer would face).
"""
import json, os, re, subprocess, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
TARGET = os.environ.get("CARGO_TARGET_DIR", os.path.join(HERE, "..", "..", "target"))
BIN = os.environ.get("SOURCE_READS_BIN", os.path.join(TARGET, "release", "examples", "source_reads"))
MEDIA = os.path.expanduser(os.environ.get("CINEVALE_MEDIA", "~/.cache/cinevale-media"))
SCRATCH = os.environ.get("TMPDIR", "/tmp")
DEVICE = os.environ.get("SLOW_DEVICE", "/dev/nvme0n1")
CLIP = "bbb-1080p-tracks-30s.mkv"
PATH = os.path.join(MEDIA, CLIP)
SIZE = os.path.getsize(PATH)
SECONDS = "10"
OUT, RUNS = sys.argv[1], int(sys.argv[2])
CONFIGS = {"play": [], "+subs": ["--subtitles"], "+subs+rec": ["--subtitles", "--record", os.path.join(SCRATCH, "demux-rec.mkv")]}
PORT = 18931


def emit(rec):
    print(json.dumps(rec), flush=True)
    with open(OUT, "a") as f:
        f.write(json.dumps(rec) + "\n")


def evict():
    fd = os.open(PATH, os.O_RDONLY)
    os.fsync(fd)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    os.close(fd)


def harness(src, args, wrap=()):
    t0 = time.time()
    p = subprocess.run([*wrap, BIN, src, SECONDS, *args], capture_output=True, text=True, timeout=180)
    m = re.search(r"first_frame_ms=([\d.]+) frames=(\d+) subtitles=(\w+) recorded_bytes=(\d+)", p.stdout)
    if not m:
        raise RuntimeError(f"harness failed: {p.stdout} {p.stderr[-2000:]}")
    return t0, float(m.group(1)), int(m.group(2)), m.group(3) == "true", int(m.group(4)), p


def ffmpeg_first_frame(src, wrap=()):
    t0 = time.monotonic()
    subprocess.run([*wrap, "ffmpeg", "-nostdin", "-v", "error", "-i", src, "-map", "0:v:0", "-frames:v", "1", "-f", "null", "-"],
                   check=True, capture_output=True, timeout=120)
    return (time.monotonic() - t0) * 1000


def strace_counts(args):
    log = os.path.join(SCRATCH, "demux-strace.txt")
    harness(PATH, args, ("strace", "-f", "-qq", "-y", "-e", "trace=openat,read,pread64", "-o", log))
    opens = reads = 0
    nbytes = 0
    for line in open(log):
        if CLIP not in line:
            continue
        if "openat(" in line and "= -1" not in line:
            opens += 1
        m = re.search(r"(?:read|pread64)\(\d+<[^>]*" + re.escape(CLIP) + r">.*\)\s+=\s+(\d+)", line)
        if m:
            reads += 1
            nbytes += int(m.group(1))
    return opens, reads, nbytes


def sectors_read():
    return int(open(f"/sys/block/{os.path.basename(DEVICE)}/stat").read().split()[2])


def slow(limit_bps):
    return ("sudo", "-n", "systemd-run", "--quiet", "--wait", "--collect", "--pipe", "-p", "IOAccounting=yes",
            "-p", f"IOReadBandwidthMax={DEVICE} {limit_bps}", f"--uid={os.getuid()}", f"--setenv=HOME={os.environ['HOME']}",
            f"--setenv=XDG_RUNTIME_DIR={os.environ.get('XDG_RUNTIME_DIR', f'/run/user/{os.getuid()}')}", "--")


def server(rate, rtt_ms, log, cache=False):
    if os.path.exists(log):
        os.remove(log)
    p = subprocess.Popen([sys.executable, os.path.join(HERE, "throttled_server.py"), MEDIA, str(PORT), str(rate), str(rtt_ms), log]
                         + (["cache"] if cache else []))
    deadline = time.monotonic() + 10
    while True:
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{PORT}/_active", timeout=1).read()
            return p
        except OSError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.05)


def drained(log):
    deadline = time.monotonic() + 30
    while urllib.request.urlopen(f"http://127.0.0.1:{PORT}/_active", timeout=5).read() != b"0":
        if time.monotonic() > deadline:
            raise RuntimeError("server requests never finished")
        time.sleep(0.05)
    return [json.loads(l) for l in open(log)] if os.path.exists(log) else []


def http_case(name, rate, rtt, cache=False):
    url = f"http://127.0.0.1:{PORT}/{CLIP}"
    log = os.path.join(SCRATCH, f"demux-http-{name}.jsonl")
    for run in range(RUNS):
        for cfg, args in CONFIGS.items():
            srv = server(rate, rtt, log, cache)
            try:
                t0, ttff, frames, subs, rec, _ = harness(url, args)
                reqs = drained(log)
            finally:
                srv.terminate(); srv.wait()
            first = t0 + ttff / 1000
            conns = {r["port"] for r in reqs}
            before = 0.0
            for r in reqs:  # bytes sent before the first frame, assuming an even rate within each response
                if r["first_byte"] is None or r["sent"] == 0:
                    continue
                span = max(r["end"] - r["first_byte"], 1e-6)
                before += r["sent"] * min(max((first - r["first_byte"]) / span, 0), 1)
            emit({"case": name, "run": run, "config": cfg, "ttff_ms": ttff, "frames": frames, "subs": subs,
                  "recorded": rec, "requests": len(reqs), "connections": len(conns),
                  "bytes": sum(r["sent"] for r in reqs), "bytes_before_first_frame": int(before), "file_size": SIZE})
        if cache:
            continue
        srv = server(rate, rtt, log)
        try:
            emit({"case": name, "run": run, "config": "ffmpeg-1-open", "ttff_ms": ffmpeg_first_frame(url),
                  "requests": len(drained(log))})
        finally:
            srv.terminate(); srv.wait()


def main():
    which = sys.argv[3:] or ["local", "slow", "net"]
    if "local" in which:
        for cfg, args in CONFIGS.items():
            opens, reads, nbytes = strace_counts(args)
            emit({"case": "local-strace", "config": cfg, "opens": opens, "reads": reads, "bytes": nbytes, "file_size": SIZE})
        for run in range(RUNS):
            for cfg, args in CONFIGS.items():
                evict()
                _, ttff, frames, subs, rec, _ = harness(PATH, args)
                emit({"case": "local-cold", "run": run, "config": cfg, "ttff_ms": ttff, "frames": frames, "subs": subs})
            evict()
            emit({"case": "local-cold", "run": run, "config": "ffmpeg-1-open", "ttff_ms": ffmpeg_first_frame(PATH)})
    if "slow" in which:
        for limit in (8_000_000, 1_000_000):
            for run in range(RUNS):
                for cfg, args in CONFIGS.items():
                    evict()
                    s0 = sectors_read()
                    _, ttff, frames, subs, rec, p = harness(PATH, args, slow(limit))
                    emit({"case": f"slow-drive-{limit // 1_000_000}MBps", "run": run, "config": cfg, "ttff_ms": ttff,
                          "frames": frames, "subs": subs, "device_bytes_read_whole_disk": (sectors_read() - s0) * 512})
                evict()
                emit({"case": f"slow-drive-{limit // 1_000_000}MBps", "run": run, "config": "ffmpeg-1-open",
                      "ttff_ms": ffmpeg_first_frame(PATH, slow(limit))})
    if "net" in which:
        http_case("http-loopback", 0, 0)
        http_case("http-8Mbit-40ms", 1_000_000, 40)
        http_case("http-4Mbit-80ms", 500_000, 80)
    if "cache" in which:
        http_case("http-8Mbit-40ms-shared-cache", 1_000_000, 40, cache=True)
        http_case("http-4Mbit-80ms-shared-cache", 500_000, 80, cache=True)


main()
