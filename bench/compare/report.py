"""Absolute summaries and gated, like-for-like changes for schema v1."""

import math
import statistics


def summary(values, minimum_p95):
    values = sorted(values)
    if not values:
        return None
    return {"n": len(values), "median": statistics.median(values), "min": values[0], "max": values[-1],
            "p95": values[math.ceil(0.95 * len(values)) - 1] if len(values) >= minimum_p95 else None}


def describe(stat):
    if not stat:
        return "—"
    text = f"{stat['median']:.2f} [{stat['min']:.2f}–{stat['max']:.2f}], n={stat['n']}"
    if stat["p95"] is not None:
        text += f", p95 {stat['p95']:.2f}"
    return text


def renderers(rows):
    return {observation["renderer"] for row in rows for session in row["sessions"]
            for entry in session["tabs"] + session["workflows"]
            for observation in entry.get("receipt", {}).get("observations", [])}


def equivalent(rows, baseline, count):
    if len(rows) != count or len(baseline) != count:
        return False
    return (all(row["status"] == "passed" for row in rows + baseline)
            and {row["repetition"] for row in rows} == {row["repetition"] for row in baseline}
            and renderers(rows) == renderers(baseline))


def metric(rows, key, scale, minimum):
    return summary([row[key] / scale for row in rows if key in row], minimum)


def format_metric(stat, base):
    text = describe(stat)
    if stat and base and base["median"] > 0:
        change = (stat["median"] / base["median"] - 1) * 100
        text += f" ({change:+.1f}%)"
    return text


