"""Tests for the bench scripts, stdlib only.

Usage:
    python3 -m unittest discover -s bench -p 'test_*.py'
"""

import argparse
import http.server
import json
import os
import shlex
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import pi_profile  # noqa: E402
import proxy  # noqa: E402
import report  # noqa: E402
import run_polyglot  # noqa: E402
import scoring  # noqa: E402

BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
VENV = os.path.expanduser("~/dev/ot-bench/venv")

SSE = [
    {"choices": [{"index": 0, "delta": {"role": "assistant"}}]},
    {"choices": [{"index": 0, "delta": {"content": "hi"}}]},
    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
     "usage": {"prompt_tokens": 40, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 32}}},
]
WHOLE = {"choices": [{"message": {"content": "hi"}}], "timings": {"prompt_n": 8, "cache_n": 30, "predicted_n": 3}}
ANTHROPIC_SSE = [
    {"type": "message_start", "message": {"usage": {
        "input_tokens": 10, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 5, "output_tokens": 1}}},
    {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
    {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}},
    {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}},
    {"type": "message_stop"},
]
ANTHROPIC_WHOLE = {"content": [{"type": "text", "text": "hi"}],
                   "usage": {"input_tokens": 4, "cache_read_input_tokens": 6, "output_tokens": 2}}


class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        anthropic = self.path.endswith("/messages")
        if req.get("stream"):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("connection", "close")
            self.end_headers()
            for event in ANTHROPIC_SSE if anthropic else SSE:
                self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
                self.wfile.flush()
                time.sleep(0.05)
            self.wfile.write(b"data: [DONE]\n\n")
            self.close_connection = True
        else:
            body = json.dumps(ANTHROPIC_WHOLE if anthropic else WHOLE).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)


def serve(handler):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class ProxyTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.log = os.path.join(self.tmp.name, "log.jsonl")
        self.upstream = serve(Upstream)
        handler = type("H", (proxy.Handler,), {
            "upstream": proxy.urllib.parse.urlsplit(f"http://127.0.0.1:{self.upstream.server_port}"),
            "log_path": self.log,
        })
        self.proxy = serve(handler)

    def tearDown(self):
        for server in (self.proxy, self.upstream):
            server.shutdown()
            server.server_close()
        self.tmp.cleanup()

    def post(self, body, path="/v1/chat/completions"):
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.proxy.server_port}{path}",
            data=json.dumps(body).encode(), headers={"content-type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.read()

    def records(self):
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def test_stream_passes_through_and_records_usage(self):
        tool = {"type": "function", "function": {"name": "bash", "parameters": {}}}
        out = self.post({"model": "m", "stream": True, "messages": [{"role": "user", "content": "x"}], "tools": [tool]})
        self.assertEqual(out.count(b"data: "), len(SSE) + 1)
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (40, 2, 32))
        self.assertEqual((rec["n_tools"], rec["n_messages"], rec["stream"]), (1, 1, True))
        self.assertGreater(rec["ttft_s"], 0.04)
        self.assertGreater(rec["duration_s"], rec["ttft_s"])
        self.assertLessEqual(rec["start_ts"], rec["ts"])

    def test_whole_response_falls_back_to_timings(self):
        self.assertEqual(json.loads(self.post({"model": "m", "messages": []})), WHOLE)
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (38, 3, 30))
        self.assertEqual(rec["n_tools"], 0)


    def test_anthropic_stream_merges_start_and_delta_usage(self):
        self.post({"model": "m", "stream": True, "messages": []}, path="/v1/messages")
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (105, 7, 90))
        self.assertIsNotNone(rec["ttft_s"])

    def test_anthropic_whole_response(self):
        self.post({"model": "m", "messages": []}, path="/v1/messages")
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (10, 2, 6))


