"""Linux PSS and CPU accounting, following bench/src/measure.rs."""

import ctypes
import errno
import os
import re
import signal
import time
from pathlib import Path


PROC = Path("/proc")
GONE = (errno.ENOENT, errno.ESRCH)


def subreaper():
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0):  # PR_SET_CHILD_SUBREAPER
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


def live(path, binary=False):
    try:
        return path.read_bytes() if binary else path.read_text()
    except OSError as error:
        if error.errno not in GONE:
            raise
        return None


def stat_fields(stat):
    return stat[stat.rfind(")") + 2:].split()


def descendants(root):
    """Include adopted children even if they intentionally leave the process group."""
    snapshot = {}
    children = {}
    for path in PROC.glob("[0-9]*/stat"):
        stat = live(path)
        if stat:
            pid = int(path.parent.name)
            fields = stat_fields(stat)
            snapshot[pid] = fields
            children.setdefault(int(fields[1]), []).append(pid)
    found = {}
    pending = [root]
    while pending:
        pid = pending.pop()
        if pid in snapshot:
            found[pid] = snapshot[pid]
            pending.extend(children.get(pid, ()))
    return found


def browser_process(pid, builds):
    args = live(PROC / str(pid) / "cmdline", binary=True)
    if not args:
        return
    argv = args.decode(errors="replace").rstrip("\0").split("\0")
    try:
        real = Path(os.readlink(PROC / str(pid) / "exe"))
    except FileNotFoundError:
        return
    if real.name not in ("chrome-headless-shell", "chrome", "chromium", "firefox", "firefox-bin"):
        return
    # Chromium may repack its argv into a single display string after exec.
    if re.search(r"(?:^|\s)(?:--type=|-contentproc\b)", " ".join(argv)):
        return
    if str(real) not in builds:
        if "firefox" in real.name:
            ini = live(real.parent / "application.ini") or ""
            build = {key: value for line in ini.splitlines() if "=" in line
                     for key, value in [line.split("=", 1)] if key in ("Version", "BuildID")}
            builds[str(real)] = build
        else:
            builds[str(real)] = {}
    return {"executable": str(real), "argv": argv, "build": builds[str(real)]}


def sample(root, seen, time_zero, browsers, builds):
    start = time.monotonic() - time_zero
    pss = ticks = 0
    processes = descendants(root)
    for pid, fields in processes.items():
        seen[pid] = fields[19]
        # Threads, plus reaped children as in the Rust memory bench. A child
        # exiting mid-snapshot can move its ticks to its parent between reads.
        ticks += sum(map(int, fields[11:15]))
        if fields[0] == "Z":
            continue
        try:
            rollup = live(PROC / str(pid) / "smaps_rollup")
        except OSError as error:
            # A process can exit after the stat read, leaving an empty address space.
            if error.errno == errno.EINVAL:
                continue
            raise
        if rollup:
            pss += int(next(line.split()[1] for line in rollup.splitlines()
                            if line.startswith("Pss:"))) * 1024
        if pid not in browsers:
            browser = browser_process(pid, builds)
            if browser:
                browsers[pid] = browser
    return {"start_seconds": start, "seconds": time.monotonic() - time_zero, "memory_bytes": pss,
            "cpu_seconds": ticks / os.sysconf("SC_CLK_TCK"), "processes": len(processes)}


def stop_owned(proc, seen):
    # This supervisor launches only one worker at a time. As a subreaper it
    # also owns the worker's orphaned descendants, including detached daemons.
    root = os.getpid()
    deadline = time.monotonic() + 5
    while True:
        owned = {pid: fields for pid, fields in descendants(root).items() if pid != root}
        if not owned:
            return
        for pid, fields in owned.items():
            seen[pid] = fields[19]
            if fields[0] == "Z":
                continue
            try:
                fd = os.pidfd_open(pid)
            except OSError as error:
                # The snapshot can outlive a thread-group leader. Rescan instead
                # of signalling a recycled number or aborting the whole sweep.
                if error.errno in (*GONE, errno.EINVAL):
                    continue
                raise
            try:
                stat = live(PROC / str(pid) / "stat")
                if stat and stat_fields(stat)[19] == seen[pid]:
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
            except ProcessLookupError:
                pass
            finally:
                os.close(fd)
        proc.poll()
        if proc.returncode is not None:
            try:
                while os.waitpid(-1, os.WNOHANG)[0]:
                    pass
            except ChildProcessError:
                pass
        if time.monotonic() >= deadline:
            raise RuntimeError(f"owned child cleanup timed out: {sorted(owned)}")
        time.sleep(0.03)


def memory():
    entries = dict(line.split(":", 1) for line in (PROC / "meminfo").read_text().splitlines())
    return {key: int(entries[key].split()[0]) * 1024 for key in ("MemTotal", "MemAvailable")}


def cpu():
    # Exclude guest fields (already counted in user/nice).
    ticks = list(map(int, (PROC / "stat").read_text().splitlines()[0].split()[1:9]))
    return sum(ticks), ticks[3]


def cpu_snapshot():
    total, idle = cpu()
    return total, idle, time.process_time(), time.thread_time()


def trial_cpu(before, after, tree_seconds):
    tick_rate = os.sysconf("SC_CLK_TCK")
    total = (after[0] - before[0]) / tick_rate
    busy = total - (after[1] - before[1]) / tick_rate
    harness = after[2] - before[2]
    sampler = after[3] - before[3]
    unexplained = max(0, busy - tree_seconds - harness)
    if total <= 0:
        raise ValueError("no elapsed machine CPU ticks")
    return {"machine_cpu_capacity_seconds": total, "machine_busy_cpu_seconds": busy,
            "sampler_cpu_seconds": sampler, "fixture_cpu_seconds": harness - sampler,
            "unexplained_cpu_seconds": unexplained, "unexplained_busy_fraction": unexplained / total}


def baseline(seconds):
    total, idle = cpu()
    before = memory()
    time.sleep(seconds)
    after_total, after_idle = cpu()
    return {"seconds": seconds, "before": before, "after": memory(),
            "busy_fraction": 1 - (after_idle - idle) / max(1, after_total - total)}
