"""Tests for run_polyglot.py's --jobs, --repeat, --base-url and --tasks-file, stdlib only.

Everything runs against fakes: a fake model server on a free port, fake
thumbs and pi binaries that call it, and a fake pytest, so no test needs a
model, a venv or the Polyglot checkout.

Usage:
    python3 -m unittest discover -s bench -p 'test_*.py'
"""

import http.server
import io
import json
import os
import stat
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import report  # noqa: E402
import run_polyglot  # noqa: E402

# Each fake task makes `requests` model calls per attempt with `prompt` prompt
# tokens each, so the proxy's count for a task is known exactly, and a call
# that leaked into a neighbour's count would show.  fix_on_retry tasks fail
# the first attempt, so the retry has to continue the right session.
TASKS = {
    "python/alpha": {"requests": 1, "prompt": 101, "fix_on_retry": False},
    "python/beta": {"requests": 2, "prompt": 203, "fix_on_retry": True},
    "python/gamma": {"requests": 3, "prompt": 307, "fix_on_retry": False},
    "rust/delta": {"requests": 1, "prompt": 409, "fix_on_retry": True},
}
# Long enough that calls from different tasks overlap at the server.
CALL_S = 0.25

TESTS = "from adder import add\n\n\ndef test_one():\n    pass\n\n\ndef test_two():\n    pass\n\n\ndef test_three():\n    pass\n"

FAKE_PYTEST = """import os, sys
src = open("adder.py").read()
if "a + b" in src:
    print("===== 3 passed in 0.01s =====")
    sys.exit(0)
print("===== 1 passed, 2 failed in 0.01s =====")
sys.exit(1)
"""

# Rust exercises run cargo, so the fake venv has one that speaks cargo's test summary.
FAKE_CARGO = """import sys
src = open("adder.py").read()
print("     Running tests/adder.rs (target/debug/deps/adder-0)")
if "a + b" in src:
    print("test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
    sys.exit(0)
print("test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out")
sys.exit(101)
"""

# Shared by both fake agents: make the spec's calls, then write the solution.
AGENT_COMMON = r"""
import json, os, sys, time, urllib.request

def call(base_url, spec, tag):
    body = json.dumps({"model": "m", "messages": [{"role": "user", "content": tag}],
                       "fake_prompt_tokens": spec["prompt"]}).encode()
    req = urllib.request.Request(base_url.rstrip("/") + "/chat/completions", data=body,
                                 headers={"content-type": "application/json"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=30) as r:
        return json.load(r)["usage"]

def work(cwd, base_url, prompt, tag):
    spec = json.load(open(os.path.join(cwd, "spec.json")))
    usage = [call(base_url, spec, tag) for _ in range(spec["requests"])]
    retry = "testing errors" in prompt
    good = retry or not spec["fix_on_retry"]
    with open(os.path.join(cwd, "adder.py"), "w") as f:
        f.write("def add(a, b):\n    return " + ("a + b" if good else "0") + "\n")
    return usage

def log(entry):
    with open(os.path.join(os.environ["FAKE_AGENT_LOG"], f"{time.time_ns()}-{os.getpid()}.json"), "w") as f:
        json.dump(entry, f)
"""

FAKE_THUMBS = AGENT_COMMON + r"""
argv = sys.argv[1:]
if argv[:2] == ["run", "--help"]:
    print("--json --tools --cwd --base-url --model --session --continue --trace-dir --max-tokens")
    sys.exit(0)
if argv[:1] == ["--version"]:
    print("thumbs fake")
    sys.exit(0)
def opt(name):
    return argv[argv.index(name) + 1] if name in argv else None
prompt = argv[argv.index("--") + 1]
session = opt("--session")
usage = work(opt("--cwd"), opt("--base-url"), prompt, session)
log({"agent": "ot", "argv": argv})
print(json.dumps({"tokens_in": sum(u["prompt_tokens"] for u in usage),
                  "tokens_out": sum(u["completion_tokens"] for u in usage),
                  "requests": len(usage), "session": session}))
"""