class RunnerTest(unittest.TestCase):
    def test_subset_file_is_the_pick(self):
        repo = os.path.expanduser("~/dev/ot-bench/polyglot-benchmark")
        if not os.path.isdir(repo):
            self.skipTest("polyglot-benchmark not cloned")
        subset = os.path.join(os.path.dirname(os.path.abspath(__file__)), "polyglot_subset.txt")
        self.assertEqual(run_polyglot.load_subset(subset), run_polyglot.make_subset(repo))

    def test_clip_keeps_head_and_tail(self):
        text = "\n".join(str(i) for i in range(500))
        lines = run_polyglot.clip(text).splitlines()
        self.assertEqual(lines[0], "0")
        self.assertEqual(lines[-1], "499")
        self.assertEqual(len(lines), 151)
        self.assertEqual(run_polyglot.clip("a\nb"), "a\nb")

    def test_run_measured_counts_cpu_and_kills_on_timeout(self):
        with tempfile.TemporaryDirectory() as d:
            burn = [sys.executable, "-c", "import time\nt=time.time()\nwhile time.time()-t<0.5: pass"]
            stats = run_polyglot.run_measured(burn, d, dict(os.environ), 30, os.path.join(d, "a"))
            self.assertEqual(stats["exit"], 0)
            self.assertFalse(stats["timed_out"])
            self.assertGreater(stats["cpu_s"], 0.3)
            self.assertGreater(stats["peak_rss_mb"], 1)
            sleep = [sys.executable, "-c", "import time; time.sleep(30)"]
            stats = run_polyglot.run_measured(sleep, d, dict(os.environ), 0.5, os.path.join(d, "b"))
            self.assertTrue(stats["timed_out"])
            self.assertLess(stats["wall_s"], 5)


PYTEST_MIXED = """\
============================= test session starts ==============================
collected 31 items

bowling_test.py ..F.FFFF                                                 [ 25%]
=========================== short test summary info ============================
FAILED bowling_test.py::BowlingTest::test_x - AssertionError
=================== 27 failed, 4 passed, 1 warning in 0.05s ====================
"""

PYTEST_COLLECTION = """\
collected 0 items / 1 error
ERROR affine_cipher_test.py
!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!
=============================== 1 error in 0.04s ===============================
"""

PYTEST_CUT_OFF = """\
collected 12 items

transpose_test.py ...F..
tests timed out after 180s
"""

CARGO_TWO_BINARIES = """\
     Running unittests src/lib.rs (target/debug/deps/forth-1)

running 3 tests
test tests::mine ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/alloc-attack.rs (target/debug/deps/alloc_attack-2)

running 1 test
test alloc_attack ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `--test alloc-attack`
     Running tests/forth.rs (target/debug/deps/forth-3)
test result: FAILED. 40 passed; 9 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests forth
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
"""

CARGO_COMPILE_ERROR = """\
   Compiling accumulate v0.0.0 (/tmp/x)
error[E0308]: mismatched types
error: could not compile `accumulate` (test "accumulate") due to 22 previous errors
"""

CARGO_CRASHED = """\
     Running tests/grep.rs (target/debug/deps/grep-1)

running 4 tests
test one ... ok
test two ... ok
test three ... FAILED
thread 'four' has overflowed its stack
error: test failed, to rerun pass `--test grep`
"""


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


