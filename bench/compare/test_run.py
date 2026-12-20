import copy
import errno
import json
from pathlib import Path
import struct
import threading
import unittest
from unittest.mock import Mock, patch
from urllib.request import Request

from drivers import AgentBrowser, ref
from fixture import Fixture, verify
from linux import stat_fields, stop_owned
from report import render, summary
from run import budget_reasons, HTTP, plan, publishability, stop_reason


MATRIX = json.loads(Path(__file__).with_name("matrix.json").read_text())


class CompareTests(unittest.TestCase):
    def test_statistics_use_nearest_rank_and_withhold_small_p95(self):
        self.assertIsNone(summary([], 20))
        self.assertEqual(summary([4, 1, 3, 2], 20),
                         {"n": 4, "min": 1, "median": 2.5, "max": 4, "p95": None})
        self.assertEqual(summary(range(1, 21), 20)["p95"], 19)

    def test_stop_limits(self):
        limits = MATRIX["budgets"]
        mem, reserve, secs = (limits[k] for k in ("memory_stop_bytes", "machine_reserve_bytes",
                                                  "trial_stop_seconds"))
        self.assertIsNone(stop_reason(limits, secs - 1, mem - 1, reserve))
        self.assertEqual(stop_reason(limits, secs - 1, mem, reserve), "memory stop limit")
        self.assertEqual(stop_reason(limits, secs - 1, mem - 1, reserve - 1),
                         "VM available-memory stop limit")
        self.assertEqual(stop_reason(limits, secs, mem - 1, reserve), "trial deadline")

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
        self.assertEqual(publishability(True, "Linux", baseline, MATRIX, False, False, True), [])
        self.assertEqual(len(publishability(False, None, baseline + [{"busy_fraction": 0.2}],
                                            MATRIX, True, True, False)), 5)

    def test_order_rotates_and_smoke_has_only_two_tiers(self):
        full = list(plan(MATRIX, False))
        contenders = {c["id"] for c in MATRIX["contenders"]}
        slots = [c["id"] for _, s, c in full if s["id"] == "clean-idle"]
        self.assertEqual(set(slots[:len(contenders)**2:len(contenders)]), contenders)
        smoke = list(plan(MATRIX, True))
        self.assertEqual(len(smoke), 10)
        self.assertEqual({(r, s["id"]) for r, s, _ in smoke}, {(0, "sessions-1"), (0, "sessions-5")})

    def test_report_refuses_relative_claims_and_flags_unmatched_coverage(self):
        matrix = copy.deepcopy(MATRIX)
        matrix["sampling"]["repetitions"] = 1
        scenario = matrix["scenarios"][0]
        rows = [{"scenario": scenario, "contender": contender, "status": "passed", "sessions": [],
                 "repetition": 0, "peak_memory_bytes": mib * 2**20}
                for contender, mib in (("agent-browser", 20), ("clast-chromium", 10))]
        data = {"matrix": matrix, "revision": "test", "repetitions": rows, "machine": {"vm_image": None},
                "memory_method": "PSS", "publishable": False, "publishable_reasons": ["shared VM"]}
        report = render(data)
        self.assertIn("Relative comparisons withheld", report)
        self.assertNotIn("-50.0%", report)
        self.assertIn("Linux headed Chromium", report)
        data["publishable"] = True
        self.assertIn("-50.0%", render(data))
        rows[1]["status"] = "failed"
        self.assertNotIn("-50.0%", render(data))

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


if __name__ == "__main__":
    unittest.main()