FAKE_PI = AGENT_COMMON + r"""
argv = sys.argv[1:]
if argv[:1] == ["--version"]:
    print("pi fake")
    sys.exit(0)
def opt(name):
    return argv[argv.index(name) + 1] if name in argv else None
with open(os.path.join(opt("--agent-dir"), "models.json")) as f:
    base_url = json.load(f)["providers"]["otbench"]["baseUrl"]
prompt = argv[argv.index("--") + 1]
usage = work(os.getcwd(), base_url, prompt, opt("--session-dir"))
log({"agent": "pi", "argv": argv, "base_url": base_url})
for u in usage:
    print(json.dumps({"type": "message_end", "message": {"role": "assistant", "usage": {
        "input": u["prompt_tokens"], "output": u["completion_tokens"], "cacheRead": 0, "cacheWrite": 0}}}))
"""


class FakeModel(http.server.BaseHTTPRequestHandler):
    """Answers chat completions slowly, with the prompt tokens the caller asked for, and counts overlap."""

    protocol_version = "HTTP/1.1"
    lock = threading.Lock()
    in_flight = 0
    peak = 0
    paths = []

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        cls = type(self)
        with cls.lock:
            cls.in_flight += 1
            cls.peak = max(cls.peak, cls.in_flight)
            cls.paths.append(self.path)
        time.sleep(CALL_S)
        with cls.lock:
            cls.in_flight -= 1
        out = json.dumps({"choices": [{"message": {"content": "ok"}}],
                          "usage": {"prompt_tokens": body["fake_prompt_tokens"], "completion_tokens": 7}}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


def write(path, text, executable=False):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    if executable:
        os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)


def rows_of(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


class Fixture:
    """A fake Polyglot repo, venv, agents and model server under one temp dir."""

    def __init__(self, d):
        self.d = d
        self.repo = os.path.join(d, "repo")
        for name, spec in TASKS.items():
            lang, slug = name.split("/")
            ex = os.path.join(self.repo, lang, "exercises", "practice", slug)
            write(os.path.join(ex, ".meta", "config.json"),
                  json.dumps({"files": {"solution": ["adder.py"], "test": ["adder_test.py"]}}))
            write(os.path.join(ex, ".docs", "instructions.md"), f"Task {name}.\n")
            write(os.path.join(ex, "adder.py"), "def add(a, b):\n    pass\n")
            write(os.path.join(ex, "adder_test.py"), TESTS)
            write(os.path.join(ex, "spec.json"), json.dumps(spec))
        self.venv = os.path.join(d, "venv")
        shebang = f"#!{sys.executable}\n"
        write(os.path.join(self.venv, "bin", "pytest"), shebang + FAKE_PYTEST, executable=True)
        write(os.path.join(self.venv, "bin", "cargo"), shebang + FAKE_CARGO, executable=True)
        self.thumbs = os.path.join(d, "bin", "thumbs")
        write(self.thumbs, shebang + FAKE_THUMBS, executable=True)
        self.pi = os.path.join(d, "bin", "pi")
        write(self.pi, shebang + FAKE_PI, executable=True)
        self.agent_log = os.path.join(d, "agent-log")
        os.makedirs(self.agent_log)
        self.tasks_file = os.path.join(d, "screen.txt")
        write(self.tasks_file, "# a screen subset, the way bench/polyglot_screen.txt is written\n"
              + "\n".join(f"{name}  # spec {spec['requests']} calls" for name, spec in TASKS.items())
              + "\npython/alpha\n")
        FakeModel.in_flight = FakeModel.peak = 0
        FakeModel.paths = []
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeModel)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.port = self.server.server_port

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def run(self, *extra, agent="ot"):
        runs = tempfile.mkdtemp(dir=self.d, prefix="runs-")
        argv = ["run_polyglot.py", "run", "--agent", agent, "--repo", self.repo, "--venv", self.venv,
                "--runs", runs, "--tasks-file", self.tasks_file, "--timeout", "60",
                "--thumbs-bin", self.thumbs, "--pi-bin", self.pi, *extra]
        saved = sys.argv
        out = io.StringIO()
        os.environ["FAKE_AGENT_LOG"] = self.agent_log
        sys.argv = argv
        try:
            with redirect_stdout(out):
                run_polyglot.main()
        finally:
            sys.argv = saved
            os.environ.pop("FAKE_AGENT_LOG", None)
        (run_dir,) = [os.path.join(runs, n) for n in os.listdir(runs)]
        return run_dir, out.getvalue()

    def agent_calls(self):
        calls = []
        for name in sorted(os.listdir(self.agent_log)):
            with open(os.path.join(self.agent_log, name)) as f:
                calls.append(json.load(f))
        return calls


def expected(task, attempts):
    spec = TASKS[task]
    return spec["requests"] * attempts, spec["requests"] * attempts * spec["prompt"]


class JobsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.fx = Fixture(self.tmp.name)

    def tearDown(self):
        self.fx.close()
        self.tmp.cleanup()

    def check_tokens(self, rows):
        """Each row's proxy count is exactly its own task's calls, so nothing leaked between slots."""
        for r in rows:
            attempts = len(r["attempts"])
            self.assertEqual(attempts, 2 if TASKS[r["task"]]["fix_on_retry"] else 1, r["task"])
            self.assertEqual((r["requests"], r["prompt_tokens"]), expected(r["task"], attempts), r["task"])
            self.assertEqual(r["completion_tokens"], 7 * r["requests"])
            self.assertTrue(all(a["tokens_from"] == "proxy" for a in r["attempts"]))
            self.assertEqual((r["pass@2"], r["partial"]), (True, 1.0))

    def test_jobs_and_repeat_through_per_slot_proxies(self):
        run_dir, out = self.fx.run("--jobs", "3", "--repeat", "2", "--base-url",
                                   f"http://127.0.0.1:{self.fx.port}/v1")
        rows = rows_of(os.path.join(run_dir, "results.jsonl"))
        # The duplicate python/alpha line in the tasks file runs once per rep.
        self.assertEqual(sorted((r["task"], r["rep"]) for r in rows),
                         sorted((t, k) for t in TASKS for k in (1, 2)))
        self.check_tokens(rows)
        self.assertGreaterEqual(FakeModel.peak, 2, "tasks never overlapped, so --jobs wasn't tested")
        # The /v1 on --base-url is the server's, so the proxy mustn't add a second one.
        self.assertEqual(set(FakeModel.paths), {"/v1/chat/completions"})

        with open(os.path.join(run_dir, "meta.json")) as f:
            meta = json.load(f)
        self.assertEqual((meta["jobs"], meta["repeat"], meta["tasks"]), (3, 2, len(TASKS)))
        self.assertEqual(meta["upstream"], f"http://127.0.0.1:{self.fx.port}")
        self.assertEqual(meta["subset_path"], self.fx.tasks_file)

        logged = 0
        for n in (1, 2, 3):
            logged += len(rows_of(os.path.join(run_dir, f"proxy-{n}.jsonl")))
        self.assertFalse(os.path.exists(os.path.join(run_dir, "proxy.jsonl")))
        self.assertEqual(logged, sum(r["requests"] for r in rows))

        calls = self.fx.agent_calls()
        firsts = [c["argv"] for c in calls if "--continue" not in c["argv"]]
        sessions = [a[a.index("--session") + 1] for a in firsts]
        self.assertEqual(len(sessions), len(set(sessions)), "two task runs shared a session id")
        self.assertEqual(len(sessions), 2 * len(TASKS))
        base = os.path.basename(run_dir)
        self.assertIn(f"{base}-python-beta.r2", sessions)
        retries = [c["argv"] for c in calls if "--continue" in c["argv"]]
        self.assertEqual(len(retries), 2 * sum(s["fix_on_retry"] for s in TASKS.values()))
        for a in retries:
            self.assertIn(a[a.index("--session") + 1], sessions)
        urls = {a[a.index("--base-url") + 1] for a in firsts}
        self.assertEqual(len(urls), 3, "each slot should have its own proxy")

        for t in TASKS:
            for k in (1, 2):
                self.assertTrue(os.path.exists(os.path.join(run_dir, "work", f"r{k}", t, "adder.py")))
                self.assertTrue(os.path.exists(os.path.join(run_dir, "logs", f"{t.replace('/', '-')}.r{k}.1.out")))

        with open(os.path.join(run_dir, "summary.txt")) as f:
            summary = f.read()
        self.assertIn(f"| all | {len(TASKS)} | 2 (50%) | 4 (100%) | 1.000 |", summary)
        self.assertIn("| rep 1 | 4 |", summary)
        self.assertIn("| rep 2 | 4 |", summary)
        self.assertIn("across reps: mean partial 1.000 sd 0.000", summary)
        self.assertIn("python/gamma r2", out)

        # Rescore finds each rep's kept files from the row's own work path.
        with redirect_stdout(io.StringIO()):
            sys.argv, saved = ["run_polyglot.py", "rescore", run_dir, "--repo", self.fx.repo,
                               "--venv", self.fx.venv, "--jobs", "4"], sys.argv
            try:
                run_polyglot.main()
            finally:
                sys.argv = saved
        rescored = report.read_rows(run_dir)
        self.assertEqual(len(rescored), 2 * len(TASKS))
        self.assertTrue(all(r["rescore_files"] == 1 and r["rescore_pass"] for r in rescored))

    def test_one_job_keeps_the_old_layout(self):
        run_dir, _ = self.fx.run("--only", "python/alpha", "rust/delta",
                                 "--base-url", f"http://127.0.0.1:{self.fx.port}")
        rows = rows_of(os.path.join(run_dir, "results.jsonl"))
        self.assertEqual(sorted(r["task"] for r in rows), ["python/alpha", "rust/delta"])
        self.assertEqual({r["rep"] for r in rows}, {1})
        self.check_tokens(rows)
        self.assertEqual(FakeModel.peak, 1)
        self.assertTrue(os.path.exists(os.path.join(run_dir, "proxy.jsonl")))
        self.assertTrue(os.path.exists(os.path.join(run_dir, "work", "rust", "delta", "adder.py")))
        sessions = [c["argv"][c["argv"].index("--session") + 1] for c in self.fx.agent_calls()]
        self.assertIn(f"{os.path.basename(run_dir)}-rust-delta", sessions)
        with open(os.path.join(run_dir, "meta.json")) as f:
            meta = json.load(f)
        self.assertEqual((meta["jobs"], meta["repeat"]), (1, 1))
        with open(os.path.join(run_dir, "summary.txt")) as f:
            self.assertNotIn("| rep ", f.read())

    def test_pi_slots_each_get_a_models_json_for_their_proxy(self):
        run_dir, _ = self.fx.run("--jobs", "2", "--base-url", f"http://127.0.0.1:{self.fx.port}", agent="pi")
        rows = rows_of(os.path.join(run_dir, "results.jsonl"))
        self.check_tokens(rows)
        urls = set()
        for n in (1, 2):
            with open(os.path.join(run_dir, f"pi-agent-{n}", "models.json")) as f:
                urls.add(json.load(f)["providers"]["otbench"]["baseUrl"])
        self.assertEqual(len(urls), 2)
        self.assertEqual({c["base_url"] for c in self.fx.agent_calls()}, urls)
        retries = [c["argv"] for c in self.fx.agent_calls() if "--continue" in c["argv"]]
        self.assertEqual(len(retries), sum(s["fix_on_retry"] for s in TASKS.values()))

    def test_base_url_reaches_both_agents_without_proxy(self):
        url = f"http://127.0.0.1:{self.fx.port}/v1"
        for agent in ("ot", "pi"):
            run_dir, _ = self.fx.run("--no-proxy", "--jobs", "2", "--only", "python/beta", "rust/delta",
                                     "--base-url", url, agent=agent)
            rows = rows_of(os.path.join(run_dir, "results.jsonl"))
            for r in rows:
                self.assertEqual((r["requests"], r["prompt_tokens"]), expected(r["task"], 2), (agent, r["task"]))
                self.assertTrue(all(a["tokens_from"] == "agent" for a in r["attempts"]))
            if agent == "pi":
                with open(os.path.join(run_dir, "pi-agent", "models.json")) as f:
                    self.assertEqual(json.load(f)["providers"]["otbench"]["baseUrl"], url)
            with open(os.path.join(run_dir, "meta.json")) as f:
                self.assertEqual(json.load(f)["upstream"], url)
        ot = [c["argv"] for c in self.fx.agent_calls() if c["agent"] == "ot"]
        self.assertEqual({a[a.index("--base-url") + 1] for a in ot}, {url})
        self.assertEqual({c["base_url"] for c in self.fx.agent_calls() if c["agent"] == "pi"}, {url})

    def test_bad_task_fails_before_the_run_starts(self):
        bad = os.path.join(self.fx.d, "bad.txt")
        write(bad, "python/alpha\npython/nope\n")
        runs = os.path.join(self.fx.d, "bad-runs")
        sys.argv, saved = ["run_polyglot.py", "run", "--agent", "ot", "--repo", self.fx.repo, "--runs", runs,
                           "--tasks-file", bad, "--thumbs-bin", self.fx.thumbs], sys.argv
        try:
            with self.assertRaises(SystemExit) as cm:
                run_polyglot.main()
        finally:
            sys.argv = saved
        self.assertIn("python/nope", str(cm.exception))
        self.assertFalse(os.path.exists(runs))

    def test_screen_subset_file_loads(self):
        names = run_polyglot.load_subset(os.path.join(run_polyglot.HERE, "polyglot_screen.txt"))
        self.assertTrue(names)
        self.assertTrue(all(n.count("/") == 1 and n.split("/")[0] in run_polyglot.LANGS for n in names))
        full = set(run_polyglot.load_subset(os.path.join(run_polyglot.HERE, "polyglot_subset.txt")))
        self.assertLessEqual(set(names), full)


