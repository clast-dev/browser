"""python3 -m unittest discover -s browser/bench/tokens  (no browser, no model)"""

import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import run


def usage(prompt: int, output: int = 0) -> dict:
    return {"input": 0, "cache_write": prompt, "cache_read": 0, "output": output}


def result(mode, task, repetition=None, tokens=100, success=True):
    row = dict(model=run.MODELS[0], mode=mode, task=task, tokens=tokens,
               cost_usd=tokens / 1000, success=success, stop="end_turn",
               tool_calls=2, tool_errors=0, turns=1)
    if repetition is not None:
        row["repetition"] = repetition
    return row


class RepetitionTest(unittest.TestCase):
    def test_resume_preserves_legacy_spend_and_retries_only_unfinished_repetitions(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "results.jsonl"
            old = result("full", "task")
            finished_failure = result("full", "task", 0, success=False)
            out.write_text("".join(json.dumps(r) + "\n" for r in (old, finished_failure)))
            args = SimpleNamespace(out=out, bin_dir=None, models=run.MODELS[0],
                                   modes="full", repeats=3, budget=0.35, cache="proxy")
            balances = []

            def fake_run(client, model, mode, mcp, base, task, budget, cache):
                balances.append(round(budget.left(), 6))
                row = result(mode, task["id"])
                if budget.left() < 0.10:
                    budget.reserve(0.02)
                    budget.settle(0.02, 0.02)
                    row["stop"] = "budget"
                else:
                    budget.reserve(0.10)
                    budget.settle(0.10, row["cost_usd"])
                return row

            with (patch.dict(sys.modules, anthropic=SimpleNamespace(Anthropic=lambda **kw: None)),
                  patch.object(run, "Mcp"), patch.object(run, "agent_run", side_effect=fake_run),
                  redirect_stdout(StringIO()), redirect_stderr(StringIO())):
                run.measure(args, Path(directory), "", [{"id": "task"}])
                args.budget = 0.50
                run.measure(args, Path(directory), "", [{"id": "task"}])
                run.measure(args, Path(directory), "", [{"id": "task"}])

            rows = [json.loads(line) for line in out.read_text().splitlines()]
            self.assertEqual(rows[:2], [old, finished_failure])
            self.assertEqual([r["repetition"] for r in rows[2:]], [1, 2])
            self.assertEqual(balances, [0.15, 0.05, 0.18])
            self.assertAlmostEqual(run.Budget(0.50, out.with_suffix(".spend"), rows).spent, 0.42)

    def test_nonpositive_repeat_counts_are_rejected_before_startup(self):
        with patch.object(sys, "argv", ["run.py", "--repeats", "0"]), redirect_stderr(StringIO()):
            with self.assertRaises(SystemExit) as raised:
                run.main()
        self.assertEqual(raised.exception.code, 2)


class ReportTest(unittest.TestCase):
    def test_spread_and_paired_task_votes_use_matching_successful_repetitions(self):
        rows = [
            result("full", "a", 0, 100), result("full", "a", 1, 70),
            result("full", "a", 3, 70), result("full", "b", 0, 100), result("full", "c", 0, 50),
            result("workflow", "a", 0, 80), result("workflow", "a", 1, 80),
            result("workflow", "b", 0, 120), result("workflow", "c", 0, 50),
            result("workflow", "a", 2, 900), result("workflow", "a", 3, 1000, False),
            result("filtered", "a", 0, 60), result("filtered", "a", 1, 60),
            result("filtered", "b", 0, 90), result("filtered", "c", 1, 80),
            result("workflow", "a", tokens=10000),
        ]
        report = run.report(rows, spent=13.00)
        self.assertIn("| claude-sonnet-5-5 | workflow | 5/6 | 446 | $0.4460 | 246 (50 / 80 / 900) | $0.2460 ($0.0500 / $0.0800 / $0.9000) |", report)
        self.assertIn("| a | 2 | -5.0 [-20, +10] | -0.005000 [-0.020000, +0.010000] |", report)
        self.assertIn("| c | 1 | +0.0 [+0, +0] | +0.000000 [+0.000000, +0.000000] |", report)
        self.assertIn("Tokens: 1 workflow wins, 1 full wins, 1 ties, sign-test p=1.0000", report)
        self.assertIn("Tokens: 2 filtered wins, 0 full wins, 0 ties, sign-test p=0.5000", report)
        self.assertIn("Tokens: 2 filtered wins, 0 workflow wins, 0 ties, sign-test p=0.5000", report)
        self.assertIn("Legacy single-run results", report)
        self.assertIn("$13.00 with interrupted runs", report)

    def test_exact_sign_test_handles_all_ties_and_unanimous_tasks(self):
        self.assertIsNone(run.sign_test(0, 0))
        self.assertEqual(run.sign_test(5, 0), 0.0625)


class BudgetTest(unittest.TestCase):
    def test_spend_survives_a_restart(self):
        path = Path(tempfile.mkdtemp()) / "r.spend"
        b = run.Budget(1.0, path, [])
        b.reserve(0.5)
        b.settle(0.5, 0.25)
        self.assertAlmostEqual(run.Budget(1.0, path, []).left(), 0.75)

    def test_a_request_interrupted_in_flight_stays_reserved(self):
        path = Path(tempfile.mkdtemp()) / "r.spend"
        run.Budget(1.0, path, []).reserve(0.5)
        self.assertAlmostEqual(run.Budget(1.0, path, []).spent, 0.5)

    def test_seeds_the_sidecar_from_older_results(self):
        path = Path(tempfile.mkdtemp()) / "r.spend"
        self.assertAlmostEqual(run.Budget(1.0, path, [{"cost_usd": 0.4}]).spent, 0.4)


class ErrorCodeTest(unittest.TestCase):
    def text(self, t: str) -> list[dict]:
        return [{"type": "text", "text": t}]

    def test_a_failed_call(self):
        self.assertEqual(run.error_code(self.text("stale_ref: e3 is from an older document"), True), "stale_ref")

    def test_a_failed_workflow_step_answers_normally_but_counts(self):
        content = self.text("step 2 of 4 failed (1 before it passed)\nnot_interactable: covered\ntab t1 at http://x/")
        self.assertEqual(run.error_code(content, False), "not_interactable")

    def test_a_passing_workflow_is_no_error(self):
        self.assertIsNone(run.error_code(self.text("all 4 steps passed\ntab t1 at http://x/"), False))


class CostTest(unittest.TestCase):
    def test_reserve_grows_with_the_tool_results(self):
        text = "x" * 40_000
        one = [{"type": "tool_result", "content": [{"type": "text", "text": text}]}]
        self.assertGreater(run.upper_tokens(one), len(text))
        self.assertGreater(run.upper_tokens(one * 3), 3 * len(text))

    def test_reserve_covers_a_full_reply(self):
        reserve = run.worst_case("claude-sonnet-5-5", 10_000)
        billed = run.cost("claude-sonnet-5-5", {"input": 10_000, "cache_write": 0, "cache_read": 0, "output": run.MAX_TOKENS})
        self.assertGreaterEqual(reserve, billed)

    def test_haiku_prompts_over_100k_cost_more(self):
        short = run.cost("claude-haiku-5-5", usage(100_000, 1_000))
        long = run.cost("claude-haiku-5-5", usage(100_001, 1_000))
        self.assertGreater(long, 4 * short)
        self.assertGreater(run.worst_case("claude-haiku-5-5", 150_000), run.cost("claude-haiku-5-5", usage(150_000, run.MAX_TOKENS)) - 1e-9)


if __name__ == "__main__":
    unittest.main()
