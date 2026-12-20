#!/usr/bin/env python3
"""Run or report the deterministic headless comparison matrix."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlencode
from urllib.request import build_opener, ProxyHandler

from drivers import clast_cache, driver, isolated_env, start_clast, ToolError
from fixture import Fixture, verify
import linux
from report import render


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
MATRIX = HERE / "matrix.json"
SCHEMA_VERSION = 1
HTTP = build_opener(ProxyHandler({}))
RETRYABLE_SNAPSHOTS = ("page navigated during snapshot; retry", "page changed during snapshot; retry")
ERRORS = (OSError, ValueError, ToolError, subprocess.TimeoutExpired)


@contextmanager
def interrupt_on_signal():
    received = None

    def remember(signum, _):
        nonlocal received
        if received is None:
            received = signum

    # Defer interruption until the supervisor can stop and reap the whole tree.
    previous = {sig: signal.signal(sig, remember) for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    try:
        yield lambda: received
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def millis(start):
    return round((time.monotonic() - start) * 1000, 3)


def write_json(path, data):
    pending = path.with_suffix(".tmp")
    pending.write_text(json.dumps(data, indent=2) + "\n")
    pending.replace(path)


def timed(steps, name, call, *args):
    start = time.monotonic()
    step = {"name": name}
    steps.append(step)
    try:
        result = call(*args)
        step["status"] = "passed"
        return result
    except ERRORS as error:
        step["status"] = "timeout" if is_timeout(error) else "failed"
        raise
    finally:
        step["ms"] = millis(start)


def is_timeout(error):
    return isinstance(error, (TimeoutError, subprocess.TimeoutExpired))


def record_error(row, error):
    row.update(status="timeout" if is_timeout(error) else "failed",
               reason=f"{type(error).__name__}: {error}")


def receipt(config, query, form=False):
    deadline = time.monotonic() + 2
    while True:
        with HTTP.open(f"{config['base']}/receipt?{query}", timeout=2) as response:
            data = json.load(response)
        if (data.get("observations") and (not form or data.get("submissions"))
                or time.monotonic() >= deadline):
            return data
        time.sleep(0.03)


def session(config, folder, env):
    folder.mkdir()
    adapter = driver(config, folder, env)
    adapter.open("about:blank")
    return adapter


def exercise(config, index, adapter, start_barrier):
    scenario = config["scenario"]
    task = config["fixture"]
    folder = Path(config["folder"]) / f"s{index}"
    session_id = f"{config['id']}-s{index}"
    result = {"session": session_id, "steps": [], "workflows": [], "tabs": [], "status": "passed"}
    steps = result["steps"]
    start_barrier.wait()
    try:
        for i in range(scenario["idle_tabs"]):
            query = urlencode({"id": f"{session_id}-tab{i}", "session": session_id})
            tab = timed(steps, "open", adapter.open, f"{config['base']}/{task['page']}?{query}")
            data = receipt(config, query)
            result["tabs"].append({"tab": tab, "receipt": data})
            verify(data, session_id, config["viewport"])
        if scenario.get("close_tabs"):
            for entry in reversed(result["tabs"]):
                timed(steps, "close", adapter.close, entry["tab"])
        for i in range(scenario["workflows"]):
            case = f"{session_id}-flow{i}"
            flow = {"case": case, "status": "passed", "steps": []}
            result["workflows"].append(flow)
            flow_start = time.monotonic()
            try:
                tab = workflow(config, adapter, session_id, case, folder / f"flow{i}.png", flow)
            except ERRORS as error:
                record_error(flow, error)
                raise
            finally:
                flow["ms"] = millis(flow_start)
            if i + 1 < scenario["workflows"]:
                timed(steps, "close", adapter.close, tab)
    except ERRORS as error:
        record_error(result, error)
    return result


def observe_snapshot(adapter, tab, text, retry_log):
    deadline = time.monotonic() + 2
    while True:
        try:
            snapshot = adapter.snapshot(tab)
            if text in snapshot or time.monotonic() >= deadline:
                return snapshot
        except ToolError as error:
            if not any(text in str(error) for text in RETRYABLE_SNAPSHOTS) or time.monotonic() >= deadline:
                raise
            retry_log.append(str(error))
        time.sleep(0.03)


def workflow(config, adapter, session_id, case, path, flow):
    task, steps = config["fixture"], flow["steps"]
    query = urlencode({"id": case, "session": session_id})
    tab = timed(steps, "open", adapter.open, f"{config['base']}/{task['page']}?{query}")
    retries = flow["snapshot_retries"] = []
    snapshot = timed(steps, "inspect", observe_snapshot, adapter, tab, task["form_heading"], retries)
    flow["form_snapshot"] = snapshot
    if task["form_heading"] not in snapshot:
        raise ValueError(f"workshop form missing from snapshot: {snapshot[:500]!r}")
    timed(steps, "fill", adapter.fill, tab, snapshot, task["input"], task["value"])
    timed(steps, "submit", adapter.click, tab, snapshot, task["submit"])
    snapshot = timed(steps, "verify_ui", observe_snapshot, adapter, tab, task["confirmation"], retries)
    flow["confirmation_snapshot"] = snapshot
    timed(steps, "screenshot", adapter.screenshot, tab, path)
    flow["receipt"] = receipt(config, query, form=True)
    flow["screenshot"] = str(path.relative_to(config["folder"]))
    verify(flow["receipt"], session_id, config["viewport"], value=task["value"],
           snapshot=snapshot, confirmation=task["confirmation"], png=path.read_bytes())
    return tab


def work(config):
    linux.subreaper()
    output = Path(config["folder"])
    row = {"status": "passed", "sessions": []}
    state = Path(config["state"])
    env = isolated_env(state, config["clast_cache"])
    try:
        if config["contender"]["tool"] == "clast":
            env.update(start_clast(config, state, env))
        count = config["scenario"]["sessions"]
        with ThreadPoolExecutor(max_workers=count) as pool:
            futures = [pool.submit(session, config, output / f"s{i}", env) for i in range(count)]
            adapters = [future.result() for future in futures]
            ready = time.monotonic()
            row["startup_ms"] = round((ready - config["started"]) * 1000, 3)
            barrier = threading.Barrier(count)
            futures = [pool.submit(exercise, config, i, adapter, barrier)
                       for i, adapter in enumerate(adapters)]
            row["sessions"] = [future.result() for future in futures]
            row["workload_ms"] = millis(ready)
        settle_start = time.monotonic() - config["started"]
        time.sleep(config["settle"])
        row["settle_window"] = {"start_seconds": settle_start, "end_seconds": settle_start + config["settle"]}
    except ERRORS as error:
        record_error(row, error)
    write_json(output / "worker.json", row)
    # Keep controllers alive through the runner's final sample.
    sys.stdin.read()


def stop_reason(budgets, pss, available):
    if pss >= budgets["memory_stop_bytes"]:
        return "memory stop limit"
    if available < budgets["machine_reserve_bytes"]:
        return "VM available-memory stop limit"
    return None


def budget_reasons(row, budgets):
    sessions = row["sessions"]
    flows = [f for s in sessions for f in s["workflows"]]
    steps = [step for unit in sessions + flows for step in unit["steps"]]
    scenario = row["scenario"]
    expected = scenario["sessions"] * scenario["workflows"]
    succeeded = sum(f["status"] == "passed" for f in flows)
    errors = sum(s["status"] == "failed" for s in sessions) if sessions else int(row["status"] == "failed")
    timeouts = sum(s["status"] == "timeout" for s in sessions) if sessions else int(row["status"] == "timeout")
    row.update(expected_workflows=expected, successful_workflows=succeeded, errors=errors,
               timeouts=timeouts, retryable_tool_errors=sum(len(f.get("snapshot_retries", [])) for f in flows))
    denominator = expected or scenario["sessions"]
    row["error_rate"] = errors / denominator
    row["timeout_rate"] = timeouts / denominator
    if expected and row.get("workload_ms", 0) > 0:
        row["workflows_per_minute"] = succeeded * 60000 / row["workload_ms"]
    violations = []
    for label, measured, limit in [
        ("startup", row.get("startup_ms", 0), budgets["startup_ms"]),
        ("step", max((s["ms"] for s in steps), default=0), budgets["step_ms"]),
        ("workflow", max((f["ms"] for f in flows), default=0), budgets["workflow_ms"]),
        ("error rate", row["error_rate"], budgets["error_rate"]),
        ("timeout rate", row["timeout_rate"], budgets["timeout_rate"]),
    ]:
        if measured > limit:
            violations.append(f"{label} over budget ({measured:g} > {limit:g})")
    if expected != succeeded:
        violations.append(f"{succeeded}/{expected} successful workflows")
    return violations


def settled_metrics(samples, window):
    settled = [point for point in samples
               if window["start_seconds"] <= point["start_seconds"] and point["seconds"] < window["end_seconds"]]
    if len(settled) < 2:
        raise ValueError("fewer than two samples in the settle window")
    first, last = settled[0], settled[-1]
    return {"settled_memory_bytes": statistics.median(point["memory_bytes"] for point in settled),
            "settle_cpu_seconds": max(0, last["cpu_seconds"] - first["cpu_seconds"]),
            "settle_cpu_sampled_seconds": last["start_seconds"] - first["start_seconds"]}


def trial(config, budgets, interval, builds, interrupted):
    folder = Path(config["folder"])
    folder.mkdir()
    request = folder / "request.json"
    receipt_file = folder / "worker.json"
    samples, seen, browsers = [], {}, {}
    row = {"status": "failed", "sessions": [], "scenario": config["scenario"],
           "contender": config["contender"]["id"], "repetition": config["repetition"],
           "artifact_dir": folder.name, "samples": samples}
    stop = failure = cleanup_error = None
    worker = {}
    with tempfile.TemporaryDirectory(prefix="cb-", dir="/tmp") as state, (folder / "worker.log").open("w") as log:
        config["state"] = state
        started = config["started"] = time.monotonic()
        write_json(request, config)
        proc = None
        try:
            cpu_before = linux.cpu_snapshot()
            proc = subprocess.Popen([sys.executable, __file__, "--worker", str(request)],
                                    stdin=subprocess.PIPE, stdout=log, stderr=log)
            while not interrupted():
                point = linux.sample(proc.pid, seen, started, browsers, builds)
                samples.append(point)
                stop = stop_reason(budgets, point["memory_bytes"], linux.memory()["MemAvailable"])
                if stop:
                    break
                if point["seconds"] >= budgets["trial_stop_seconds"]:
                    failure = "trial deadline"
                    break
                if receipt_file.exists():
                    worker = json.loads(receipt_file.read_text())
                    if "settle_window" in worker:
                        row.update(settled_metrics(samples, worker["settle_window"]))
                    break
                if proc.poll() is not None:
                    break
                time.sleep(interval)
            if samples:
                row.update(linux.trial_cpu(cpu_before, linux.cpu_snapshot(), samples[-1]["cpu_seconds"]))
        except Exception as error:
            failure = f"measurement failed: {type(error).__name__}: {error}"
        finally:
            if proc is not None:
                try:
                    with proc.stdin:
                        linux.stop_owned(proc, seen)
                except Exception as error:
                    cleanup_error = f"owned child cleanup failed: {type(error).__name__}: {error}"
    row.update(browsers=list(browsers.values()), owned_pids=list(seen))
    row.update(worker)
    if interrupted():
        failure = f"interrupted by {signal.Signals(interrupted()).name}"
    if stop or failure or not worker:
        row.update(status="timeout" if failure == "trial deadline" and not stop else "failed",
                   reason=stop or failure or f"worker exited {proc.returncode}, see worker.log")
    if cleanup_error:
        row.update(status="failed", cleanup_error=cleanup_error)
    if stop or cleanup_error:
        row["stop"] = cleanup_error or stop
    if samples:
        row["peak_memory_bytes"] = max(point["memory_bytes"] for point in samples)
        row["cpu_seconds"] = samples[-1]["cpu_seconds"]
    if row["status"] == "passed":
        expected = config["contender"]["build"]
        observed = {browser["build"].get("Version") for browser in browsers.values()}
        if observed != {expected}:
            row["build_error"] = f"expected {expected}, observed {sorted(map(str, observed))}"
    row["budget_violations"] = budget_reasons(row, budgets)
    if (row["budget_violations"] or row.get("build_error")) and row["status"] == "passed":
        row["status"] = "failed"
    return row


def publishability(dedicated, image, baselines, rows, matrix, smoke, repetitions, dirty, complete):
    reasons = []
    if not dedicated or not image:
        reasons.append("dedicated VM and image must be declared")
    if any(b["busy_fraction"] > matrix["budgets"]["baseline_busy_fraction"] for b in baselines):
        reasons.append("VM CPU exceeded the idle threshold before a trial")
    if any(row.get("unexplained_busy_fraction", 0) > matrix["budgets"]["trial_unexplained_busy_fraction"]
           for row in rows):
        reasons.append("unexplained VM CPU exceeded the threshold during a trial")
    if smoke:
        reasons.append("smoke configuration")
    if repetitions is not None:
        reasons.append("repetition count overridden")
    if dirty:
        reasons.append("harness or product source tree had uncommitted changes")
    if not complete:
        reasons.append("matrix did not finish")
    return reasons


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True, timeout=20).strip()


def machine(image):
    os_release = Path("/etc/os-release")
    cpuinfo = Path("/proc/cpuinfo").read_text()
    cpu_names = sorted({line.split(":", 1)[1].strip() for line in cpuinfo.splitlines()
                        if line.startswith(("model name", "Hardware")) and ":" in line})
    return {"os": platform.platform(), "distribution": os_release.read_text() if os_release.exists() else None,
            "vm_image": image, "cpu_models": cpu_names, "affinity": sorted(os.sched_getaffinity(0)),
            "memory_bytes": linux.memory()["MemTotal"],
            "desktop_session": os.environ.get("XDG_SESSION_TYPE", "unspecified"),
            "display_available": bool(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")),
            "drm_devices": {item.parent.parent.name: {"vendor": item.read_text().strip(),
                                                      "device": (item.parent / "device").read_text().strip()}
                            for item in Path("/sys/class/drm").glob("card*/device/vendor")},
            "python": platform.python_version(), "node": command("node", "--version")}


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def installed(args, matrix):
    chrome_build = command(args.chrome, "--version")
    if chrome_build.split()[-1] != matrix["chromium"]:
        raise ValueError(f"expected Clast-pinned Chromium {matrix['chromium']}, got {chrome_build}")
    tools = args.tools / "node_modules"
    pins = {"agent-browser": "agent-browser", "playwright-mcp": "@playwright/mcp",
            "playwright": "playwright"}
    metadata = {}
    for contender in matrix["contenders"]:
        tool = contender["tool"]
        if tool == "clast":
            exe = args.bin_dir / "clast-browser"
            version = command(exe, "--version")
            if version.split()[-1] != contender["version"]:
                raise ValueError(f"Clast version mismatch: {version}")
            info = {"version": version, "binary_sha256": sha256(exe)}
        else:
            package = tools / pins[tool]
            manifest = json.loads((package / "package.json").read_text())
            version = manifest["version"]
            if version != contender["version"]:
                raise ValueError(f"{tool} {version} does not match pin {contender['version']}")
            info = {"version": version}
            if tool == "playwright-mcp":
                info["engine_client_version"] = manifest["dependencies"]["playwright-core"]
        metadata[contender["id"]] = info
    return metadata, {str(args.chrome.resolve()): {"Version": matrix["chromium"],
                                                  "sha256": sha256(args.chrome)}}


def plan(matrix, smoke, repetitions=None):
    excluded = set()
    if smoke:
        excluded = {item["id"] for item in matrix["scenarios"]} - set(matrix["smoke"]["scenarios"])
    count = matrix["smoke"]["repetitions"] if smoke else matrix["sampling"]["repetitions"]
    if repetitions is not None:
        count = repetitions
    contenders = matrix["contenders"]
    for repeat in range(count):
        for scenario_idx, scenario in enumerate(matrix["scenarios"]):
            if scenario["id"] in excluded:
                continue
            offset = (repeat + scenario_idx) % len(contenders)
            for contender in contenders[offset:] + contenders[:offset]:
                yield repeat, scenario, contender


def run(args, matrix, interrupted):
    linux.subreaper()
    tools, builds = installed(args, matrix)
    cache = str(clast_cache())
    dirty = bool(command("git", "status", "--porcelain"))
    budget = dict(matrix["budgets"])
    sampling = dict(matrix["sampling"])
    if args.smoke:
        budget["memory_stop_bytes"] = matrix["smoke"]["memory_stop_bytes"]
        sampling.update({k: matrix["smoke"][k] for k in ("repetitions", "settle_seconds", "baseline_seconds")})
    if args.repetitions is not None:
        sampling["repetitions"] = args.repetitions
    results = args.out.with_suffix(".artifacts")
    if args.out.exists():
        raise FileExistsError(args.out)
    results.mkdir(parents=True)
    trials = list(plan(matrix, args.smoke, args.repetitions))
    data = {"schema_version": SCHEMA_VERSION, "matrix": matrix, "matrix_sha256": sha256(MATRIX),
            "fixture": {"version": matrix["fixture"]["version"], "sha256": sha256(HERE / "qa.html")},
            "platform": matrix["platform"], "view_mode": matrix["view_mode"],
            "workload_kind": matrix["workload_kind"], "model": None, "revision": command("git", "rev-parse", "HEAD"),
            "created_utc": datetime.now(timezone.utc).isoformat(), "machine": machine(args.vm_image),
            "cache": "fresh profiles and processes, warm or uncontrolled OS file cache",
            "dedicated": args.dedicated, "tools": tools, "memory_method": "linux-proc-smaps-rollup-pss",
            "cpu_method": "proc-stat-user-system-plus-reaped-children",
            "npm_lock_sha256": sha256(args.tools / "package-lock.json"),
            "effective_budgets": budget, "effective_sampling": sampling,
            "artifact_directory": results.name, "repetitions": [], "baselines": []}
    settings = {"timeout": budget["rpc_stop_seconds"], "settle": sampling["settle_seconds"],
                "viewport": matrix["viewport"], "fixture": matrix["fixture"], "bin_dir": str(args.bin_dir),
                "tools": str(args.tools), "chrome": str(args.chrome), "clast_cache": cache}
    failed_stop = None

    def save(complete):
        reasons = publishability(args.dedicated, args.vm_image, data["baselines"], data["repetitions"], matrix,
                                 args.smoke, args.repetitions, dirty, complete)
        data.update(publishable=not reasons, publishable_reasons=reasons)
        write_json(args.out, data)

    save(False)
    with Fixture() as fixture:
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        try:
            for position, (repeat, scenario, contender) in enumerate(trials):
                name = f"{position:03}-{scenario['id']}-{contender['id']}"
                if interrupted():
                    failed_stop = failed_stop or f"interrupted by {signal.Signals(interrupted()).name}"
                row = {"contender": contender["id"], "scenario": scenario, "repetition": repeat}
                if failed_stop:
                    row.update(status="not tested", reason=f"run stopped: {failed_stop}")
                else:
                    try:
                        baseline = linux.baseline(sampling["baseline_seconds"])
                    except Exception as error:
                        row.update(status="failed", errors=1,
                                   reason=f"baseline measurement failed: {type(error).__name__}: {error}")
                    else:
                        data["baselines"].append(baseline)
                        if baseline["after"]["MemAvailable"] < (budget["memory_stop_bytes"]
                                                                 + budget["machine_reserve_bytes"]):
                            failed_stop = "VM available memory below ceiling plus reserve"
                            row.update(status="not tested", reason=failed_stop)
                        elif interrupted():
                            row.update(status="not tested", reason=f"interrupted by {signal.Signals(interrupted()).name}")
                        else:
                            config = dict(settings, base=fixture.url, folder=str(results / name), id=str(position),
                                          scenario=scenario, contender=contender, repetition=repeat)
                            row = trial(config, budget, sampling["pss_interval_seconds"], builds, interrupted)
                            failed_stop = row.get("stop")
                        row["baseline_index"] = len(data["baselines"]) - 1
                data["repetitions"].append(row)
                print(f"{name}: {row['status']}", flush=True)
                save(False)
        finally:
            fixture.shutdown()
    save(not failed_stop and not interrupted())
    if interrupted():
        return 128 + interrupted()
    return int(any(row["status"] != "passed" for row in data["repetitions"]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--out", type=Path)
    mode.add_argument("--report", type=Path)
    mode.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--tools", type=Path)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--chrome", type=Path)
    parser.add_argument("--dedicated", action="store_true")
    parser.add_argument("--vm-image")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--repetitions", type=int, help="override repetitions (withholds relative comparisons)")
    args = parser.parse_args()
    if args.worker:
        work(json.loads(args.worker.read_text()))
        return 0
    if args.report:
        data = json.loads(args.report.read_text())
        if data.get("schema_version") != SCHEMA_VERSION:
            parser.error("unsupported results schema")
        print(render(data))
        return 0
    if sys.platform != "linux" or not args.tools or not args.chrome:
        parser.error("running requires Linux, --tools and --chrome")
    if args.out.suffix != ".json":
        parser.error("--out must end in .json")
    if args.repetitions is not None and args.repetitions < 1:
        parser.error("--repetitions must be positive")
    for name in ("out", "tools", "chrome", "bin_dir"):
        setattr(args, name, getattr(args, name).resolve())
    with interrupt_on_signal() as interrupted:
        return run(args, json.loads(MATRIX.read_text()), interrupted)


if __name__ == "__main__":
    sys.exit(main())
