#!/usr/bin/env python3
"""Drive one embedded-view host and measure it (throwaway, #616).

Usage: measure.py <variant-name> <path-to-host-executable> [--no-capture]

Writes results/<variant>.json and, unless --no-capture, results/<variant>.mp4
built from window-only screenshots (screencapture -l), so nothing outside the
host window is recorded.
"""

import ctypes
import json
import pathlib
import queue
import shutil
import struct
import subprocess
import sys
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
RESULTS = HERE / "results"
LATENCY_PAGE = (HERE / "pages" / "latency.html").as_uri()
PAGES = [
    "https://en.wikipedia.org/wiki/Web_browser",
    "https://developer.mozilla.org/en-US/docs/Web/HTML",
    "https://news.ycombinator.com/",
    "https://www.youtube.com/",
]
LIBSYSTEM = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
LIBSYSTEM.responsibility_get_pid_responsible_for_pid.restype = ctypes.c_int


def footprint_mb(pid):
    """Physical footprint (what Activity Monitor calls Memory), in MB."""
    buf = ctypes.create_string_buffer(512)
    if LIBSYSTEM.proc_pid_rusage(pid, 2, buf) != 0:  # RUSAGE_INFO_V2
        if subprocess.run(["kill", "-0", str(pid)], capture_output=True).returncode:
            return None  # exited since the ps snapshot
        raise OSError(f"proc_pid_rusage failed for pid {pid}")
    return struct.unpack_from("<Q", buf, 72)[0] / 2**20  # ri_phys_footprint


def seconds(etime):
    """ps's elapsed time, [[dd-]hh:]mm:ss, in seconds."""
    days, _, rest = etime.rpartition("-")
    total = 0
    for part in rest.split(":"):
        total = total * 60 + int(part)
    return total + int(days or 0) * 86400


def process_tree(root):
    """The host and every process it spawned or that serves it.

    CEF helpers are children of the host. WebKit's WebContent, Networking and
    GPU processes are XPC services parented to launchd; macOS attributes them
    to the host's responsible process (the terminal that launched an
    unbundled host), so they are matched by that process and by having
    started after the host.
    """
    rows = subprocess.run(
        ["ps", "-axo", "pid=,ppid=,etime=,rss=,comm="], capture_output=True, text=True
    ).stdout.splitlines()
    procs = {}
    for row in rows:
        pid, ppid, etime, rss, comm = row.split(None, 4)
        procs[int(pid)] = (int(ppid), seconds(etime), int(rss) / 1024, comm)
    responsible_of = LIBSYSTEM.responsibility_get_pid_responsible_for_pid
    root_age, root_responsible = procs[root][1], responsible_of(root)
    tree = {root}
    changed = True
    while changed:
        changed = False
        for pid, (ppid, age, _, comm) in procs.items():
            if pid in tree:
                continue
            responsible = responsible_of(pid)
            webkit_service = (
                "com.apple.WebKit." in comm
                and responsible in (root, root_responsible)
                and age <= root_age
            )
            if ppid in tree or responsible == root or webkit_service:
                tree.add(pid)
                changed = True
    out = []
    for pid in sorted(tree):
        footprint = footprint_mb(pid) if pid in procs else None
        if footprint is not None:
            _, _, rss, comm = procs[pid]
            out.append(
                {"pid": pid, "name": pathlib.Path(comm).name, "rss_mb": round(rss, 1),
                 "footprint_mb": round(footprint, 1)}
            )
    return out


def sample(root, label):
    procs = process_tree(root)
    return {
        "label": label,
        "processes": len(procs),
        "footprint_mb": round(sum(p["footprint_mb"] for p in procs), 1),
        "rss_mb": round(sum(p["rss_mb"] for p in procs), 1),
        "detail": procs,
    }


class Host:
    def __init__(self, exe):
        self.proc = subprocess.Popen(
            [exe, ",".join([LATENCY_PAGE, *PAGES])],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1,
        )
        # A reader thread, so expect() can time out while the host is silent.
        self.lines = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.proc.stdout:
            self.lines.put(line.strip())
        self.lines.put(None)

    def send(self, line):
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def expect(self, *prefixes, timeout=60):
        deadline = time.time() + timeout
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.time()))
            except queue.Empty:
                raise TimeoutError(prefixes) from None
            if line is None:
                raise RuntimeError("host exited")
            if line.startswith(prefixes):
                return line


def load(host, url, timeout=90):
    """Navigate and wait for the next LOADED or FAILED line.

    The reported URL is the final one, so a redirect is reported, not awaited.
    """
    host.send(f"load {url}")
    line = host.expect("LOADED", "FAILED", timeout=timeout)
    loaded = line.split(" ", 2)[2] if line.count(" ") >= 2 else ""
    if line.startswith("FAILED"):
        raise RuntimeError(f"{url}: {line}")
    if loaded.rstrip("/") != url.rstrip("/"):
        print(f"note: {url} ended at {loaded}", file=sys.stderr)
    return line


