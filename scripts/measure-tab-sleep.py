#!/usr/bin/env python3
"""Measure the native shell with 20 fixture tabs, before and after idle sleep."""

import argparse
import json
from pathlib import Path
import subprocess
import sys


BROWSER = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(BROWSER / "prototypes" / "embedded-view"))
from measure import process_tree


def sample(pid, label):
    processes = [
        process
        for process in process_tree(pid)
        if process["pid"] == pid or process["name"].startswith("com.apple.WebKit.")
    ]
    return {
        "label": label,
        "footprint_mib": round(sum(p["footprint_mb"] for p in processes), 1),
        "processes": processes,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sample", nargs=2, metavar=("PID", "PHASE"), help=argparse.SUPPRESS)
    parser.add_argument("--trials", type=int, default=3)
    args = parser.parse_args()
    if args.sample:
        pid, label = args.sample
        print(json.dumps(sample(int(pid), label)))
        return
    lock = Path.home() / ".cache" / "clast-native-window.lock"
    for trial in range(1, args.trials + 1):
        result = subprocess.run(
            [
                "lockf", "-t", "2400", str(lock),
                "env", "BROWSER_GATE_WAIT_SECONDS=2400", "browser-gate", "run", "--",
                "cargo", "test", "--locked", "-p", "clast-browser-shell", "--test",
                "tab_sleep", "--", "--memory",
            ],
            cwd=BROWSER,
            stdout=subprocess.PIPE,
            text=True,
        )
        print(result.stdout, file=sys.stderr, end="")
        result.check_returncode()
        samples = [json.loads(line.removeprefix("SAMPLE ")) for line in result.stdout.splitlines() if line.startswith("SAMPLE ")]
        if [sample["label"] for sample in samples] != ["all-awake", "19-asleep"]:
            raise RuntimeError(f"Missing a sample in trial {trial}")
        print(json.dumps({"trial": trial, "samples": samples}), flush=True)


if __name__ == "__main__":
    main()