def render(data):
    matrix = data["matrix"]
    repetitions = data["repetitions"]
    minimum = matrix["sampling"]["minimum_p95_samples"]
    count = matrix["sampling"]["repetitions"]
    allowed = data.get("publishable") is True
    lines = [f"# Headless comparison ({data['revision'][:12]})", "",
             f"Memory method: {data['memory_method']}. Median [min–max], with p95 at n≥{minimum}.",
             f"VM image: {data['machine']['vm_image'] or 'unspecified'}. Viewport: {matrix['viewport']}.", ""]
    machine = data["machine"]
    if "affinity" in machine:
        lines += [f"{machine['os']}. {len(machine['affinity'])} logical CPUs "
                  f"({', '.join(machine['cpu_models']) or 'unknown model'}), "
                  f"{machine['memory_bytes'] / 2**30:.2f} GiB RAM. Desktop session "
                  f"{machine['desktop_session']}.", ""]
    if not allowed:
        lines += ["Relative comparisons withheld.",
                  "Reasons: " + "; ".join(data["publishable_reasons"]), ""]
    metrics = [("peak_memory_bytes", 2**20), ("settled_memory_bytes", 2**20), ("cpu_seconds", 1),
               ("startup_ms", 1), ("workflows_per_minute", 1)]
    for label, engines in (("Agentic peers", ("chromium", "firefox")), ("Playwright reference", ("chromium",))):
        for engine in engines:
            group = "agentic" if label == "Agentic peers" else "reference"
            baseline_id = matrix["baselines"].get(f"{group}/{engine}")
            contenders = [c for c in matrix["contenders"] if c["engine"] == engine and c["table"] == group]
            if group == "reference":
                contenders += [c for c in matrix["contenders"] if c["id"] == "clast-chromium"]
            if not contenders:
                continue
            versions = ", ".join(f"{c['id']} {c['version']} ({engine} {c['build']})" for c in contenders)
            lines += [f"## {label} · {engine} · headless", "",
                      f"Tools: {versions}. Baseline: {baseline_id or 'none'}.",
                      "Resource changes require completed work with matched renderers and, where measured, "
                      "median throughput within 10%.", "",
                      "| Scenario | Tool | Trials passed | Workflows passed | Errors | Timeouts | Peak MiB | Settled MiB | CPU s | Startup ms | Workflows/min |",
                      "|---|---|---:|---:|---:|---:|---|---|---|---|---|"]
            latency = []
            for scenario in matrix["scenarios"]:
                name = scenario["id"]
                cell = [r for r in repetitions if r["scenario"]["id"] == name]
                base_rows = [r for r in cell if r["contender"] == baseline_id]
                for tool in contenders:
                    rows = [r for r in cell if r["contender"] == tool["id"] and r["status"] != "not tested"]
                    if not rows:
                        continue
                    passed = [r for r in rows if r["status"] == "passed"]
                    done = sum(r.get("successful_workflows", 0) for r in rows)
                    expected = len(rows) * scenario["workflows"] * scenario["sessions"]
                    errors = sum(r.get("errors", 0) for r in rows)
                    timeouts = sum(r.get("timeouts", 0) for r in rows)
                    paired = (allowed and tool["id"] != baseline_id and equivalent(rows, base_rows, count)
                              and tool["build"] == next(c["build"] for c in contenders if c["id"] == baseline_id))
                    rate = metric(passed, "workflows_per_minute", 1, minimum)
                    base_rate = metric(base_rows, "workflows_per_minute", 1, minimum)
                    comparable_work = not rate or (base_rate and
                                                   abs(rate["median"] / base_rate["median"] - 1) <= 0.10)
                    values = []
                    for key, scale in metrics:
                        delta = paired and (key not in {"peak_memory_bytes", "settled_memory_bytes", "cpu_seconds"}
                                            or comparable_work)
                        values.append(format_metric(metric(rows, key, scale, minimum),
                                                    metric(base_rows, key, scale, minimum) if delta else None))
                    lines.append(f"| {name} | {tool['id']} | {len(passed)}/{len(rows)} | {done}/{expected} "
                                 f"| {errors} | {timeouts} | " + " | ".join(values) + " |")
                    samples = step_samples(rows)
                    baseline_samples = step_samples(base_rows) if paired else {}
                    for step, values in sorted(samples.items()):
                        stat = format_metric(summary(values, minimum),
                                             summary(baseline_samples.get(step, []), minimum))
                        latency.append(f"| {name} | {tool['id']} | {step} | {stat} |")
            if latency:
                lines += ["", "| Scenario | Tool | Step | Successful response ms |", "|---|---|---|---|", *latency]
            lines.append("")
    lines += ["## Failed trials", ""]
    for row in repetitions:
        if row["status"] not in ("passed", "not tested"):
            reasons = [row.get("reason"), row.get("build_error"), *row.get("budget_violations", []),
                       *(s.get("reason") for s in row.get("sessions", []))]
            lines.append(f"- {row['scenario']['id']} / {row['contender']} / repetition {row['repetition']}: "
                         + "; ".join(dict.fromkeys(reason for reason in reasons if reason)))
    if lines[-1] == "":
        lines.append("None.")
    lines += ["", "## Not tested", ""]
    lines.extend(f"- {item['cell']}: {item['reason']}" for item in matrix["not_tested"])
    coverage = {(r["scenario"]["id"], r["contender"]) for r in repetitions}
    for scenario in matrix["scenarios"]:
        for tool in matrix["contenders"]:
            cell = (scenario["id"], tool["id"])
            if cell not in coverage:
                lines.append(f"- {cell[0]} / {cell[1]}: no trial in this run")
    for row in repetitions:
        if row["status"] == "not tested":
            lines.append(f"- {row['scenario']['id']} / {row['contender']} / repetition {row['repetition']}: "
                         f"{row['reason']}")
    return "\n".join(lines)


def step_samples(rows):
    samples = {}
    for row in rows:
        for session in row.get("sessions", []):
            flows = session["workflows"]
            steps = session["steps"] + [step for flow in flows for step in flow["steps"]]
            for step in steps:
                if step["status"] == "passed":
                    samples.setdefault(step["name"], []).append(step["ms"])
            for flow in flows:
                if flow["status"] == "passed":
                    samples.setdefault("whole workflow", []).append(flow["ms"])
    return samples