class Recorder(threading.Thread):
    def __init__(self, window, out_dir):
        super().__init__(daemon=True)
        self.window, self.out_dir, self.frames, self.stop = window, out_dir, 0, False

    def run(self):
        shutil.rmtree(self.out_dir, ignore_errors=True)
        self.out_dir.mkdir(parents=True)
        self.started = time.monotonic()
        while not self.stop:
            path = self.out_dir / f"{self.frames:05d}.png"
            subprocess.run(["screencapture", "-x", "-o", f"-l{self.window}", str(path)])
            self.frames += 1
            time.sleep(0.2)
        self.elapsed = time.monotonic() - self.started

    @property
    def rate(self):
        """Frames per second actually captured, so the video plays in real time."""
        return self.frames / self.elapsed


def percentile(values, q):
    values = sorted(values)
    return round(values[min(len(values) - 1, int(q * len(values)))], 1)


def latency_stats(payload):
    """Host-clock round trips: native event posted -> page signal received.

    Each includes one page-to-host message, so it is an upper bound on the
    input path. handler_to_frame is measured inside the page on one clock.
    """
    def dist(values):
        return {"p50": percentile(values, 0.5), "p95": percentile(values, 0.95)} if values else None

    stats = {}
    for kind in ("key", "click"):
        posted = [p["t0"] for p in payload["posted"] if p["kind"] == kind]
        acks = {
            step: [a["t"] for a in payload["acks"] if a["message"] == f"{step} {kind}"]
            for step in ("handler", "frame")
        }
        # Acks are paired with posts by order, which is only valid when none
        # was dropped.
        if not len(posted) == len(acks["handler"]) == len(acks["frame"]):
            raise RuntimeError(f"{kind}: {len(posted)} posted, acks {len(acks['handler'])}/{len(acks['frame'])}")
        stats[kind] = {
            "posted": len(posted),
            "received": len(acks["handler"]),
            "frames_received": len(acks["frame"]),
            "post_to_handler_ack_ms": dist([t - t0 for t, t0 in zip(acks["handler"], posted)]),
            "post_to_frame_ack_ms": dist([t - t0 for t, t0 in zip(acks["frame"], posted)]),
            "handler_to_frame_in_page_ms": dist(
                [p["handlerToFrameMs"] for p in payload["page"] if p["kind"] == kind]
            ),
        }
    return stats


def main():
    variant, exe = sys.argv[1], sys.argv[2]
    capture = "--no-capture" not in sys.argv
    if capture and not shutil.which("ffmpeg"):
        sys.exit("ffmpeg is needed for the capture; install it or pass --no-capture")
    RESULTS.mkdir(exist_ok=True)
    host = Host(exe)
    ready = host.expect("READY")
    fields = dict(kv.split("=") for kv in ready.split()[1:])
    pid, window = int(fields["pid"]), int(fields["window"])
    result = {"variant": variant, "loads": {}, "memory": []}
    recorder = None
    if capture:
        recorder = Recorder(window, RESULTS / f"{variant}-frames")
        recorder.start()

    load(host, "about:blank")
    time.sleep(6)
    result["memory"].append(sample(pid, "idle (about:blank)"))

    peak = None
    for url in PAGES:
        result["loads"][url] = load(host, url)
        time.sleep(4)
        s = sample(pid, f"after {url}")
        peak = s if peak is None or s["footprint_mb"] > peak["footprint_mb"] else peak
    time.sleep(4)
    result["memory"].append(sample(pid, "settled after all pages"))
    result["memory"].append(dict(peak, label="highest per-page sample: " + peak["label"]))

    host.send("resize 800 560")
    host.expect("RESIZED")
    time.sleep(1)
    host.send("resize 1100 720")
    host.expect("RESIZED")

    load(host, LATENCY_PAGE)
    time.sleep(1)
    host.send("latency 30")
    line = host.expect("LATENCY", "FAILED")
    if line.startswith("FAILED"):
        raise RuntimeError(line)
    payload = json.loads(line.split(" ", 1)[1])
    result["latency"] = latency_stats(payload)
    time.sleep(1)

    host.send("quit")
    try:
        host.proc.wait(timeout=20)
    except subprocess.TimeoutExpired:
        host.proc.kill()
    (RESULTS / f"{variant}.json").write_text(json.dumps(result, indent=2) + "\n")
    if recorder:
        recorder.stop = True
        recorder.join()
        subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-y", "-framerate", f"{recorder.rate:.3f}",
             "-i", str(recorder.out_dir / "%05d.png"), "-vf", "scale=1280:-2",
             "-pix_fmt", "yuv420p", str(RESULTS / f"{variant}.mp4")],
            check=True,
        )
    summary = {k: v for k, v in result.items() if k != "memory"}
    summary["memory"] = [{k: m[k] for k in ("label", "processes", "footprint_mb", "rss_mb")} for m in result["memory"]]
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
