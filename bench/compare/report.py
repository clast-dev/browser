"""Absolute summaries and gated, like-for-like changes for schema v1."""

import math
import statistics


def summary(values, minimum_p95):
    values = sorted(values)
    if not values:
        return None
    return {"n": len(values), "median": statistics.median(values), "min": values[0], "max": values[-1],
            "p95": values[math.ceil(0.95 * len(values)) - 1]
            if minimum_p95 is not None and len(values) >= minimum_p95 else None}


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
            and renderers(rows) == renderers(baseline) and len(renderers(rows)) <= 1)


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
    platform = {"linux": "Linux", "macos": "macOS"}.get(data["platform"], data["platform"])
    mode, workload = data["view_mode"], data["workload_kind"]
    lines = [f"# {platform} {mode} {workload} comparison ({data['revision'][:12]})", "",
             f"Memory method: {data['memory_method']}. Median [min–max]. p95 at n≥{minimum} except for throughput.",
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
               ("settle_cpu_seconds", 1), ("startup_ms", 1), ("workflows_per_minute", 1)]
    for group, label in (("agentic", "Agentic peers"), ("reference", "Reference")):
        engines = dict.fromkeys(c["engine"] for c in matrix["contenders"] if c["table"] == group)
        for engine in engines:
            baseline_id = matrix["baselines"].get(f"{group}/{engine}")
            contenders = [c for c in matrix["contenders"] if c["engine"] == engine and c["table"] == group]
            if group == "reference":
                contenders += [c for c in matrix["contenders"]
                               if c["engine"] == engine and c["table"] == "agentic" and c["tool"] == "clast"]
            versions = ", ".join(f"{c['id']} {c['version']} ({engine} {c['build']})" for c in contenders)
            lines += [f"## {label} · {engine} · {mode}", "",
                      f"Tools: {versions}. Baseline: {baseline_id or 'none'}.",
                      "Relative changes require completed work with matched renderers. Memory and CPU changes also "
                      "require median throughput within 10%, where measured.", "",
                      "| Scenario | Tool | Trials passed | Workflows passed | Errors | Timeouts | Peak MiB | Settled MiB | Total CPU s | Settle CPU s | Startup ms | Workflows/min |",
                      "|---|---|---|---:|---:|---:|---|---|---|---|---|---|"]
            steps, workflows = [], []
            for scenario in matrix["scenarios"]:
                name = scenario["id"]
                cell = [r for r in repetitions if r["scenario"]["id"] == name]
                base_rows = [r for r in cell if r["contender"] == baseline_id]
                base_passed = [r for r in base_rows if r["status"] == "passed"]
                for tool in contenders:
                    rows = [r for r in cell if r["contender"] == tool["id"]]
                    if not rows:
                        continue
                    passed = [r for r in rows if r["status"] == "passed"]
                    done = sum(r.get("successful_workflows", 0) for r in rows)
                    expected = len(rows) * scenario["workflows"] * scenario["sessions"]
                    errors = sum(r.get("errors", 0) for r in rows)
                    timeouts = sum(r.get("timeouts", 0) for r in rows)
                    rate = metric(passed, "workflows_per_minute", 1, None)
                    base_rate = metric(base_passed, "workflows_per_minute", 1, None)
                    comparable_work = ((rate is None and base_rate is None)
                                       or (rate and base_rate and base_rate["median"] > 0
                                           and abs(rate["median"] - base_rate["median"]) <= 0.10 * base_rate["median"]))
                    paired = (allowed and tool["id"] != baseline_id and equivalent(rows, base_rows, count)
                              and tool["build"] == next(c["build"] for c in contenders if c["id"] == baseline_id))
                    values = []
                    for key, scale in metrics:
                        p95 = None if key == "workflows_per_minute" else minimum
                        delta = paired and (comparable_work or key in ("startup_ms", "workflows_per_minute"))
                        values.append(format_metric(metric(passed, key, scale, p95),
                                                    metric(base_passed, key, scale, p95) if delta else None))
                    trials = f"{len(passed)}/{len(rows)}" + (" **Incomplete**" if len(passed) != len(rows) else "")
                    lines.append(f"| {name} | {tool['id']} | {trials} | {done}/{expected} "
                                 f"| {errors} | {timeouts} | " + " | ".join(values) + " |")
                    samples = step_samples(passed)
                    if whole := samples.pop("whole workflow", []):
                        baseline_whole = step_samples(base_passed).get("whole workflow", []) if paired else []
                        stat = format_metric(summary(whole, minimum), summary(baseline_whole, minimum))
                        workflows.append(f"| {name} | {tool['id']} | {stat} |")
                    for step, values in sorted(samples.items()):
                        steps.append(f"| {name} | {tool['id']} | {step} | {describe(summary(values, minimum))} |")
            if engine == "firefox" and group == "agentic" and not baseline_id:
                lines += ["", "No matched agentic peer for Firefox. This comparison is incomplete."]
            if workflows:
                lines += ["", "| Scenario | Tool | Whole workflow ms |", "|---|---|---|", *workflows]
            if steps:
                lines += ["", "Informational step timings", "",
                          "| Scenario | Tool | Step | Successful response ms |", "|---|---|---|---|", *steps]
            lines.append("")
    lines += ["## Failed trials", ""]
    for row in repetitions:
        if row["status"] not in ("passed", "not tested"):
            reasons = [row.get("reason"), row.get("cleanup_error"), row.get("build_error"), *row.get("budget_violations", []),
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
