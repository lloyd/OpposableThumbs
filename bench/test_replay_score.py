"""Tests for replay_score.py, stdlib only.

Usage:
    python3 -m unittest discover -s bench -p 'test_*.py'
"""

import json
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import replay_score  # noqa: E402
from test_bench import ADDER_TESTS, VENV, fake_exercise, write  # noqa: E402


def replay_row(out, stub, point, design, sample, body, **kw):
    """A results.jsonl row whose dir holds adder.py with `body`."""
    pdir = os.path.join(out, point)
    base = os.path.join(pdir, "base")
    if not os.path.exists(base):
        shutil.copytree(stub, base, ignore=shutil.ignore_patterns(".meta"))
    d = os.path.join(pdir, sample if design == "recorded" else f"{design}-{sample}")
    shutil.copytree(base, d, dirs_exist_ok=True)
    write(os.path.join(d, "adder.py"), f"def add(a, b):\n    {body}\n")
    return {"point": point, "design": design, "sample": sample, "dir": d, "base": base, "stub": stub,
            "args_valid": True, "applied": True, "tokens_out": 10, "first_change": True, "impure": False, **kw}


class ReplayScoreTest(unittest.TestCase):
    def test_exercise_is_found_from_a_stub_dir(self):
        with tempfile.TemporaryDirectory() as d:
            stub = fake_exercise(os.path.join(d, "repo"), ADDER_TESTS.replace("== 1", "== 0"))
            self.assertEqual(replay_score.exercise(stub).name, "python/adder")
            self.assertIsNone(replay_score.exercise(d))

    def test_designs_are_scored_against_the_files_before_the_call(self):
        if not os.path.exists(os.path.join(VENV, "bin", "pytest")):
            self.skipTest("no pytest venv")
        with tempfile.TemporaryDirectory() as d:
            stub = fake_exercise(os.path.join(d, "repo"), ADDER_TESTS.replace("== 1", "== 0"))
            out = os.path.join(d, "out")
            rows = [
                replay_row(out, stub, "p1", "recorded", "ref", "return 2"),
                replay_row(out, stub, "p1", "good", "1", "return a + b", tokens_out=30),
                replay_row(out, stub, "p1", "bad", "1", "return (", applied=False, args_valid=False),
            ]
            write(os.path.join(out, "results.jsonl"), "".join(json.dumps(r) + "\n" for r in rows))
            scores = replay_score.score_all(replay_score.read_rows(out), out, VENV, jobs=2, timeout=60)
            table = {t["design"]: t for t in replay_score.summarize(rows, scores)}
            self.assertEqual(list(table), ["before", "recorded", "bad", "good"])
            self.assertEqual(table["before"]["partial"], 0.0)
            self.assertAlmostEqual(table["recorded"]["partial"], 0.6667)
            self.assertEqual((table["good"]["partial"], table["good"]["gain"], table["good"]["passed"]), (1.0, 1.0, 1))
            self.assertEqual((table["bad"]["partial"], table["bad"]["valid"], table["bad"]["applied"]), (0.0, 0.0, 0.0))
            self.assertEqual(table["good"]["tokens_out"], 30)
            self.assertIn("good", replay_score.render(list(table.values())))
            with open(os.path.join(out, "scores.jsonl")) as f:
                self.assertEqual(len(f.readlines()), 4)
            replay_score.score_all(replay_score.read_rows(out), out, VENV, jobs=2, timeout=60)
            with open(os.path.join(out, "scores.jsonl")) as f:
                self.assertEqual(len(f.readlines()), 4, "a second run uses the cache")


if __name__ == "__main__":
    unittest.main()
