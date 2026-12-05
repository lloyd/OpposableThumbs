"""An end-to-end turn through a real thumbs node and a live local model.

Skipped unless a thumbs binary whose `node --help` offers `--stdio` is found
($THUMBS_BIN, else the newest build under target/) and the model endpoint
answers.  It runs one turn, so it takes a few seconds to a minute.

Usage:
    python3 -m unittest discover -s bench/python/tests -p test_live.py -v
    THUMBS_BIN=target/release/thumbs THUMBS_TEST_BASE_URL=http://127.0.0.1:8080/v1 \\
        THUMBS_TEST_MODEL=gemma-4-e4b python3 -m unittest discover -s bench/python/tests -p test_live.py -v
"""

import os
import subprocess
import sys
import tempfile
import unittest
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import opposablethumbs  # noqa: E402

BASE_URL = os.environ.get("THUMBS_TEST_BASE_URL", "http://127.0.0.1:8080/v1")
MODEL = os.environ.get("THUMBS_TEST_MODEL", "gemma-4-e4b")


def node_help(path):
    try:
        r = subprocess.run([path, "node", "--help"], capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.TimeoutExpired):
        return ""
    return r.stdout + r.stderr


def real_thumbs():
    """The first candidate binary that can serve a node over stdio, and its help text."""
    candidates = [os.environ["THUMBS_BIN"]] if os.environ.get("THUMBS_BIN") else opposablethumbs.repo_builds()
    for path in candidates:
        text = node_help(path)
        if "--stdio" in text:
            return path, text
    return None, ""


def model_up():
    try:
        with urllib.request.urlopen(BASE_URL.rstrip("/") + "/models", timeout=5) as r:
            return r.status == 200
    except OSError:
        return False


THUMBS, HELP = real_thumbs()


@unittest.skipUnless(THUMBS, "no thumbs binary with `node --stdio` found; build crates/thumbs or set THUMBS_BIN")
@unittest.skipUnless(model_up(), f"no model endpoint at {BASE_URL}")
class LiveTurnTest(unittest.TestCase):
    def test_writes_a_file_and_counts_tokens(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = os.path.join(tmp, "work")
            os.mkdir(d)
            # An empty config file keeps this machine's ~/.thumbs/config.toml out of the test.
            config_file = os.path.join(tmp, "config.toml")
            open(config_file, "w").close()
            args = ["--trace-dir", os.path.join(tmp, "traces")] if "--trace-dir" in HELP else []
            turn = opposablethumbs.run(
                "Create a file named hello.txt in the current directory containing exactly: hello from thumbs",
                d,
                config={"model": {"kind": "openai", "base_url": BASE_URL, "model": MODEL}, "max_steps": 8},
                config_file=config_file,
                tools="pi" if "--tools" in HELP else None,
                thumbs_bin=THUMBS,
                timeout=300,
                args=args,
                transcript=os.path.join(tmp, "transcript.jsonl"),
            )
            print(f"\n{THUMBS}: {turn!r}", file=sys.stderr)
            self.assertEqual(turn.reason, "done", turn)
            path = os.path.join(d, "hello.txt")
            self.assertTrue(os.path.exists(path), f"no hello.txt; tool calls: {turn.tool_calls}")
            with open(path) as f:
                self.assertIn("hello from thumbs", f.read())
            self.assertGreater(turn.tokens_in, 0)
            self.assertGreater(turn.tokens_out, 0)
            self.assertGreaterEqual(turn.steps, 1)
            self.assertGreaterEqual(len(turn.tool_calls), 1)


if __name__ == "__main__":
    unittest.main()
