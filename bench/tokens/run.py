# /// script
# requires-python = ">=3.11"
# dependencies = ["anthropic==2.10.0"]
# ///
"""Token bench (#614): tokens per completed task for three browser tool modes.

Each run gives one model one task on a fixture page, with one of three tool
sets over the real clast-browser-mcp server:

  full      navigate, snapshot, click, type; every snapshot is the whole tree
  filtered  the same, but snapshot takes interactive_only and contains filters
  workflow  snapshot, workflow and evidence; actions go in workflow steps

A run succeeds when the tab's final snapshot contains every expected string.
Results append to a JSONL file, so an interrupted run resumes where it
stopped and the budget counts what earlier invocations spent.

  uv run run.py --dry-run                 # check tasks with scripted solutions, no model
  uv run run.py --out results/run.jsonl   # the measurement; needs ANTHROPIC_API_KEY
  uv run run.py --report results/run.jsonl
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
BROWSER = HERE.parent.parent
MODES = ("full", "filtered", "workflow")
MODELS = ("claude-sonnet-5-5", "claude-haiku-5-5")
EFFORT = "medium"
MAX_TOKENS = 8000
MAX_TURNS = 40
# Automatic prompt caching with a 1-hour TTL. `--cache proxy` sends no
# breakpoint, for API proxies that set their own (the API allows four, and
# rejects a top-level breakpoint whose TTL differs from one already set).
CACHE = {"type": "ephemeral", "ttl": "1h"}
# USD per million tokens: input, 1h cache write (2x input), cache read, output.
# Sonnet 5.5's cache read is the published $0.10; Haiku 5.5's is taken as 0.1x
# input. Haiku's prices hold for prompts up to 100K tokens; above that every
# rate is taken as 5x ($0.50 / $2.50 published for input and output).
PRICES = {
    "claude-sonnet-5-5": (2.00, 4.00, 0.10, 10.00),
    "claude-haiku-5-5": (0.10, 0.20, 0.01, 0.50),
}
LONG_PROMPT = {"claude-haiku-5-5": (100_000, 5.0)}

SYSTEM = (
    "You operate a web browser through tools. Tab {tab} is already open at {url}. "
    "Complete the user's task on that page. Do not ask questions; there is no one to answer. "
    "When the task is done, or you cannot finish it, reply with one short sentence and stop calling tools."
)


# ---------------------------------------------------------------- services


def serve_pages() -> tuple[http.server.ThreadingHTTPServer, str]:
    handler = functools.partial(QuietHandler, directory=str(HERE / "pages"))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


def start_daemon(bin_dir: Path, state: Path) -> subprocess.Popen:
    sock = state / "browser.sock"
    proc = subprocess.Popen(
        [str(bin_dir / "clast-browserd"), "--socket", str(sock), "--state-dir", str(state)],
        stdout=subprocess.DEVNULL,
        stderr=open(state / "daemon.log", "w"),
    )
    deadline = time.time() + 120  # the first start may download Chromium
    while not (sock.exists() and (state / "owner-token").exists()):
        if proc.poll() is not None or time.time() > deadline:
            stop(proc)
            sys.exit(f"clast-browserd did not start; see {state / 'daemon.log'}")
        time.sleep(0.1)
    return proc


def stop(proc: subprocess.Popen):
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


class Mcp:
    """One clast-browser-mcp process, so each run gets a fresh workspace."""

    def __init__(self, bin_dir: Path, state: Path):
        env = {**os.environ, "CLAST_BROWSER_STATE_DIR": str(state), "CLAST_BROWSER_SOCKET": str(state / "browser.sock")}
        env.pop("CLAST_BROWSER_TOKEN", None)
        self.proc = subprocess.Popen(
            [str(bin_dir / "clast-browser-mcp")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
            text=True,
        )
        self.next_id = 0
        self.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "token-bench", "version": "0"}})
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.proc.stdin.flush()
        self.tools = {t["name"]: t for t in self.request("tools/list", {})["tools"]}

    def request(self, method: str, params: dict) -> dict:
        self.next_id += 1
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("clast-browser-mcp exited")
            msg = json.loads(line)
            if msg.get("id") == self.next_id:
                if "error" in msg:
                    raise RuntimeError(msg["error"])
                return msg["result"]

    def call(self, name: str, args: dict) -> tuple[list[dict], bool]:
        result = self.request("tools/call", {"name": name, "arguments": args})
        return result.get("content", []), bool(result.get("isError"))

    def text(self, name: str, args: dict) -> str:
        content, _ = self.call(name, args)
        return "\n".join(c.get("text", "") for c in content)

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            stop(self.proc)


# ---------------------------------------------------------------- tool modes


FILTER_PROPS = {
    "interactive_only": {"type": "boolean", "description": "Only elements that carry a ref."},
    "contains": {"type": "string", "description": "Only lines containing this text (case-insensitive)."},
}


def model_tools(mcp: Mcp, mode: str) -> list[dict]:
    names = {"full": ["navigate", "snapshot", "click", "type"], "filtered": ["navigate", "snapshot", "click", "type"], "workflow": ["snapshot", "workflow", "evidence"]}[mode]
    tools = []
    for name in names:
        t = mcp.tools[name]
        schema = json.loads(json.dumps(t["inputSchema"]))
        description = t["description"]
        if mode == "filtered" and name == "snapshot":
            schema["properties"].update(FILTER_PROPS)
            description += " Filters cut it down: interactive_only keeps only elements with refs, contains keeps lines with that text; both together keep lines matching either."
        tools.append({"name": name, "description": description, "input_schema": schema})
    return tools


def filter_snapshot(text: str, interactive_only: bool, contains: str | None) -> str:
    """Keep the url and untrusted-content marker lines, then the lines the filters select."""
    if not interactive_only and not contains:
        return text
    lines = text.split("\n")
    marker = [i for i, l in enumerate(lines) if not l.lstrip().startswith("- ")]
    needle = (contains or "").lower()
    kept = [
        l
        for i, l in enumerate(lines)
        if i in marker or (interactive_only and "[ref=" in l) or (needle and needle in l.lower())
    ]
    return "\n".join(kept)


def run_tool(mcp: Mcp, mode: str, name: str, args: dict) -> tuple[list[dict], bool]:
    if mode == "filtered" and name == "snapshot":
        only = bool(args.pop("interactive_only", False))
        contains = args.pop("contains", None)
        content, err = mcp.call(name, args)
        if not err:
            content = [{"type": "text", "text": filter_snapshot(c.get("text", ""), only, contains)} if c.get("type") == "text" else c for c in content]
        return content, err
    return mcp.call(name, args)


def error_code(content: list[dict], is_error: bool) -> str | None:
    """The error code of a failed call, such as stale_ref. A workflow whose step
    failed answers normally, with `step N of M failed` and the code on the next
    line, so it counts as an error too."""
    text = "\n".join(c.get("text", "") for c in content if c.get("type") == "text")
    lines = text.split("\n")
    if lines and re.match(r"step \d+ of \d+ failed", lines[0]):
        lines = lines[1:]
    elif not is_error:
        return None
    m = re.match(r"(\w+):", lines[0]) if lines else None
    return m.group(1) if m else "unknown"


def to_blocks(content: list[dict]) -> list[dict]:
    blocks = []
    for c in content:
        if c.get("type") == "image":
            blocks.append({"type": "image", "source": {"type": "base64", "media_type": c["mimeType"], "data": c["data"]}})
        else:
            blocks.append({"type": "text", "text": c.get("text", "") or "(empty)"})
    return blocks or [{"type": "text", "text": "(empty)"}]


# ---------------------------------------------------------------- checking


def check(mcp: Mcp, tab: str, expect: list[str], grace: float = 2.0) -> tuple[bool, str]:
    deadline = time.time() + grace
    while True:
        snap = mcp.text("snapshot", {"tab": tab})
        if all(e in snap for e in expect):
            return True, snap
        if time.time() > deadline:
            return False, snap
        time.sleep(0.25)


def find_ref(snapshot: str, name: str) -> str:
    for line in snapshot.split("\n"):
        if f'"{name}"' in line:
            m = re.search(r"\[ref=(e\d+(?:~\d+)?)\]", line)
            if m:
                return m.group(1)
    raise LookupError(f"no element named {name!r} with a ref")


def solve(mcp: Mcp, tab: str, steps: list[list[str]]):
    for step in steps:
        if step[0] == "wait":
            if not check(mcp, tab, [step[1]], grace=5.0)[0]:
                raise TimeoutError(f"text {step[1]!r} never appeared")
            continue
        ref = find_ref(mcp.text("snapshot", {"tab": tab}), step[1])
        args = {"tab": tab, "ref": ref} | ({"text": step[2]} if step[0] == "type" else {})
        _, err = mcp.call(step[0], args)
        if err:
            raise RuntimeError(f"{step} failed")


def open_task(mcp: Mcp, base: str, task: dict) -> tuple[str, str]:
    url = f"{base}/{task['page']}"
    opened = mcp.text("open", {"url": url})
    tab = re.search(r"opened tab (\S+)", opened).group(1)
    return tab, url


# ---------------------------------------------------------------- the agent


def cost(model: str, u: dict) -> float:
    """The cost of one request's usage (or of a sum, priced as one request)."""
    i, w, r, o = PRICES[model]
    limit, factor = LONG_PROMPT.get(model, (None, 1.0))
    if limit is not None and u["input"] + u["cache_write"] + u["cache_read"] <= limit:
        factor = 1.0
    return factor * (u["input"] * i + u["cache_write"] * w + u["cache_read"] * r + u["output"] * o) / 1e6


