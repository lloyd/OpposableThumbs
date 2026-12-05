"""Unit tests for the opposablethumbs driver, against tests/fake_node.py.

Usage:
    python3 -m unittest discover -s bench/python/tests -v
"""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import opposablethumbs  # noqa: E402
from opposablethumbs import Client, ThumbsError, TurnResult  # noqa: E402
from opposablethumbs.__main__ import main  # noqa: E402

FAKE = [sys.executable, "-I", os.path.join(HERE, "fake_node.py")]


class ClientTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name

    def tearDown(self):
        self.tmp.cleanup()

    def client(self, **kw):
        c = Client(thumbs_bin=FAKE, cwd=self.dir, timeout=10, **kw)
        self.addCleanup(c.close)
        return c

    def test_hello_passes_flags_and_lists_sessions(self):
        c = self.client(config="exp.toml", args=["--tools", "pi"])
        self.assertEqual(c.welcome["type"], "welcome")
        self.assertEqual(c.welcome["argv"], ["node", "--stdio", "--cwd", self.dir, "--config", "exp.toml",
                                             "--tools", "pi"])
        self.assertEqual([s["id"] for s in c.sessions()], ["main"])
        self.assertEqual([t["name"] for t in c.tools()], ["read", "write", "edit", "bash"])

    def test_turn_writes_a_file_and_counts_tokens(self):
        c = self.client()
        info = c.open(config={"max_steps": 3})
        s = info["id"]
        self.assertNotEqual(s, "main")
        c.attach(s)
        c.say(s, "write out.txt hello there")
        turn = c.wait_turn(s, timeout=10)
        with open(os.path.join(self.dir, "out.txt")) as f:
            self.assertEqual(f.read(), "hello there")
        self.assertEqual((turn.reason, turn.text, turn.steps), ("done", "wrote out.txt", 2))
        self.assertEqual((turn.tokens_in, turn.tokens_out, turn.cached, turn.ms), (200, 20, 160, 7))
        self.assertEqual(len(turn.tool_calls), 1)
        kinds = [e["kind"] for e in turn.events]
        self.assertEqual(kinds[0], "inbox.received")
        self.assertEqual(kinds[-1], "turn.ended")
        self.assertIn("text.delta", kinds)
        self.assertNotIn("session.opened", kinds, "events from before attach's live marker aren't the turn's")
        self.assertEqual(turn.to_dict()["tool_calls"], 1)

    def test_consecutive_turns_each_get_their_own_events(self):
        c = self.client()
        c.attach("main")
        first = c.turn("main", "one")
        second = c.turn("main", "two")
        self.assertEqual((first.text, second.text), ("echo: one", "echo: two"))
        self.assertEqual((first.steps, second.steps), (1, 1))
        self.assertTrue(all(e["seq"] > first.events[-1]["seq"] for e in second.events))

    def test_reattach_does_not_double_count(self):
        c = self.client()
        c.attach("main")
        c.say("main", "one")
        c.attach("main", from_=0)
        turn = c.wait_turn("main", timeout=10)
        self.assertEqual(sum(1 for e in turn.events if e["kind"] == "turn.ended"), 1)
        seqs = [e["seq"] for e in c.events(session="main", timeout=0) if e["kind"] != "text.delta"]
        self.assertEqual(seqs, sorted(set(seqs)))

    def test_wait_turn_times_out_and_cancel_ends_the_turn(self):
        c = self.client()
        c.attach("main")
        c.say("main", "hang")
        with self.assertRaises(TimeoutError):
            c.wait_turn("main", timeout=0.3)
        c.steer("main", "hurry", urgent=True)
        c.cancel("main")
        turn = c.wait_turn("main", timeout=10)
        self.assertEqual((turn.reason, turn.steps), ("cancelled", 1))
        steer = [e for e in turn.events if e["kind"] == "inbox.received" and e["text"] == "hurry"]
        self.assertTrue(steer and steer[0]["urgent"])

    def test_node_errors_raise(self):
        c = self.client()
        with self.assertRaisesRegex(ThumbsError, "no session"):
            c.attach("nope")

    def test_node_exit_mid_turn_raises_with_stderr(self):
        c = self.client()
        c.attach("main")
        c.say("main", "die")
        with self.assertRaisesRegex(ThumbsError, "(?s)code 3.*told to die"):
            c.wait_turn("main", timeout=10)

    def test_stray_output_does_not_break_the_stream(self):
        c = self.client()
        c.attach("main")
        self.assertEqual(c.turn("main", "junk").text, "echo: junk")
        self.assertEqual([m["line"] for m in c.events(timeout=0) if m["type"] == "invalid"], ["not json"])
        self.assertEqual(len(c.sessions()), 1)

    def test_relative_binary_path_survives_cwd(self):
        here = os.getcwd()
        os.chdir(HERE)
        self.addCleanup(os.chdir, here)
        shim = os.path.join(self.dir, "shim")
        with open(os.path.join(HERE, "fake_node.py")) as src, open(shim, "w") as f:
            f.write(f"#!{sys.executable} -I\n" + src.read())
        os.chmod(shim, 0o755)
        work = os.path.join(self.dir, "work")
        os.mkdir(work)
        c = Client(thumbs_bin=os.path.relpath(shim), cwd=work, timeout=10)
        self.addCleanup(c.close)
        self.assertEqual(c.bin, shim)
        self.assertEqual(c.welcome["type"], "welcome")

    def test_missing_binary_says_how_to_fix_it(self):
        with self.assertRaisesRegex(ThumbsError, "THUMBS_BIN"):
            Client(thumbs_bin=os.path.join(self.dir, "no-such-thumbs"))

    def test_events_filters_by_session_and_kind(self):
        c = self.client()
        c.attach("main")
        c.turn("main", "hi")
        kinds = [e["kind"] for e in c.events(session="main", kinds={"message", "turn.ended"}, timeout=0)]
        self.assertEqual(kinds, ["message", "message", "turn.ended"])

    def test_transcript_keeps_every_line(self):
        path = os.path.join(self.dir, "t.jsonl")
        c = self.client(transcript=path)
        c.attach("main")
        c.turn("main", "hi")
        c.close()
        with open(path) as f:
            types = [json.loads(line)["type"] for line in f]
        self.assertEqual(types[0], "welcome")
        self.assertIn("live", types)
        self.assertEqual(types.count("event"), sum(1 for _ in c.events(session="main")))