class ScoringTest(unittest.TestCase):
    def test_pytest_summary(self):
        self.assertEqual(scoring.parse_pytest(PYTEST_MIXED), (4, 31))
        self.assertEqual(scoring.parse_pytest("===== 5 passed in 0.01s ====="), (5, 5))
        self.assertEqual(scoring.parse_pytest("== 1 failed, 2 passed, 1 error in 0.1s =="), (2, 4))

    def test_pytest_collection_error_has_no_total(self):
        self.assertEqual(scoring.parse_pytest(PYTEST_COLLECTION), (0, 0))

    def test_pytest_cut_off_counts_dots(self):
        self.assertEqual(scoring.parse_pytest(PYTEST_CUT_OFF), (5, 0))

    def test_cargo_counts_only_test_binaries(self):
        self.assertEqual(scoring.parse_cargo(CARGO_TWO_BINARIES), (40, 50))

    def test_cargo_compile_error_and_crash(self):
        self.assertEqual(scoring.parse_cargo(CARGO_COMPILE_ERROR), (0, 0))
        self.assertEqual(scoring.parse_cargo(CARGO_CRASHED), (2, 3))

    def test_score_falls_back_to_counted_tests(self):
        with tempfile.TemporaryDirectory() as d:
            py = os.path.join(d, "x_test.py")
            write(py, "class T:\n    def test_a(self):\n        pass\n    def test_b(self):\n        pass\n"
                      "def helper():\n    pass\n")
            rs = os.path.join(d, "x.rs")
            write(rs, "#[test]\nfn a() {}\n#[test]\n#[ignore]\nfn b() {}\n// #[test]\n")
            self.assertEqual(scoring.count_tests("python", [py]), 2)
            self.assertEqual(scoring.count_tests("rust", [rs, os.path.join(d, "missing.rs")]), 2)
            self.assertEqual(scoring.score("python", PYTEST_COLLECTION, [py]),
                             {"tests_passed": 0, "tests_total": 2, "partial": 0.0})
            self.assertEqual(scoring.score("rust", CARGO_CRASHED, [rs]),
                             {"tests_passed": 2, "tests_total": 3, "partial": 0.6667})
            self.assertEqual(scoring.score("rust", "", []), {"tests_passed": 0, "tests_total": 0, "partial": 0.0})

    def test_pi_usage_sums_assistant_messages(self):
        def end(role, usage):
            return json.dumps({"type": "message_end", "message": {"role": role, "usage": usage}})

        text = "\n".join([
            json.dumps({"type": "session"}),
            end("user", {"input": 999}),
            end("assistant", {"input": 636, "output": 29, "cacheRead": 0, "cacheWrite": 0}),
            "not json",
            end("assistant", {"input": 18, "output": 2, "cacheRead": 635, "cacheWrite": 0}),
        ])
        self.assertEqual(scoring.parse_pi_usage(text), {
            "requests": 2, "prompt_tokens": 1289, "completion_tokens": 31, "cached_tokens": 635,
            "max_prompt_tokens": 653})
        self.assertIsNone(scoring.parse_pi_usage("plain text output"))

    def test_ot_summary(self):
        text = '{"kind":"event"}\n{"text":"done","steps":4,"tokens_in":900,"tokens_out":80,"cached":700,' \
               '"ms":1200,"reason":"done","session":"s7"}\n'
        summary = scoring.parse_ot_summary(text)
        self.assertEqual(scoring.ot_usage(summary),
                         {"requests": 4, "prompt_tokens": 900, "completion_tokens": 80, "cached_tokens": 700})
        self.assertEqual(scoring.ot_session(summary), "s7")
        pretty = json.dumps({"tokens_in": 1, "tokens_out": 2, "cached": 0}, indent=2)
        self.assertEqual(scoring.ot_usage(scoring.parse_ot_summary(pretty))["completion_tokens"], 2)
        self.assertIsNone(scoring.ot_usage(scoring.parse_ot_summary("crashed")))


def row(task, partial, **kw):
    base = {"task": task, "lang": task.split("/")[0], "pass@1": False, "pass@2": partial == 1.0,
            "partial": partial, "tests_passed": int(partial * 10), "tests_total": 10, "wall_s": 10,
            "prompt_tokens": 100, "completion_tokens": 10, "requests": 3, "cpu_s": 1.0,
            "peak_rss_mb": 200, "timed_out": False}
    return {**base, **kw}