def upper_tokens(value) -> int:
    """More tokens than `value` can take: one per character of its JSON, where
    non-ASCII is escaped to six characters, and an image's base64 is far longer
    than its token cost. 2,000 more covers what an API proxy adds."""
    return len(json.dumps(value)) + 2_000


def worst_case(model: str, prompt: int) -> float:
    """An upper bound on a request of at most `prompt` prompt tokens, all billed
    as cache writes, with a full max_tokens reply."""
    return cost(model, {"input": 0, "cache_write": prompt, "cache_read": 0, "output": MAX_TOKENS})


def agent_run(client, model: str, mode: str, mcp: Mcp, base: str, task: dict, budget, cache: str) -> dict:
    """`budget.reserve(usd)` books a request's worst case before it is sent, and
    `budget.settle(reserved, actual)` replaces it with the billed cost."""
    tab, url = open_task(mcp, base, task)
    tools = model_tools(mcp, mode)
    messages = [{"role": "user", "content": task["prompt"]}]
    usage = {"input": 0, "cache_write": 0, "cache_read": 0, "output": 0}
    calls = errors = turns = 0
    error_codes: dict[str, int] = {}
    run_cost = 0.0
    # The next request's prompt size, from above: the last prompt as billed,
    # plus the reply and the tool results appended to it since.
    pending = upper_tokens([SYSTEM.format(tab=tab, url=url), tools, messages])
    stop = "turn_limit"
    started = time.time()
    while turns < MAX_TURNS:
        reserved = worst_case(model, pending)
        if budget.left() < reserved:
            stop = "budget"
            break
        budget.reserve(reserved)
        turns += 1
        resp = client.messages.create(
            model=model,
            max_tokens=MAX_TOKENS,
            system=SYSTEM.format(tab=tab, url=url),
            tools=tools,
            messages=messages,
            thinking={"type": "adaptive"},
            output_config={"effort": EFFORT},
            **({"cache_control": CACHE} if cache == "auto" else {}),
        )
        u = resp.usage
        this = {
            "input": u.input_tokens,
            "cache_write": u.cache_creation_input_tokens or 0,
            "cache_read": u.cache_read_input_tokens or 0,
            "output": u.output_tokens,
        }
        billed = cost(model, this)
        budget.settle(reserved, billed)
        run_cost += billed
        for k, v in this.items():
            usage[k] += v
        last_prompt = this["input"] + this["cache_write"] + this["cache_read"]
        messages.append({"role": "assistant", "content": resp.content})
        if resp.stop_reason != "tool_use":
            stop = resp.stop_reason
            break
        results = []
        for block in resp.content:
            if block.type != "tool_use":
                continue
            calls += 1
            try:
                content, err = run_tool(mcp, mode, block.name, dict(block.input))
            except Exception as e:  # a broken MCP call is the run's problem, not the model's
                if mcp.proc.poll() is not None:
                    # The server is gone: an infrastructure failure, not a model one.
                    # Raising leaves the run unrecorded (its spend is in the sidecar).
                    raise RuntimeError("clast-browser-mcp exited during the run") from e
                content, err = [{"type": "text", "text": f"tool failed: {e}"}], True
            code = error_code(content, err)
            if code:
                errors += 1
                error_codes[code] = error_codes.get(code, 0) + 1
            results.append({"type": "tool_result", "tool_use_id": block.id, "content": to_blocks(content), "is_error": err})
        messages.append({"role": "user", "content": results})
        pending = last_prompt + this["output"] + upper_tokens(results)
    ok, _ = check(mcp, tab, task["expect"])
    mcp.call("close", {"tab": tab})  # workspaces outlive their MCP connection
    return {
        "model": model,
        "mode": mode,
        "task": task["id"],
        "success": ok,
        "stop": stop,
        "turns": turns,
        "tool_calls": calls,
        "tool_errors": errors,
        "error_codes": error_codes,
        "usage": usage,
        "tokens": sum(usage.values()),
        "cost_usd": round(run_cost, 6),
        "seconds": round(time.time() - started, 1),
        "settings": {"effort": EFFORT, "thinking": "adaptive", "max_tokens": MAX_TOKENS, "max_turns": MAX_TURNS, "prompt_cache": "automatic, 1h" if cache == "auto" else "set by the proxy"},
    }