class TurnResultTest(unittest.TestCase):
    def test_partial_turn_sums_model_calls(self):
        events = [{"kind": "model.called", "s": "a", "tokens_in": 5, "tokens_out": 2, "cached": 3, "ms": 4},
                  {"kind": "message", "s": "a", "role": "assistant", "text": "hm"},
                  {"kind": "model.called", "s": "a", "tokens_in": 7, "tokens_out": 1, "cached": 0, "ms": 6}]
        t = TurnResult.from_events(events)
        self.assertEqual((t.session, t.text, t.steps, t.tokens_in, t.tokens_out, t.cached, t.ms, t.reason),
                         ("a", "hm", 2, 12, 3, 3, 10, "incomplete"))

    def test_ignores_non_events(self):
        t = TurnResult.from_events([{"type": "live"}, "junk", {"kind": "turn.ended", "reason": "done"}])
        self.assertEqual((t.reason, t.steps, len(t.events)), ("done", 0, 1))


class RunTest(unittest.TestCase):
    def test_run_returns_the_turn(self):
        with tempfile.TemporaryDirectory() as d:
            turn = opposablethumbs.run("write a.txt x", d, config={"max_steps": 2}, thumbs_bin=FAKE)
            self.assertTrue(os.path.exists(os.path.join(d, "a.txt")))
            self.assertEqual(turn.reason, "done")

    def test_run_cancels_on_timeout(self):
        with tempfile.TemporaryDirectory() as d:
            turn = opposablethumbs.run("hang", d, thumbs_bin=FAKE, timeout=0.3)
            self.assertEqual((turn.reason, turn.steps, turn.tokens_in), ("timeout", 1, 100))

    def test_cli_prints_json(self):
        with tempfile.TemporaryDirectory() as d:
            out = io.StringIO()
            with redirect_stdout(out):
                code = main(["run", "--cwd", d, "--thumbs-bin", sys.executable, "--model", "m",
                             "--events", "hello"])
            self.assertEqual(code, 2, "a bare interpreter path isn't a node, so the CLI reports an error")
            self.assertIn("error", json.loads(out.getvalue()))

            out = io.StringIO()
            with redirect_stdout(out):
                code = main_with_fake(["run", "--cwd", d, "--model", "m", "--events", "hello"])
            got = json.loads(out.getvalue())
            self.assertEqual(code, 0)
            self.assertEqual((got["text"], got["reason"], got["tokens_in"]), ("echo: hello", "done", 100))
            said = [e for e in got["events"] if e["kind"] == "inbox.received"]
            self.assertEqual([e["text"] for e in said], ["hello"])


def main_with_fake(argv):
    """The CLI takes one binary path, so point it at the fake through run()'s default lookup."""
    real = opposablethumbs.client.find_thumbs
    opposablethumbs.client.find_thumbs = lambda explicit=None: explicit or FAKE
    try:
        return main(argv)
    finally:
        opposablethumbs.client.find_thumbs = real


if __name__ == "__main__":
    unittest.main()