class PiProfileTest(unittest.TestCase):
    SESSION = [
        {"type": "session", "cwd": "/w/task"},
        {"type": "message", "message": {"role": "system", "content": "", "sections": {
            "preamble": "You are pi.", "rules": "<rules>\n- be brief\n</rules>", "gone": "x",
            "cwd": "<cwd>\n/w/task\n</cwd>"},
            "toolsAdded": [{"name": "read", "description": "Read it", "parameters": {"type": "object"}},
                           {"name": "bash", "description": "Run it", "parameters": {"type": "object"}}]}},
        {"type": "message", "message": {"role": "system", "content": [{"type": "text", "text": "extra"}],
                                        "sections": {"gone": None}, "toolsRemoved": [{"name": "read"}],
                                        "toolsAdded": [{"name": "read", "description": "Read v2",
                                                        "parameters": {"type": "object"}}]}},
        {"type": "message", "message": {"role": "user", "content": "go"}},
        {"type": "message", "message": {"role": "assistant", "content": []}},
        {"type": "message", "message": {"role": "system", "content": "", "sections": {"late": "after"}}},
    ]

    def test_sections_replay_and_join_as_pi_does(self):
        prompt, tools, cwd = pi_profile.extract(self.SESSION)
        self.assertEqual(prompt, "extra\n\nYou are pi.\n\n<rules>\n- be brief\n</rules>\n\n<cwd>\n/w/task\n</cwd>")
        self.assertEqual(pi_profile.template(prompt, cwd).splitlines()[-2], "{cwd}")
        text = pi_profile.tool_text(tools)
        self.assertEqual(list(text), ["bash", "read"])
        self.assertEqual(text["read"], {"description": "Read v2", "input_schema": {"type": "object"}})

    def test_writes_the_profile_outside_the_tree(self):
        with tempfile.TemporaryDirectory() as d:
            session = os.path.join(d, "s", "one.jsonl")
            write(session, "\n".join(json.dumps(e) for e in self.SESSION) + "\n")
            out = os.path.join(d, "profile")
            argv = sys.argv
            sys.argv = ["pi_profile.py", os.path.join(d, "s"), "--out", out]
            try:
                with open(os.devnull, "w") as null:
                    stdout, sys.stdout = sys.stdout, null
                    try:
                        pi_profile.main()
                    finally:
                        sys.stdout = stdout
            finally:
                sys.argv = argv
            with open(os.path.join(out, "system.txt")) as f:
                self.assertTrue(f.read().endswith("<cwd>\n{cwd}\n</cwd>"))
            with open(os.path.join(out, "tools.json")) as f:
                self.assertEqual(list(json.load(f)), ["bash", "read"])


class ReportTest(unittest.TestCase):
    def test_summary_counts_passes_and_partial(self):
        table = report.summary([row("python/a", 1.0), row("python/b", 0.2), row("rust/c", 0.0)])
        self.assertIn("| all | 3 | 0 (0%) | 1 (33%) | 0.400 | 0.200 |", table)
        self.assertIn("| python | 2 | 0 (0%) | 1 (50%) | 0.600 | 0.600 |", table)

    def test_summary_with_unknown_tokens_and_partial(self):
        r = row("python/a", 0.5, prompt_tokens=None, completion_tokens=None, requests=None)
        del r["partial"]
        table = report.summary([r])
        self.assertIn("| all | 1 | 0 (0%) | 0 (0%) | ? | ? | 10 | 10 | ? | ? | ? | ? |", table)

    def test_compare_side_by_side_and_diff(self):
        a = [row("python/a", 0.5), row("rust/b", 0.0), row("rust/only-a", 0.1)]
        b = [row("python/a", 0.7, completion_tokens=30), row("rust/b", 1.0, **{"pass@1": True})]
        text = report.compare(a, b, "pi", "ot")
        self.assertIn("| metric (2 common tasks) | pi | ot |", text)
        self.assertIn("| pass@1 | 0 (0%) | 1 (50%) |", text)
        self.assertIn("| mean partial | 0.250 | 0.850 |", text)
        self.assertIn("| total tokens | 220 | 240 |", text)
        self.assertIn("| python/a | 0.500 (5/10) | 0.700 (7/10) | +0.200 |", text)
        self.assertIn("| rust/b | 0.000 (0/10) | 1.000 (10/10) pass | +1.000 |", text)
        self.assertNotIn("| rust/only-a |", text)
        self.assertIn("Only in pi, so left out: 1 tasks (rust/only-a)", text)

    def test_resolve_prefers_rescored(self):
        with tempfile.TemporaryDirectory() as d:
            write(os.path.join(d, "results.jsonl"), json.dumps(row("python/a", 0.1)) + "\n")
            self.assertEqual(report.read_rows(d)[0]["partial"], 0.1)
            write(os.path.join(d, "rescored.jsonl"), json.dumps(row("python/a", 0.9)) + "\n")
            self.assertEqual(report.read_rows(d)[0]["partial"], 0.9)
            write(os.path.join(d, "meta.json"), json.dumps({"agent": "pi", "model": "m"}))
            self.assertEqual(report.label(d), f"pi m ({os.path.basename(d)})")