# ---------------------------------------------------------------- report


def report(rows: list[dict], spent: float | None = None) -> str:
    """`spent` is every response paid for, from the sidecar, including runs
    that were interrupted and never recorded."""
    out = [
        "| Model | Mode | Completed | Tokens per completed task | Cost per completed task | Tool calls per task | Tool errors | Mean turns |",
        "| --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for model in MODELS:
        for mode in MODES:
            rs = [r for r in rows if r["model"] == model and r["mode"] == mode]
            if not rs:
                continue
            done = sum(r["success"] for r in rs)
            tokens = sum(r["tokens"] for r in rs)
            usd = sum(r["cost_usd"] for r in rs)
            per = lambda v, fmt: fmt.format(v / done) if done else "n/a"
            out.append(
                f"| {model} | {mode} | {done}/{len(rs)} | {per(tokens, '{:,.0f}')} | {per(usd, '${:.4f}')} "
                f"| {sum(r['tool_calls'] for r in rs) / len(rs):.1f} | {sum(r['tool_errors'] for r in rs)} "
                f"| {sum(r['turns'] for r in rs) / len(rs):.1f} |"
            )
    total = sum(r["cost_usd"] for r in rows)
    out.append("")
    extra = f" (${spent:.2f} with interrupted runs)" if spent is not None and spent - total > 0.005 else ""
    out.append(f"Runs: {len(rows)}. Spent: ${total:.2f}{extra}. Tokens count uncached input, cache writes, cache reads and output.")
    return "\n".join(out)


# ---------------------------------------------------------------- main


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, help="JSONL results file; existing rows are kept and skipped")
    ap.add_argument("--dry-run", action="store_true", help="solve every task with its scripted solution, no model calls")
    ap.add_argument("--report", type=Path, help="print the table for a results file and exit")
    ap.add_argument("--models", default=",".join(MODELS))
    ap.add_argument("--modes", default=",".join(MODES))
    ap.add_argument("--tasks", help="comma-separated task ids (default: all)")
    ap.add_argument("--budget", type=float, default=30.0, help="hard cap in USD across the results file (default 30)")
    ap.add_argument("--cache", choices=("auto", "proxy"), default="auto", help="auto: one top-level 1h breakpoint; proxy: none, the API proxy sets them")
    ap.add_argument("--bin-dir", type=Path, default=BROWSER / "target" / "release")
    args = ap.parse_args()

    if args.report:
        rows = [json.loads(l) for l in args.report.read_text().splitlines() if l.strip()]
        sidecar = args.report.with_suffix(".spend")
        print(report(rows, sum(float(l) for l in sidecar.read_text().split()) if sidecar.exists() else None))
        return

    tasks = json.loads((HERE / "tasks.json").read_text())
    if args.tasks:
        keep = set(args.tasks.split(","))
        tasks = [t for t in tasks if t["id"] in keep]
    server, base = serve_pages()
    state = Path(tempfile.mkdtemp(prefix="token-bench-"))
    daemon = start_daemon(args.bin_dir, state)
    try:
        if args.dry_run:
            dry_run(args, state, base, tasks)
        else:
            measure(args, state, base, tasks)
    finally:
        stop(daemon)
        server.shutdown()
        shutil.rmtree(state, ignore_errors=True)


