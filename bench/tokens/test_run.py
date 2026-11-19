"""python3 -m unittest discover -s browser/bench/tokens  (no browser, no model)"""

import tempfile
import unittest
from pathlib import Path

import run


def usage(prompt: int, output: int = 0) -> dict:
    return {"input": 0, "cache_write": prompt, "cache_read": 0, "output": output}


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
