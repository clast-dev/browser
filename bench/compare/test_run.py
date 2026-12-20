from argparse import Namespace
import copy
import errno
import json
import os
from pathlib import Path
import select
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import MagicMock, Mock, patch
from urllib.request import Request

from drivers import AgentBrowser, Clast, ToolError, clast_cache, isolated_env, ref
from fixture import Fixture, verify
import linux
from linux import stat_fields, stop_owned, trial_cpu
from report import render, summary
from run import (budget_reasons, HTTP, interrupt_on_signal, plan, publishability, run, settled_metrics,
                 stop_reason, timed, trial)


MATRIX = json.loads(Path(__file__).with_name("matrix.json").read_text())


class CompareTests(unittest.TestCase):
    def test_statistics_use_nearest_rank_and_withhold_small_p95(self):
        self.assertIsNone(summary([], 20))
        self.assertEqual(summary([4, 1, 3, 2], 20),
                         {"n": 4, "min": 1, "median": 2.5, "max": 4, "p95": None})
        self.assertEqual(summary(range(1, 21), 20)["p95"], 19)

    def test_stop_limits(self):
        limits = MATRIX["budgets"]
        mem, reserve = (limits[k] for k in ("memory_stop_bytes", "machine_reserve_bytes"))
        self.assertIsNone(stop_reason(limits, mem - 1, reserve))
        self.assertEqual(stop_reason(limits, mem, reserve), "memory stop limit")
        self.assertEqual(stop_reason(limits, mem - 1, reserve - 1), "VM available-memory stop limit")

    def test_settled_metrics_use_only_sweeps_inside_the_window(self):
        samples = [dict(start_seconds=start, seconds=end, memory_bytes=pss, cpu_seconds=cpu)
                   for start, end, pss, cpu in [(0, 0.1, 900, 2), (1.9, 2.1, 900, 10),
                                                (2.1, 2.2, 60, 11), (3, 3.1, 100, 12),
                                                (4.1, 4.2, 90, 12.5), (4.9, 5.1, 600, 20)]]
        metrics = settled_metrics(samples, {"start_seconds": 2, "end_seconds": 5})
        self.assertEqual(metrics["settled_memory_bytes"], 90)
        self.assertEqual(metrics["settle_cpu_seconds"], 1.5)
        self.assertAlmostEqual(metrics["settle_cpu_sampled_seconds"], 2)

    def test_trial_cpu_separates_harness_and_unexplained_busy_time(self):
        with patch("linux.os.sysconf", return_value=100):
            cpu = trial_cpu((1000, 700, 20, 10), (2000, 1200, 22, 11.5), 1.5)
        self.assertEqual(cpu, {"machine_cpu_capacity_seconds": 10, "machine_busy_cpu_seconds": 5,
                               "sampler_cpu_seconds": 1.5, "fixture_cpu_seconds": 0.5,
                               "unexplained_cpu_seconds": 1.5, "unexplained_busy_fraction": 0.15})

    def test_budget_flags_slow_steps_and_partial_completion(self):
        row = {"scenario": {"sessions": 2, "workflows": 1}, "status": "passed", "workload_ms": 6000,
               "sessions": [{"status": "passed", "steps": [], "workflows": [
                   {"status": "passed", "ms": 6000, "steps": [{"ms": 5001}]}]},
                   {"status": "timeout", "steps": [], "workflows": []}]}
        self.assertEqual(budget_reasons(row, MATRIX["budgets"]),
                         ["step over budget (5001 > 5000)", "timeout rate over budget (0.5 > 0)",
                          "1/2 successful workflows"])
        self.assertEqual(row["workflows_per_minute"], 10)
        self.assertEqual(row["timeout_rate"], 0.5)

    def test_publishability_requires_every_idle_sample_and_clean_complete_vm_run(self):
        baseline = [{"busy_fraction": 0.01}]
        self.assertEqual(publishability(True, "Linux", baseline, [{"unexplained_busy_fraction": 0.10}],
                                        MATRIX, False, None, False, True), [])
        self.assertCountEqual(
            publishability(False, None, baseline + [{"busy_fraction": 0.2}], [{"unexplained_busy_fraction": 0.11}],
                           MATRIX, True, 1, True, False),
            ["dedicated VM and image must be declared", "VM CPU exceeded the idle threshold before a trial",
             "unexplained VM CPU exceeded the threshold during a trial", "smoke configuration",
             "repetition count overridden", "harness or product source tree had uncommitted changes",
             "matrix did not finish"])

    def test_order_rotates_and_smoke_has_only_two_tiers(self):
        full = list(plan(MATRIX, False))
        contenders = {c["id"] for c in MATRIX["contenders"]}
        slots = [c["id"] for _, s, c in full if s["id"] == "clean-idle"]
        self.assertEqual(set(slots[:len(contenders)**2:len(contenders)]), contenders)
        smoke = list(plan(MATRIX, True))
        self.assertEqual(len(smoke), 10)
        self.assertEqual({(r, s["id"]) for r, s, _ in smoke}, {(0, "sessions-1"), (0, "sessions-5")})
        once = list(plan(MATRIX, False, 1))
        self.assertEqual(len(once), 40)
        self.assertEqual(sum(s["workflows"] * s["sessions"] for _, s, _ in once), 95)
        self.assertEqual(len(list(plan(MATRIX, True, 2))), 20)

    def report_data(self):
        matrix = copy.deepcopy(MATRIX)
        matrix["sampling"].update(repetitions=1, minimum_p95_samples=1)
        scenario = next(s for s in matrix["scenarios"] if s["id"] == "sessions-1")
        rows = []
        for contender, value in (("agent-browser", 20), ("clast-chromium", 10), ("clast-firefox", 30)):
            step = {"status": "passed", "name": "submit", "ms": value}
            receipt = {"observations": [{"renderer": "matched"}]}
            flow = {"status": "passed", "steps": [step], "ms": value, "receipt": receipt}
            rows.append({"scenario": scenario, "contender": contender, "status": "passed",
                         "sessions": [{"tabs": [], "workflows": [flow], "steps": []}],
                         "repetition": 0, "peak_memory_bytes": value * 2**20, "settled_memory_bytes": value * 2**20,
                         "cpu_seconds": value, "settle_cpu_seconds": value, "startup_ms": value,
                         "successful_workflows": 1, "workflows_per_minute": 100})
        return {"matrix": matrix, "revision": "test", "repetitions": rows, "machine": {"vm_image": None},
                "memory_method": "PSS", "platform": "linux", "view_mode": "headless", "workload_kind": "deterministic",
                "publishable": True, "publishable_reasons": []}

    def test_report_refuses_relative_claims_and_flags_unmatched_coverage(self):
        data = self.report_data()
        data.update(publishable=False, publishable_reasons=["shared VM"])
        report = render(data)
        self.assertIn("Relative comparisons withheld", report)
        self.assertNotIn("-50.0%", report)
        self.assertIn("Linux headed Chromium", report)
        self.assertIn("No matched agentic peer for Firefox", report)
        data["publishable"] = True
        report = render(data)
        self.assertIn("Informational step timings", report)
        self.assertIn("| sessions-1 | clast-chromium | 10.00 [10.00–10.00], n=1, p95 10.00 (-50.0%) |", report)
        step_row = next(line for line in report.splitlines() if "| clast-chromium | submit |" in line)
        self.assertNotIn("%", step_row)
        tool_row = next(line for line in report.splitlines() if "| clast-chromium | 1/1 |" in line)
        self.assertTrue(tool_row.endswith("100.00 [100.00–100.00], n=1 (+0.0%) |"))

    def test_report_all_statistics_exclude_failed_trials(self):
        data = self.report_data()
        failed = copy.deepcopy(data["repetitions"][1])
        failed.update(status="failed", repetition=1, reason="test failure", peak_memory_bytes=999 * 2**20,
                      settled_memory_bytes=999 * 2**20, cpu_seconds=999, settle_cpu_seconds=999,
                      startup_ms=999, workflows_per_minute=999)
        flow = failed["sessions"][0]["workflows"][0]
        flow["ms"] = flow["steps"][0]["ms"] = 999
        data["repetitions"].append(failed)
        report = render(data)
        self.assertNotIn("999", report)
        self.assertIn("| clast-chromium | 1/2 **Incomplete** |", report)
        self.assertIn("repetition 1: test failure", report)
        self.assertNotIn("-50.0%", report)

    def test_report_requires_matching_renderers_and_comparable_work_for_resource_deltas(self):
        data = self.report_data()
        contender = data["repetitions"][1]
        flow = contender["sessions"][0]["workflows"][0]
        self.assertIn("-50.0%", render(data))
        flow["receipt"]["observations"][0]["renderer"] = "different"
        self.assertNotIn("%)", render(data))
        flow["receipt"]["observations"][0]["renderer"] = "matched"
        contender["workflows_per_minute"] = 110
        self.assertIn("-50.0%", render(data))
        contender["workflows_per_minute"] = 111
        row = next(line for line in render(data).splitlines() if "| clast-chromium | 1/1 |" in line)
        peak, settled, cpu, settle_cpu, startup, rate = row.strip("| ").split(" | ")[-6:]
        for resource in (peak, settled, cpu, settle_cpu):
            self.assertNotIn("%", resource)
        self.assertIn("(-50.0%)", startup)
        self.assertIn("(+11.0%)", rate)

    def test_report_refuses_deltas_when_both_cells_mix_renderers(self):
        data = self.report_data()
        for row in data["repetitions"]:
            row["sessions"][0]["workflows"][0]["receipt"]["observations"].append({"renderer": "other"})
        self.assertNotIn("%)", render(data))

    def test_report_survives_a_baseline_without_completed_work(self):
        data = self.report_data()
        data["repetitions"][0].update(status="failed", successful_workflows=0, workflows_per_minute=0)
        report = render(data)
        self.assertIn("**Incomplete**", report)
        self.assertNotIn("%)", report)

    def test_report_uses_platform_view_mode_workload_and_engine_from_results(self):
        data = self.report_data()
        data.update(platform="macos", view_mode="headed", workload_kind="agent")
        contender = data["matrix"]["contenders"][0]
        contender["engine"] = "webkit"
        data["matrix"]["contenders"] = [contender]
        report = render(data)
        self.assertTrue(report.startswith("# macOS headed agent comparison"))
        self.assertIn("## Agentic peers · webkit · headed", report)

    def test_home_and_xdg_are_private_with_explicit_cache_resolved_from_runner(self):
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, {"HOME": folder}, clear=True):
            state = Path(folder) / "trial"
            state.mkdir()
            cache = clast_cache()
            env = isolated_env(state, cache)
            self.assertEqual(cache, Path(folder) / ".cache/clast-browser")
            self.assertEqual(Path(env["HOME"]), state / "home")
            self.assertTrue(Path(env["HOME"]).is_dir())
            self.assertEqual(env["XDG_CACHE_HOME"], str(state / "cache"))
            self.assertEqual(env["CLAST_BROWSER_CACHE"], str(cache))

    def test_tool_error_for_missing_clast_payload_but_not_for_harness_type_error(self):
        adapter = Clast(Mock())
        adapter.pipe.tool.return_value = [{"type": "text", "text": "unexpected"}]
        with self.assertRaisesRegex(ToolError, "missing tab"):
            timed([], "open", adapter.open, "about:blank")
        with self.assertRaisesRegex(ToolError, "no image"):
            timed([], "screenshot", adapter.screenshot, "tab", Path("unused"))
        steps = []
        with self.assertRaises(TypeError):
            timed(steps, "open", adapter.open)
        self.assertNotIn("status", steps[0])

    def test_deadline_and_measurement_error_continue_but_cleanup_failure_stops(self):
        matrix = copy.deepcopy(MATRIX)
        matrix["scenarios"] = matrix["scenarios"][:1]
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)
            args = Namespace(smoke=False, repetitions=1, out=path / "result.json", vm_image="test",
                             dedicated=True, tools=path, chrome=path / "chrome", bin_dir=path)
            (path / "package-lock.json").write_text("{}")
            idle = {"busy_fraction": 0, "after": {"MemAvailable": 2**40}}
            late = {"seconds": matrix["budgets"]["trial_stop_seconds"], "memory_bytes": 0, "cpu_seconds": 1}
            with (patch("run.installed", return_value=({}, {})), patch("run.machine", return_value={}),
                  patch("run.command", return_value=""), patch("run.linux.subreaper"),
                  patch("run.linux.baseline", side_effect=[ValueError("stat"), idle, idle, idle]),
                  patch("run.linux.cpu_snapshot"),
                  patch("run.linux.trial_cpu", return_value={}), patch("run.linux.memory", return_value=idle["after"]),
                  patch("run.linux.sample", side_effect=[KeyError("stat"), late, ValueError("PSS")]),
                  patch("run.linux.stop_owned", side_effect=[None, None, RuntimeError("still running")]),
                  patch("run.subprocess.Popen") as popen):
                popen.return_value.stdin = MagicMock()
                self.assertEqual(run(args, matrix, lambda: None), 1)
            data = json.loads(args.out.read_text())
        rows = data["repetitions"]
        self.assertEqual([r["status"] for r in rows], ["failed", "failed", "timeout", "failed", "not tested"])
        self.assertIn("baseline measurement failed: ValueError", rows[0]["reason"])
        self.assertIn("measurement failed: KeyError", rows[1]["reason"])
        self.assertEqual(rows[2]["reason"], "trial deadline")
        self.assertNotIn("stop", rows[2])
        self.assertIn("cleanup failed: RuntimeError: still running", rows[3]["cleanup_error"])
        self.assertIn("still running", rows[4]["reason"])
        self.assertEqual(data["effective_sampling"]["repetitions"], 1)
        self.assertIn("repetition count overridden", data["publishable_reasons"])

    @unittest.skipUnless(sys.platform == "linux", "Linux subreaper and pidfds")
    def test_control_signals_reap_worker_and_detached_descendants(self):
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            with self.subTest(signal=sig.name), tempfile.TemporaryDirectory() as folder:
                root = Path(folder) / "probe"
                with subprocess.Popen([sys.executable, __file__, "--signal-probe", str(root)],
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
                    try:
                        self.assertTrue(select.select([proc.stdout], [], [], 10)[0], "worker tree did not start")
                        pids = [int(pid) for pid in proc.stdout.readline().split()]
                        self.assertEqual(len(pids), 3)
                        proc.send_signal(sig)
                        out, err = proc.communicate(timeout=10)
                        self.assertEqual(proc.returncode, 128 + sig, err)
                        self.assertIn(f"interrupted by {sig.name}", out)
                        self.assertFalse([pid for pid in pids if Path(f"/proc/{pid}").exists()])
                    finally:
                        if proc.poll() is None:
                            proc.terminate()
                            proc.communicate(timeout=10)

    def test_success_requires_independent_receipt_ui_and_matching_screenshot(self):
        png = (b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + struct.pack(">II", 1280, 720)
               + b"\x08\x02\x00\x00\x00" + b"\x00\x00\x00\x00IEND\xaeB\x60\x82")
        viewport = [1280, 720, 1]
        options = {"value": "Cedar", "snapshot": "Seat reserved", "confirmation": "Seat reserved", "png": png}
        with Fixture() as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                fixture = f"{server.url}/qa.html?id=case"
                with HTTP.open(fixture) as response:
                    self.assertIn(b"Reserve seat", response.read())
                obs = {"previous": None, "viewport": viewport, "renderer": "test"}
                with HTTP.open(Request(f"{server.url}/observe?id=case", data=json.dumps(obs).encode())):
                    pass
                with HTTP.open(f"{server.url}/receipt?id=case") as response:
                    with self.assertRaisesRegex(ValueError, "submission"):
                        verify(json.load(response), "s1", viewport, **options)
                with HTTP.open(Request(fixture, data=b"name=Cedar&owner=s1")) as response:
                    self.assertIn(b"Seat reserved", response.read())
                with HTTP.open(f"{server.url}/receipt?id=case") as response:
                    receipt = json.load(response)
            finally:
                server.shutdown()
                thread.join()
        verify(receipt, "s1", viewport, **options)
        with self.assertRaisesRegex(ValueError, "confirmation"):
            verify(receipt, "s1", viewport, **dict(options, snapshot="unrelated"))
        with self.assertRaisesRegex(ValueError, "screenshot"):
            verify(receipt, "s1", viewport, **dict(options, png=b""))
        receipt["observations"][0]["previous"] = "s2"
        with self.assertRaisesRegex(ValueError, "storage leaked"):
            verify(receipt, "s1", viewport, **options)

    def test_proc_stat_preserves_parent_and_cpu_field_offsets(self):
        fields = stat_fields("42 (chrome (helper)) S 1 42 42 0 -1 4194560 100 0 0 0 7 3 2 1 20 0 1 0")
        self.assertEqual(fields[1], "1")
        self.assertEqual(sum(map(int, fields[11:15])), 13)

    def test_cleanup_rescans_if_a_pid_stops_being_signalable(self):
        fields = ["S"] + ["0"] * 19
        proc = Mock(returncode=None)
        seen = {}
        with (patch("linux.descendants", side_effect=[{123: fields}, {}]),
              patch("linux.os.pidfd_open", side_effect=OSError(errno.EINVAL, "not a thread-group leader"))):
            stop_owned(proc, seen)
        self.assertEqual(seen, {123: "0"})
        proc.poll.assert_called_once()

    def test_ref_reads_peer_annotations_and_clast_firefox_incarnations(self):
        self.assertEqual(ref('- textbox "Name" [required, ref=e2]', "Name"), "e2")
        self.assertEqual(ref('- textbox "Name" [ref=e1~0.2]', "Name"), "e1~0.2")
        with self.assertRaises(ValueError):
            ref('- text "Name"', "Name")

    def test_agent_browser_opens_and_closes_by_stable_label(self):
        agent = AgentBrowser([], Path("."), {}, 1, [1280, 720, 1])
        with patch.object(agent, "call") as call:
            agent.open("about:blank")
            first = agent.open("http://127.0.0.1/qa.html")
            agent.close(first)
            second = agent.open("http://127.0.0.1/qa.html")
            self.assertNotEqual(first, second)
            call.assert_any_call("tab", "new", "--label", first, "http://127.0.0.1/qa.html")
            call.assert_any_call("tab", "close", first)


def signal_child(ready, *parents):
    pids = [*parents, str(os.getpid())]
    if len(pids) == 3:
        Path(ready).write_text(" ".join(pids))
    else:
        subprocess.Popen([sys.executable, __file__, "--signal-child", ready, *pids], start_new_session=True)
    signal.pause()


def signal_probe(folder):
    ready = Path(folder) / "ready"
    popen = subprocess.Popen
    sample = linux.sample
    announced = False

    def launch_worker(_, **kwargs):
        return popen([sys.executable, __file__, "--signal-child", str(ready)], **kwargs)

    def announce_tree(*args):
        nonlocal announced
        if not announced and ready.exists():
            pids = ready.read_text()
            if pids:
                print(pids, flush=True)
                announced = True
        return sample(*args)

    linux.subreaper()
    with (interrupt_on_signal() as interrupted, patch("run.subprocess.Popen", side_effect=launch_worker),
          patch("run.linux.sample", side_effect=announce_tree)):
        config = {"folder": folder, "scenario": MATRIX["scenarios"][0],
                  "contender": MATRIX["contenders"][0], "repetition": 0}
        row = trial(config, MATRIX["budgets"], 0.02, {}, interrupted)
        print(row.get("reason"), flush=True)
        if row.get("cleanup_error"):
            print(row["cleanup_error"], file=sys.stderr)
            return 1
        return 128 + interrupted() if interrupted() else 1


if __name__ == "__main__":
    if sys.argv[1:2] == ["--signal-probe"]:
        sys.exit(signal_probe(sys.argv[2]))
    if sys.argv[1:2] == ["--signal-child"]:
        signal_child(*sys.argv[2:])
    else:
        unittest.main()