def dry_run(args, state: Path, base: str, tasks: list[dict]):
    failed = 0
    for task in tasks:
        mcp = Mcp(args.bin_dir, state)
        try:
            tab, _ = open_task(mcp, base, task)
            solve(mcp, tab, task["solution"])
            ok, snap = check(mcp, tab, task["expect"])
            print(f"{'ok  ' if ok else 'FAIL'} {task['id']}: final snapshot {len(snap)} chars, interactive-only {len(filter_snapshot(snap, True, None))} chars")
            if not ok:
                failed += 1
                print(snap)
        except Exception as e:
            failed += 1
            print(f"FAIL {task['id']}: {e}")
        finally:
            mcp.close()
    sys.exit(1 if failed else 0)


def measure(args, state: Path, base: str, tasks: list[dict]):
    import anthropic

    if not args.out:
        sys.exit("--out is required for a measurement")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    rows = [json.loads(l) for l in args.out.read_text().splitlines() if l.strip()] if args.out.exists() else []
    done = {(r["model"], r["mode"], r["task"]) for r in rows}
    budget = Budget(args.budget, args.out.with_suffix(".spend"), rows)
    client = anthropic.Anthropic(max_retries=4)
    models, modes = args.models.split(","), args.modes.split(",")
    for model in models:
        for task in tasks:
            for mode in modes:
                if (model, mode, task["id"]) in done:
                    continue
                mcp = Mcp(args.bin_dir, state)
                try:
                    row = agent_run(client, model, mode, mcp, base, task, budget, args.cache)
                finally:
                    mcp.close()
                if row["stop"] == "budget":
                    # Unfinished: not recorded, so a rerun with a larger cap retries it.
                    # Its spend is already in the sidecar.
                    print(f"budget of ${args.budget:.2f} reached in {model} {mode} {task['id']}; stopping", file=sys.stderr)
                    print(report(rows, budget.spent))
                    return
                rows.append(row)
                with args.out.open("a") as f:
                    f.write(json.dumps(row) + "\n")
                print(f"{model} {mode:8} {task['id']:28} {'ok  ' if row['success'] else 'FAIL'} {row['tokens']:>8,} tok ${row['cost_usd']:.4f}  total ${budget.spent:.2f}", flush=True)
    print(report(rows, budget.spent))


class Budget:
    """The hard cap. Each request's worst case is appended to a sidecar file
    before it is sent, and the difference to its billed cost after, so a
    request interrupted in flight stays counted at its worst case when the
    measurement resumes (the run itself is retried)."""

    def __init__(self, cap: float, path: Path, rows: list[dict]):
        self.cap, self.path = cap, path
        if not path.exists():  # results from before the sidecar existed
            path.write_text("".join(f"{r['cost_usd']}\n" for r in rows))
        self.spent = sum(float(l) for l in path.read_text().split())

    def left(self) -> float:
        return self.cap - self.spent

    def reserve(self, usd: float):
        self._add(usd)

    def settle(self, reserved: float, billed: float):
        self._add(billed - reserved)

    def _add(self, usd: float):
        self.spent += usd
        with self.path.open("a") as f:
            f.write(f"{usd:.6f}\n")
            f.flush()
            os.fsync(f.fileno())


if __name__ == "__main__":
    main()