class StopTest(unittest.TestCase):
    def test_stop_kills_a_running_agent(self):
        with tempfile.TemporaryDirectory() as d:
            run_polyglot.STOP.clear()
            timer = threading.Timer(0.3, run_polyglot.STOP.set)
            timer.start()
            try:
                started = time.monotonic()
                stats = run_polyglot.run_measured([sys.executable, "-c", "import time; time.sleep(30)"],
                                                  d, dict(os.environ), 60, os.path.join(d, "a"))
            finally:
                timer.cancel()
                run_polyglot.STOP.clear()
            self.assertLess(time.monotonic() - started, 5)
            self.assertFalse(stats["timed_out"])


def row(task, rep, partial, **kw):
    base = {"task": task, "lang": task.split("/")[0], "rep": rep, "pass@1": partial == 1.0, "pass@2": partial == 1.0,
            "partial": partial, "tests_passed": int(partial * 10), "tests_total": 10, "wall_s": 10.0,
            "prompt_tokens": 100, "completion_tokens": 10, "requests": 3, "cpu_s": 1.0,
            "peak_rss_mb": 200, "timed_out": False}
    return {**base, **kw}


class RepReportTest(unittest.TestCase):
    ROWS = [
        row("python/b", 2, 0.5, completion_tokens=30, requests=5),
        row("python/a", 1, 1.0),
        row("rust/c", 1, 0.0, timed_out=True),
        row("python/b", 1, 0.0),
        row("rust/c", 2, 0.25),
        row("python/a", 2, 0.0, peak_rss_mb=300),
    ]

    def test_collapse_means_each_task_over_reps(self):
        tasks = report.collapse(self.ROWS)
        self.assertEqual([t["task"] for t in tasks], ["python/a", "python/b", "rust/c"])
        a, b, c = tasks
        self.assertEqual((a["reps"], a["partial"], a["pass@2"], a["peak_rss_mb"]), (2, 0.5, 0.5, 300))
        self.assertEqual((b["partial"], b["completion_tokens"], b["requests"]), (0.25, 20, 4))
        self.assertEqual(c["timed_out"], 0.5)

    def test_collapse_leaves_single_rep_rows_alone(self):
        rows = [row("rust/c", 1, 0.0), row("python/a", 1, 1.0)]
        self.assertEqual(report.collapse(rows), sorted(rows, key=report.order))

    def test_summary_shows_means_and_each_rep(self):
        text = report.summary(self.ROWS)
        # 3 tasks; python/a passed one rep of two, so 0.5 of a pass.
        self.assertIn("| all | 3 | 0.5 (17%) | 0.5 (17%) | 0.292 |", text)
        self.assertIn("| rep 1 | 3 | 1 (33%) | 1 (33%) | 0.333 |", text)
        self.assertIn("| rep 2 | 3 | 0 (0%) | 0 (0%) | 0.250 |", text)
        self.assertIn("across reps: mean partial 0.292 sd 0.059, total out tokens 40 sd 14, total requests 10 sd 1",
                      text)
        # Total wall s is the mean rep's total, not the sum over every rep.
        (all_line,) = [line for line in text.splitlines() if line.startswith("| all |")]
        self.assertIn("| 0.250 | 10 | 30 |", all_line)

    def test_compare_uses_per_task_means(self):
        other = [row("python/a", 1, 1.0), row("python/b", 1, 1.0), row("rust/c", 1, 0.5)]
        text = report.compare(self.ROWS, other, "x3", "x1")
        self.assertIn("| metric (3 common tasks) | x3 | x1 |", text)
        self.assertIn("| python/a | 0.500 (mean of 2, passed 1) | 1.000 (10/10) pass | +0.500 |", text)
        self.assertIn("| rust/c | 0.125 (mean of 2, passed 0) | 0.500 (5/10) | +0.375 |", text)


if __name__ == "__main__":
    unittest.main()