def fake_exercise(repo, tests):
    ex = os.path.join(repo, "python", "exercises", "practice", "adder")
    write(os.path.join(ex, ".meta", "config.json"), json.dumps(
        {"files": {"solution": ["adder.py"], "test": ["adder_test.py"], "example": [".meta/example.py"]}}))
    write(os.path.join(ex, ".docs", "instructions.md"), "Add numbers.\n")
    write(os.path.join(ex, "adder.py"), "def add(a, b):\n    pass\n")
    write(os.path.join(ex, "adder_test.py"), tests)
    return ex


ADDER_TESTS = """from adder import add


def test_one():
    assert add(1, 1) == 2


def test_two():
    assert add(2, 0) == 2


def test_three():
    assert add(0, 0) == 1
"""


class RunnerPartsTest(unittest.TestCase):
    def test_finish_row_keeps_unknown_tokens_unknown(self):
        a = {"wall_s": 1, "cpu_s": 1, "test_s": 1, "peak_rss_mb": 5, "timed_out": False,
             "requests": None, "prompt_tokens": None, "completion_tokens": None, "cached_tokens": None,
             "tests_passed": 1, "tests_total": 4, "partial": 0.25}
        r = run_polyglot.finish_row({"attempts": [a, {**a, "tests_passed": 3, "partial": 0.75}]})
        self.assertIsNone(r["prompt_tokens"])
        self.assertEqual((r["partial@1"], r["partial"], r["tests_passed"], r["wall_s"]), (0.25, 0.75, 3, 2))

    def test_api_base_and_redaction(self):
        self.assertEqual(run_polyglot.api_base("http://h:1/"), "http://h:1/v1")
        self.assertEqual(run_polyglot.api_base("https://gw/v1"), "https://gw/v1")
        self.assertEqual(run_polyglot.redact_argv(["x", "--api-key-cmd", "get secret", "--api-key-cmd=s"]),
                         ["x", "--api-key-cmd", "<cmd>", "--api-key-cmd=<cmd>"])

    def test_fetch_key_never_echoes(self):
        self.assertEqual(run_polyglot.fetch_key("echo k3y"), "k3y")
        self.assertIsNone(run_polyglot.fetch_key(None))
        with self.assertRaises(SystemExit) as cm:
            run_polyglot.fetch_key("echo hunter2; exit 3")
        self.assertNotIn("hunter2", str(cm.exception))

    def test_help_flags(self):
        self.assertEqual(run_polyglot.help_flags("  --session <S>  --continue\\n  --base-url URL"),
                         {"--session", "--continue", "--base-url"})

    def args(self, **kw):
        base = dict(model="m", kind="openai", api_key_cmd=None, context=1000, pi_bin="pi", pi_provider=None,
                    pi_model=None, thumbs_bin=None, thumbs_config=None)
        return argparse.Namespace(**{**base, **kw})

    def test_run_label_names_the_ablation(self):
        def label(**kw):
            base = dict(agent="ot", label=None, thumbs_config=None)
            return run_polyglot.run_label(argparse.Namespace(**{**base, **kw}))
        self.assertEqual(label(), "")
        self.assertEqual(label(thumbs_config="/x/ablations/+lenient-edit.toml"), "plus-lenient-edit")
        self.assertEqual(label(thumbs_config="/x/a.toml", label="mine now"), "mine-now")
        self.assertEqual(label(agent="pi", thumbs_config="/x/a.toml"), "")

    def test_pi_models_json(self):
        with tempfile.TemporaryDirectory() as d:
            agent = run_polyglot.PiAgent(self.args(kind="anthropic", api_key_cmd="x"), d, "http://p:1/v1")
            with open(os.path.join(d, "pi-agent", "models.json")) as f:
                prov = json.load(f)["providers"]["otbench"]
            self.assertEqual((prov["baseUrl"], prov["api"], prov["apiKey"]),
                             ("http://p:1", "anthropic-messages", "$OT_BENCH_API_KEY"))
            argv = agent.command(d, "python/a", "do it", 2)
            self.assertIn("--continue", argv)
            self.assertEqual(argv[argv.index("--mode") + 1], "json")
        with tempfile.TemporaryDirectory() as d:
            agent = run_polyglot.PiAgent(self.args(pi_provider="gw", pi_model="big"), d, "unused")
            argv = agent.command(d, "python/a", "do it", 1)
            self.assertNotIn("--agent-dir", argv)
            self.assertEqual(argv[argv.index("--provider") + 1: argv.index("--model") + 2],
                             ["gw", "--model", "big"])

    def fake_thumbs(self, d, help_text):
        path = os.path.join(d, "thumbs")
        write(path, "#!/bin/sh\ncat <<'EOF'\n" + help_text + "\nEOF\n")
        os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
        return path

    def test_ot_continues_when_supported(self):
        with tempfile.TemporaryDirectory() as d:
            bin_ = self.fake_thumbs(d, "--json --tools --cwd --session --continue --trace-dir --max-tokens")
            agent = run_polyglot.OtAgent(self.args(thumbs_bin=bin_), d, "http://p/v1")
            first = agent.command(d, "python/a", "first", 1)
            self.assertEqual(first[first.index("--tools") + 1], "pi")
            self.assertEqual(first[first.index("--max-tokens") + 1], str(run_polyglot.MAX_TOKENS))
            self.assertIn("--trace-dir", first)
            name = f"{os.path.basename(d)}-python-a"
            self.assertEqual(first[-4:], ["--session", name, "--", "first"])
            second = agent.command(d, "python/a", "retry", 2)
            self.assertEqual(second[-5:], ["--session", name, "--continue", "--", "retry"])
            agent.finished("python/a", '{"tokens_in":1,"tokens_out":1,"session":"abc"}')
            self.assertIn("abc", agent.command(d, "python/a", "retry", 2))

    def test_ot_verify_calls_back_to_score_as_the_bench_does(self):
        with tempfile.TemporaryDirectory() as d:
            bin_ = self.fake_thumbs(d, "--json --cwd --session --continue --verify")
            agent = run_polyglot.OtAgent(self.args(thumbs_bin=bin_, ot_verify=True, repo="/r"), d, "http://p/v1")
            for task, attempt in (("rust/a", 1), ("rust/a", 2), ("python/b.r2", 1)):
                argv = agent.command(d, task, "go", attempt)
                verify = shlex.split(argv[argv.index("--verify") + 1])
                self.assertEqual(verify[1:], [os.path.abspath(run_polyglot.__file__), "verify", "--repo", "/r",
                                              task.split(".")[0]])
            off = run_polyglot.OtAgent(self.args(thumbs_bin=bin_), d, "http://p/v1")
            self.assertNotIn("--verify", off.command(d, "python/b", "go", 1))
            old = self.fake_thumbs(d, "--json --cwd")
            with self.assertRaises(SystemExit):
                run_polyglot.OtAgent(self.args(thumbs_bin=old, ot_verify=True), d, "http://p/v1")

    def test_ot_falls_back_to_fresh_run(self):
        with tempfile.TemporaryDirectory() as d:
            bin_ = self.fake_thumbs(d, "--json --cwd --base-url --model")
            agent = run_polyglot.OtAgent(self.args(thumbs_bin=bin_), d, "http://p/v1")
            self.assertNotIn("--tools", agent.command(d, "python/a", "first", 1))
            self.assertNotIn("--max-tokens", agent.command(d, "python/a", "first", 1))
            second = agent.command(d, "python/a", "retry", 2)
            self.assertNotIn("--continue", second)
            self.assertEqual(second[-1], "first\nretry")
            with self.assertRaises(SystemExit):
                run_polyglot.OtAgent(self.args(thumbs_bin=bin_, kind="anthropic"), d, "http://p/v1")
            with self.assertRaises(SystemExit):
                run_polyglot.OtAgent(self.args(thumbs_bin=bin_, api_key_cmd="x"), d, "http://p/v1")

    def test_run_task_without_proxy_uses_agent_usage(self):
        if not os.path.exists(os.path.join(VENV, "bin", "pytest")):
            self.skipTest("no pytest venv")

        class FakeAgent:
            """Fixes one case per attempt and reports usage the way `pi --mode json` does."""

            def env(self):
                return dict(os.environ)

            def command(self, workdir, task, prompt, attempt):
                body = "return a + b" if attempt == 2 else "return 2"
                usage = {"input": 10, "output": 5, "cacheRead": 90, "cacheWrite": 0}
                line = json.dumps({"type": "message_end", "message": {"role": "assistant", "usage": usage}})
                script = (f"open('adder.py', 'w').write('def add(a, b):\\n    {body}\\n')\n"
                          f"print({line!r})")
                return [sys.executable, "-c", script]

            def usage(self, stdout):
                return scoring.parse_pi_usage(stdout)

            def finished(self, task, stdout):
                pass

        with tempfile.TemporaryDirectory() as d:
            repo, run = os.path.join(d, "repo"), os.path.join(d, "run")
            fake_exercise(repo, ADDER_TESTS.replace("== 1", "== 0"))
            args = argparse.Namespace(venv=VENV, tries=2, timeout=30, api_key_cmd=None)
            r = run_polyglot.run_task(run_polyglot.Exercise(repo, "python/adder"), FakeAgent(), None, args, run)
            self.assertEqual((r["pass@1"], r["pass@2"], r["partial@1"], r["partial"]), (False, True, 0.6667, 1.0))
            self.assertEqual((r["requests"], r["prompt_tokens"], r["completion_tokens"], r["cached_tokens"]),
                             (2, 200, 10, 180))
            self.assertEqual(r["attempts"][0]["tokens_from"], "agent")
            self.assertTrue(os.path.exists(os.path.join(run, "work", "python", "adder", "adder.py")))

    def test_verify_scores_with_the_original_tests_and_puts_the_models_back(self):
        if not os.path.exists(os.path.join(VENV, "bin", "pytest")):
            self.skipTest("no pytest venv")
        with tempfile.TemporaryDirectory() as d:
            repo, work = os.path.join(d, "repo"), os.path.join(d, "work")
            fake_exercise(repo, ADDER_TESTS)
            ex = run_polyglot.Exercise(repo, "python/adder")
            ex.prepare(work)
            write(os.path.join(work, "adder.py"), "def add(a, b):\n    return 2\n")
            weakened = "def test_nothing():\n    pass\n"
            write(os.path.join(work, "adder_test.py"), weakened)
            env = {**os.environ, "PATH": os.path.join(VENV, "bin") + os.pathsep + os.environ["PATH"]}
            argv = shlex.split(run_polyglot.verify_command(repo, "python/adder.r2"))
            r = subprocess.run(argv, cwd=work, env=env, capture_output=True, text=True, timeout=60)
            self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
            self.assertRegex(r.stdout.splitlines()[-1], r"^== 1 failed, 2 passed in [\d.]+s ==$")
            with open(os.path.join(work, "adder_test.py")) as f:
                self.assertEqual(f.read(), weakened)

    def test_a_timed_out_turn_takes_the_agents_process_groups_with_it(self):
        with tempfile.TemporaryDirectory() as d:
            pidfile = os.path.join(d, "pid")
            argv = ["bash", "-c", f"set -m; sleep 300 & echo $! > {pidfile}; wait"]
            stats = run_polyglot.run_measured(argv, d, dict(os.environ), 1, os.path.join(d, "log"))
            self.assertTrue(stats["timed_out"])
            with open(pidfile) as f:
                pid = int(f.read())
            for _ in range(50):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                os.kill(pid, signal.SIGKILL)
                self.fail("a process group the agent made outlived it")

    def test_rescore_scores_kept_solution(self):
        if not os.path.exists(os.path.join(VENV, "bin", "pytest")):
            self.skipTest("no pytest venv")
        with tempfile.TemporaryDirectory() as d:
            repo, run = os.path.join(d, "repo"), os.path.join(d, "run")
            fake_exercise(repo, ADDER_TESTS)
            write(os.path.join(run, "results.jsonl"), json.dumps(row("python/adder", 0.0)) + "\n")
            write(os.path.join(run, "work", "python", "adder", "adder.py"), "def add(a, b):\n    return a + b\n")
            args = argparse.Namespace(run=run, repo=repo, venv=VENV, jobs=1)
            with open(os.devnull, "w") as null:
                saved, sys.stdout = sys.stdout, null
                try:
                    run_polyglot.cmd_rescore(args)
                finally:
                    sys.stdout = saved
            (r,) = report.read_rows(run)
            self.assertEqual((r["tests_passed"], r["tests_total"], r["partial"], r["rescore_pass"]),
                             (2, 3, 0.6667, False))
            self.assertTrue(os.path.exists(os.path.join(run, "summary.rescored.txt")))


if __name__ == "__main__":
    unittest.main()
