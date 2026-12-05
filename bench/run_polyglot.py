"""Run an agent on a fixed Aider Polyglot subset and record what it cost.

Usage:
    python3 bench/run_polyglot.py run --agent pi --pi-bin <path to pi>
    python3 bench/run_polyglot.py run --agent ot --subset bench/polyglot_dev.txt
    python3 bench/run_polyglot.py run --agent ot --only python/bowling
    python3 bench/run_polyglot.py rescore ~/dev/ot-bench/runs/pi-<ts>
    python3 bench/run_polyglot.py summary ~/dev/ot-bench/runs/pi-<ts>
    python3 bench/run_polyglot.py compare ~/dev/ot-bench/runs/pi-<ts> ~/dev/ot-bench/runs/ot-<ts>
    python3 bench/run_polyglot.py subset > bench/polyglot_subset.txt

Setup, outside the tree (rule 19):
    git clone https://github.com/Aider-AI/polyglot-benchmark ~/dev/ot-bench/polyglot-benchmark
    git -C ~/dev/ot-bench/polyglot-benchmark checkout <commit in polyglot_subset.txt>
    python3 -m venv ~/dev/ot-bench/venv && ~/dev/ot-bench/venv/bin/pip install pytest

Each exercise is copied, without its .meta (which holds the reference
solution), into a fresh temp dir.  The agent gets Aider's prompt shape: the
exercise's .docs, then which files to change and which hold the tests.  The
tests are restored from the original and run.  If they fail, the agent gets
one more turn with the test output (Aider's two attempts).

Pass rate alone can't separate harnesses on a small model that passes
nothing, so every attempt also records tests_passed / tests_total and
partial = passed / total (see scoring.py).  `rescore` recomputes that for
an old run from its kept solution files.

Every model call goes through bench/proxy.py, started here on a free port,
so tokens and request times are measured the same way for every agent.
With --no-proxy the agent talks to --upstream itself, and tokens come from
the agent's own report: `thumbs run --json` for ot, `pi --mode json` for pi.
Agent CPU time and peak RSS come from wait4() on the agent process, which
counts every descendant it waited for (the same numbers /usr/bin/time -l
prints), so tests the agent runs itself are in its CPU time.

--api-key-cmd is a shell command that prints a key.  It runs before every
task, so short-lived tokens stay fresh, and the key reaches the agent only
through the OT_BENCH_API_KEY environment variable: never argv, logs or
meta.json.

Results go to ~/dev/ot-bench/runs/<agent>-<timestamp>/: results.jsonl (one
line per exercise and rep, in the order they finished), summary.txt,
meta.json, proxy.jsonl (proxy-<n>.jsonl with --jobs), per-attempt agent and
test logs, and the final solution files under work/ (work/r<k>/ with
--repeat).

Agents:
    pi  Pi with its four tools and --continue for the retry turn.  By
        default a models.json points it at the proxy.  --pi-provider and
        --pi-model use one of Pi's built-in providers instead (a gateway
        run), which implies --no-proxy.  Point --pi-bin at the pi binary
        itself, past any wrapper that adds a sandbox, extensions or prompt
        text, so the run measures stock Pi.
    ot  thumbs run --json --tools pi --cwd <dir> --base-url <proxy>/v1
        --model <model>, with traces under the run dir.  When `thumbs run
        --help` lists --session and --continue, the first attempt names its
        session and the retry continues it; otherwise the retry is a fresh
        run whose prompt carries the first prompt and the test output.
        --thumbs-config picks the config file, which is how an experiment
        differs from the baseline (rule 16).  --ot-verify passes `thumbs
        run --verify` a call back into this script (`verify`), so thumbs
        scores each change itself the way the bench will: with the
        exercise's own tests, whatever the model did to its copies, and
        SCORE_CMDS for partial credit.  [verify] in the config says what
        thumbs does with the score.

Ablations: every way ot differs from Pi is a config key (system_prompt_file,
tool_text_file, tool_order, error_prefix, [guards], [builtins]), so one
thumbs build runs Pi-equivalent and then one lever at a time:
    python3 bench/pi_profile.py      # Pi's prompt and tool text, outside the tree
    python3 bench/run_polyglot.py run --agent ot --thumbs-config ~/dev/ot-bench/ablations/pi-equiv.toml
--label names the run dir ot-<label>-<timestamp>, and defaults to the config
file's name, so that run lands in ot-pi-equiv-<timestamp> (and +guards.toml in
ot-plus-guards-<timestamp>).  The config is
copied into the run dir, and each trace's session.opened has all of it.

The screen (wip/20261205-hill-climb.md) trades one long serial run for many
short parallel ones:
    python3 bench/run_polyglot.py run --agent ot --tasks-file bench/polyglot_screen.txt \
        --jobs 4 --repeat 3 --base-url http://127.0.0.1:8081
--tasks-file is --subset under the name a screen file goes by.  --jobs N runs
N tasks at once, each with its own proxy (proxy-<n>.jsonl), so a task's tokens
are the calls on its own proxy and never a neighbour's; the server needs at
least N slots (llama-server --parallel N) or tasks queue inside it.  Tokens
and requests mean the same at any --jobs; wall time doesn't, since tasks
share the server.  --repeat K runs the whole set K times into one
run dir, and each result says which rep it was, so `summary` can show each
task's mean over the reps and every rep's totals, which is the run-to-run
spread a lever has to beat.  --base-url is --upstream: a server root or its
/v1 URL, which reaches both agents through the proxy, or directly with
--no-proxy.
"""

import argparse
import concurrent.futures
import glob
import json
import os
import queue
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(HERE)
BENCH = os.path.expanduser("~/dev/ot-bench")
LANGS = {"python": 15, "rust": 10}
KEY_ENV = "OT_BENCH_API_KEY"
# Pi's models.json caps each reply at this, so ot gets the same cap; without
# it a small model's runaway reply can run until the turn times out.
MAX_TOKENS = 8192
# Set when a run is interrupted or a task fails, so every task still running
# with --jobs kills its agent instead of finishing a turn nobody will read.
STOP = threading.Event()

sys.path.insert(0, HERE)

import report  # noqa: E402
import scoring  # noqa: E402


class Interrupted(Exception):
    pass

ADDENDUM = """
####

Use the above instructions to modify the supplied files: {files}
Don't change the names of existing functions or classes, as they may be referenced from other code like unit tests, etc.
Only use standard libraries, don't suggest installing any packages.
The tests are in {tests}. You can run them with `{test_cmd}`. Don't change the tests.
"""

RETRY = """{errors}
####

See the testing errors above.
The tests are correct, don't try and change them.
Fix the code in {files} to resolve the errors.
"""

TEST_CMDS = {
    "python": ["pytest"],
    "rust": ["cargo", "test", "--", "--include-ignored"],
}

# Cargo stops at the first failing test binary, which hides the rest from
# partial credit.  This run only scores; the agent still sees TEST_CMDS output.
SCORE_CMDS = {
    "rust": ["cargo", "test", "--no-fail-fast", "--", "--include-ignored"],
}


def make_subset(repo):
    """Every Nth exercise of each language's sorted list, so the pick is fixed and spread out."""
    picks = []
    for lang, k in LANGS.items():
        names = sorted(os.listdir(os.path.join(repo, lang, "exercises", "practice")))
        picks += [f"{lang}/{names[i * len(names) // k]}" for i in range(k)]
    return picks


def load_subset(path):
    with open(path) as f:
        return [s for s in (line.split("#", 1)[0].strip() for line in f) if s]


def run_capture(argv, cwd, env, timeout):
    try:
        r = subprocess.run(
            argv, cwd=cwd, env=env, timeout=timeout,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
            text=True, errors="replace",
        )
        return r.returncode == 0, r.stdout
    except subprocess.TimeoutExpired as e:
        out = e.stdout or ""
        if isinstance(out, bytes):
            out = out.decode(errors="replace")
        return False, out + f"\ntests timed out after {timeout}s"


class Exercise:
    def __init__(self, repo, name):
        self.name = name
        self.lang, slug = name.split("/")
        self.src = os.path.join(repo, self.lang, "exercises", "practice", slug)
        with open(os.path.join(self.src, ".meta", "config.json")) as f:
            files = json.load(f)["files"]
        self.solution = files["solution"]
        self.tests = files["test"]

    def instructions(self):
        text = ""
        for doc in ("introduction.md", "instructions.md", "instructions.append.md"):
            path = os.path.join(self.src, ".docs", doc)
            if os.path.exists(path):
                with open(path) as f:
                    text += f.read()
        return text

    def prompt(self):
        return self.instructions() + ADDENDUM.format(
            files=" ".join(self.solution),
            tests=" ".join(self.tests),
            test_cmd=" ".join(TEST_CMDS[self.lang]),
        )

    def retry_prompt(self, errors):
        return RETRY.format(errors=errors, files=" ".join(self.solution))

    def prepare(self, workdir):
        shutil.copytree(self.src, workdir, ignore=shutil.ignore_patterns(".meta", "target"), dirs_exist_ok=True)

    def test(self, workdir, env, timeout=180):
        """Restore the tests, run them, and score the run: (ok, clipped output, seconds, score)."""
        for t in self.tests:
            shutil.copy(os.path.join(self.src, t), os.path.join(workdir, t))
        started = time.monotonic()
        ok, out, _, result = self.run_tests(workdir, env, timeout)
        # macOS temp dirs show up under /private too, depending on who prints them.
        for path in sorted({os.path.realpath(workdir), workdir}, key=len, reverse=True):
            out = out.replace(path + "/", "").replace(path, ".")
        # Cargo prints this while another task's cargo holds the shared package cache,
        # so whether it shows up depends on which tasks happen to run together.
        out = "\n".join(l for l in out.splitlines() if "Blocking waiting for file lock" not in l)
        clipped = clip(out)
        return ok, clipped, time.monotonic() - started, result

    def run_tests(self, workdir, env, timeout):
        """Run the tests as they stand: (ok, output, the output scored, score)."""
        ok, out = run_capture(TEST_CMDS[self.lang], workdir, env, timeout)
        scored = out
        if not ok and self.lang in SCORE_CMDS:
            scored = run_capture(SCORE_CMDS[self.lang], workdir, env, timeout)[1]
        result = scoring.score(self.lang, scored, [os.path.join(self.src, t) for t in self.tests])
        if ok:
            result.update({"tests_total": result["tests_passed"], "partial": 1.0})
        return ok, out, scored, result

    def verify(self, workdir, env, timeout=None):
        """Score the work in workdir as test() will, for `thumbs run --verify`.  The exercise's
        own tests go in for the run and the model's copies come back after, so the model never
        sees the swap.  A verify killed partway leaves the originals, which test() puts back
        anyway.  Returns (ok, the output scored, score)."""
        mine = {}
        for t in self.tests:
            path = os.path.join(workdir, t)
            with open(os.path.join(self.src, t), "rb") as f:
                original = f.read()
            try:
                with open(path, "rb") as f:
                    current = f.read()
            except FileNotFoundError:
                current = None
            if current != original:
                mine[path] = current
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "wb") as f:
                    f.write(original)
        try:
            ok, _, scored, result = self.run_tests(workdir, env, timeout)
        finally:
            for path, current in mine.items():
                if current is None:
                    os.remove(path)
                else:
                    with open(path, "wb") as f:
                        f.write(current)
        return ok, scored, result

    def keep(self, workdir, dest):
        """Copy the solution files to dest, keeping their paths inside the exercise."""
        for f in self.solution:
            src = os.path.join(workdir, f)
            if os.path.exists(src):
                os.makedirs(os.path.dirname(os.path.join(dest, f)), exist_ok=True)
                shutil.copy(src, os.path.join(dest, f))

    def restore(self, kept, workdir):
        """Put kept solution files back; older runs kept only basenames."""
        found = 0
        for f in self.solution:
            for src in (os.path.join(kept, f), os.path.join(kept, os.path.basename(f))):
                if os.path.exists(src):
                    shutil.copy(src, os.path.join(workdir, f))
                    found += 1
                    break
        return found


def clip(text, head=120, tail=30):
    """Keep the first errors and the summary; a full cargo log can fill a small model's context."""
    lines = text.splitlines()
    if len(lines) <= head + tail:
        return text
    return "\n".join(lines[:head] + [f"... {len(lines) - head - tail} lines cut ..."] + lines[-tail:])


def server_root(url):
    """A server root from a root or a /v1 URL: the proxy adds the client's own /v1 path."""
    root = url.rstrip("/")
    return root[: -len("/v1")] if root.endswith("/v1") else root


def api_base(upstream):
    """The /v1 base URL agents use for a server root."""
    up = upstream.rstrip("/")
    return up if up.endswith("/v1") else up + "/v1"


def fetch_key(cmd):
    """Run the key command; its output is the key and is never echoed."""
    if not cmd:
        return None
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
    key = r.stdout.strip()
    if r.returncode != 0 or not key:
        raise SystemExit(f"--api-key-cmd exited {r.returncode} and printed {'nothing' if not key else 'a key'}; "
                         "run it by hand to see why")
    return key


def redact_argv(argv):
    out, hide = [], False
    for a in argv:
        if hide:
            out.append("<cmd>")
            hide = False
        elif a == "--api-key-cmd":
            out.append(a)
            hide = True
        elif a.startswith("--api-key-cmd="):
            out.append("--api-key-cmd=<cmd>")
        else:
            out.append(a)
    return out


class Proxy:
    def __init__(self, upstream, log, cache=None):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.log = log
        self.proc = subprocess.Popen(
            [sys.executable, "-I", os.path.join(HERE, "proxy.py"),
             "--listen", f"127.0.0.1:{self.port}", "--upstream", upstream, "--log", log]
            + (["--cache", cache] if cache else []),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("proxy did not start")

    @property
    def base_url(self):
        return f"http://127.0.0.1:{self.port}/v1"

    def calls(self, start, end):
        if not os.path.exists(self.log):
            return []
        with open(self.log) as f:
            rows = [json.loads(line) for line in f if line.strip()]
        return [r for r in rows if start <= r.get("start_ts", r["ts"]) <= end]

    def stop(self):
        self.proc.terminate()
        self.proc.wait()


def tally(calls):
    def total(key):
        return sum(c.get(key) or 0 for c in calls)

    return {
        "requests": len(calls),
        "prompt_tokens": total("prompt_tokens"),
        "completion_tokens": total("completion_tokens"),
        "cached_tokens": total("cached_tokens"),
        "max_prompt_tokens": max((c.get("prompt_tokens") or 0 for c in calls), default=0),
        "model_s": round(total("duration_s"), 2),
        "errors": sum(1 for c in calls if c.get("error") or c.get("status") != 200),
    }


UNKNOWN_USAGE = {"requests": None, "prompt_tokens": None, "completion_tokens": None, "cached_tokens": None}


def kill_session(sid):
    """SIGKILL every process in session sid.  Killing the agent's process group misses the
    groups it made itself (thumbs runs each command and verify run in its own, so it can
    stop them), and those would go on running in a workdir that's about to go."""
    try:
        out = subprocess.run(["ps", "-A", "-o", "pid="], capture_output=True, text=True).stdout
    except OSError:
        return
    for pid in (int(p) for p in out.split()):
        try:
            if pid != os.getpid() and os.getsid(pid) == sid:
                os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def run_measured(argv, cwd, env, timeout, log_prefix):
    """Run one agent turn; return wall time, CPU time, peak RSS, exit status and whether it timed out."""
    started = time.monotonic()
    with open(log_prefix + ".out", "wb") as out, open(log_prefix + ".err", "wb") as err:
        proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=err, start_new_session=True)
        timed_out = False
        while True:
            pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
            if pid:
                break
            stopped = STOP.is_set()
            if stopped or time.monotonic() - started > timeout:
                timed_out = not stopped
                os.killpg(proc.pid, signal.SIGKILL)
                kill_session(proc.pid)
                pid, status, usage = os.wait4(proc.pid, 0)
                break
            time.sleep(0.1)
        proc.returncode = os.waitstatus_to_exitcode(status)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    kill_session(proc.pid)
    rss = usage.ru_maxrss if sys.platform == "darwin" else usage.ru_maxrss * 1024
    return {
        "wall_s": round(time.monotonic() - started, 2),
        "cpu_s": round(usage.ru_utime + usage.ru_stime, 2),
        "peak_rss_mb": round(rss / 2**20, 1),
        "exit": proc.returncode,
        "timed_out": timed_out,
    }


class PiAgent:
    name = "pi"

    def __init__(self, args, run_dir, base_url, slot=None):
        self.bin = resolve_bin(args.pi_bin)
        self.provider = args.pi_provider or "otbench"
        self.model = args.pi_model or args.model
        self.sessions = os.path.join(run_dir, "pi-sessions")
        # With --jobs each slot has its own proxy, so its own models.json to point at it.
        self.agent_dir = os.path.join(run_dir, "pi-agent" if slot is None else f"pi-agent-{slot}")
        if args.pi_provider:
            providers = {args.pi_provider: {"apiKey": "$" + KEY_ENV}} if args.api_key_cmd else None
        else:
            anthropic = args.kind.startswith("anthropic")
            provider = {
                # Pi's Anthropic client adds /v1/messages itself.
                "baseUrl": base_url[: -len("/v1")] if anthropic and base_url.endswith("/v1") else base_url,
                "api": "anthropic-messages" if anthropic else "openai-completions",
                "apiKey": "$" + KEY_ENV if args.api_key_cmd else "local",
                "models": [{"id": args.model, "contextWindow": args.context, "maxTokens": MAX_TOKENS}],
            }
            if args.kind == "anthropic-bearer" and args.api_key_cmd:
                provider["headers"] = {"Authorization": "Bearer $" + KEY_ENV}
            providers = {"otbench": provider}
        if providers is None:
            # A built-in provider with no key command uses Pi's own stored login.
            self.agent_dir = None
        else:
            os.makedirs(self.agent_dir, exist_ok=True)
            with open(os.path.join(self.agent_dir, "models.json"), "w") as f:
                json.dump({"providers": providers}, f, indent=2)

    def version(self):
        r = subprocess.run([self.bin, "--version"], capture_output=True, text=True, env=self.env())
        return r.stdout.strip()

    def env(self):
        return {**os.environ, "PI_OFFLINE": "1"}

    def command(self, workdir, task, prompt, attempt):
        argv = [self.bin]
        if self.agent_dir:
            argv += ["--agent-dir", self.agent_dir]
        argv += [
            "--session-dir", os.path.join(self.sessions, task.replace("/", "-")),
            "--provider", self.provider, "--model", self.model,
            "--tools", "read,bash,edit,write",
            "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-context-files", "--no-mcp",
            "--mode", "json", "-p",
        ]
        if attempt > 1:
            argv.append("--continue")
        return argv + ["--", prompt]

    def usage(self, stdout):
        return scoring.parse_pi_usage(stdout)

    def finished(self, task, stdout):
        pass


def resolve_bin(path):
    """Agents run inside the exercise dir, so a relative binary path has to be made absolute first."""
    return os.path.abspath(path) if os.sep in path else path


def newest_thumbs():
    found = glob.glob(os.path.join(REPO_ROOT, "target", "*", "release", "thumbs"))
    found = [p for p in found if os.access(p, os.X_OK)]
    return max(found, key=os.path.getmtime) if found else "thumbs"


def help_flags(text):
    return set(re.findall(r"--[a-z][a-z0-9-]*", text))


class OtAgent:
    name = "ot"

    # slot is unused: thumbs takes its base URL on every command line, so nothing per slot lives on disk.
    def __init__(self, args, run_dir, base_url, slot=None):
        self.bin = resolve_bin(args.thumbs_bin or newest_thumbs())
        self.model = args.model
        self.kind = args.kind
        self.base_url = base_url
        self.has_key = bool(args.api_key_cmd)
        self.config = args.thumbs_config
        # Wrappers that build their own args predate the flag.
        self.verify = getattr(args, "ot_verify", False)
        self.repo = os.path.abspath(getattr(args, "repo", "") or "")
        self.trace_dir = os.path.join(run_dir, "ot-traces")
        self.run_name = os.path.basename(run_dir)
        self.first = {}
        self.sessions = {}
        try:
            r = subprocess.run([self.bin, "run", "--help"], capture_output=True, text=True, timeout=30)
            self.flags = help_flags(r.stdout + r.stderr)
        except (OSError, subprocess.TimeoutExpired):
            self.flags = set()
        if self.kind != "openai" and "--kind" not in self.flags:
            raise SystemExit(f"{self.bin} run has no --kind flag, so it can't use --kind {self.kind}")
        if self.has_key and "--api-key-env" not in self.flags:
            raise SystemExit(f"{self.bin} run has no --api-key-env flag, so it can't use --api-key-cmd")
        if self.verify and "--verify" not in self.flags:
            raise SystemExit(f"{self.bin} run has no --verify flag, so it can't use --ot-verify")

    def version(self):
        try:
            r = subprocess.run([self.bin, "--version"], capture_output=True, text=True)
            return r.stdout.strip()
        except OSError:
            return "unknown"

    def env(self):
        return dict(os.environ)

    def can_continue(self):
        return {"--session", "--continue"} <= self.flags

    def command(self, workdir, task, prompt, attempt):
        argv = [self.bin, "run", "--json"]
        if self.config:
            argv += ["--config", self.config]
        if "--tools" in self.flags:
            argv += ["--tools", "pi"]
        argv += ["--cwd", workdir, "--base-url", self.base_url, "--model", self.model]
        if self.kind != "openai":
            argv += ["--kind", self.kind]
        if self.has_key:
            argv += ["--api-key-env", KEY_ENV]
        if "--max-tokens" in self.flags:
            argv += ["--max-tokens", str(MAX_TOKENS)]
        if "--trace-dir" in self.flags:
            argv += ["--trace-dir", self.trace_dir]
        if self.verify:
            argv += ["--verify", verify_command(self.repo, task)]
        if attempt == 1:
            self.first[task] = prompt
            if self.can_continue():
                # Named up front, so a first attempt that timed out can still be continued.
                self.sessions[task] = f"{self.run_name}-{task.replace('/', '-')}"
                argv += ["--session", self.sessions[task]]
        elif self.can_continue() and self.sessions.get(task):
            argv += ["--session", self.sessions[task], "--continue"]
        else:
            prompt = self.first[task] + "\n" + prompt
        return argv + ["--", prompt]

    def usage(self, stdout):
        return scoring.ot_usage(scoring.parse_ot_summary(stdout))

    def finished(self, task, stdout):
        session = scoring.ot_session(scoring.parse_ot_summary(stdout))
        if session:
            self.sessions[task] = session


AGENTS = {"pi": PiAgent, "ot": OtAgent}


# Test output the same from run to run, for both harnesses and the bench's own test
# runs: cargo runs tests on threads that finish in any order, and Python prints sets
# in a hash order that changes per process.  The model reads that output, so without
# this a cached screen diverges whenever a test run is in the history.
REPEATABLE = {"CARGO_TERM_COLOR": "never", "RUST_TEST_THREADS": "1", "PYTHONHASHSEED": "0"}


def agent_env(agent, args, key):
    venv_bin = os.path.join(args.venv, "bin")
    env = {**agent.env(), "PATH": venv_bin + os.pathsep + os.environ["PATH"], **REPEATABLE}
    env.pop(KEY_ENV, None)
    if key:
        env[KEY_ENV] = key
    return env


def verify_command(repo, task):
    """The `thumbs run --verify` command for a task key (name, or name.rN)."""
    name = re.sub(r"\.r\d+$", "", task)
    return shlex.join([sys.executable, os.path.abspath(__file__), "verify", "--repo", repo, name])


def cmd_verify(args):
    """Score the current directory's work for thumbs' [verify]: the scored test output, then a
    summary in pytest's form, which thumbs reads ahead of cargo's lines.  Exit 0 is a full pass."""
    started = time.monotonic()
    ok, scored, result = Exercise(args.repo, args.task).verify(os.getcwd(), os.environ)
    passed, total = result["tests_passed"], result["tests_total"]
    print(scored)
    print(f"== {max(total - passed, 0)} failed, {passed} passed in {time.monotonic() - started:.2f}s ==")
    sys.exit(0 if ok else 1)


def test_env(args):
    venv_bin = os.path.join(args.venv, "bin")
    env = {**os.environ, "PATH": venv_bin + os.pathsep + os.environ["PATH"], **REPEATABLE}
    env.pop(KEY_ENV, None)
    return env


def task_key(name, rep, repeat):
    """What names a task's sessions, logs and kept files: its name, plus its rep when there are several."""
    return name if repeat <= 1 else f"{name}.r{rep}"


def work_path(task, rep, repeat):
    """Where a task's solution is kept, relative to the run dir."""
    return os.path.join("work", task) if repeat <= 1 else os.path.join("work", f"r{rep}", task)


def run_task(ex, agent, proxy, args, run_dir, rep=1):
    repeat = getattr(args, "repeat", 1)
    key = task_key(ex.name, rep, repeat)
    logs = os.path.join(run_dir, "logs")
    os.makedirs(logs, exist_ok=True)
    workdir = tempfile.mkdtemp(prefix="ot-polyglot-")
    try:
        return run_attempts(ex, agent, proxy, args, run_dir, rep, key, logs, workdir)
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


def run_attempts(ex, agent, proxy, args, run_dir, rep, key, logs, workdir):
    ex.prepare(workdir)
    env = agent_env(agent, args, fetch_key(args.api_key_cmd))
    tenv = test_env(args)
    work = work_path(ex.name, rep, getattr(args, "repeat", 1))
    row = {"task": ex.name, "lang": ex.lang, "rep": rep, "work": work, "attempts": [],
           "pass@1": False, "pass@2": False}
    prompt = ex.prompt()
    for attempt in range(1, args.tries + 1):
        t0 = time.time()
        log_prefix = os.path.join(logs, f"{key.replace('/', '-')}.{attempt}")
        stats = run_measured(agent.command(workdir, key, prompt, attempt), workdir, env, args.timeout, log_prefix)
        if STOP.is_set():
            raise Interrupted(key)
        with open(log_prefix + ".out", errors="replace") as f:
            stdout = f.read()
        agent.finished(key, stdout)
        reported = agent.usage(stdout)
        if proxy:
            time.sleep(0.3)
            stats.update(tally(proxy.calls(t0, time.time())))
            stats["tokens_from"] = "proxy"
            if reported:
                stats["agent_usage"] = reported
        else:
            stats.update(reported or UNKNOWN_USAGE)
            stats["tokens_from"] = "agent" if reported else None
        ok, out, test_s, scored = ex.test(workdir, tenv)
        with open(log_prefix + ".test", "w") as f:
            f.write(out)
        stats.update({"tests_pass": ok, "test_s": round(test_s, 2), **scored})
        row["attempts"].append(stats)
        if ok:
            for k in range(attempt, args.tries + 1):
                row[f"pass@{k}"] = True
            break
        prompt = ex.retry_prompt(out)
    ex.keep(workdir, os.path.join(run_dir, work))
    return finish_row(row)


def finish_row(row):
    attempts = row["attempts"]
    for key in ("wall_s", "cpu_s", "test_s"):
        row[key] = round(sum(a[key] for a in attempts), 2)
    for key in ("requests", "prompt_tokens", "completion_tokens", "cached_tokens"):
        vals = [a.get(key) for a in attempts]
        row[key] = None if any(v is None for v in vals) else round(sum(vals), 2)
    row["peak_rss_mb"] = max(a["peak_rss_mb"] for a in attempts)
    row["timed_out"] = any(a["timed_out"] for a in attempts)
    row["partial@1"] = attempts[0]["partial"]
    for key in ("tests_passed", "tests_total", "partial"):
        row[key] = attempts[-1][key]
    return row


def rescore_task(row, args, run_dir):
    """Score a task's kept solution against the original tests in a fresh exercise dir."""
    ex = Exercise(args.repo, row["task"])
    workdir = tempfile.mkdtemp(prefix="ot-rescore-")
    try:
        ex.prepare(workdir)
        found = ex.restore(os.path.join(run_dir, row.get("work") or os.path.join("work", ex.name)), workdir)
        ok, out, test_s, scored = ex.test(workdir, test_env(args))
    finally:
        shutil.rmtree(workdir, ignore_errors=True)
    return {**row, **scored, "rescore_pass": ok, "rescore_files": found, "rescore_test_s": round(test_s, 2)}


def cmd_rescore(args):
    run_dir = os.path.abspath(args.run)
    rows = report.read_rows(os.path.join(run_dir, "results.jsonl"))
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        scored = list(pool.map(lambda r: rescore_task(r, args, run_dir), rows))
    with open(os.path.join(run_dir, "rescored.jsonl"), "w") as f:
        for r in scored:
            f.write(json.dumps(r) + "\n")
    for r in sorted(scored, key=report.order):
        print(f"{task_label(r):32} {r['tests_passed']:3}/{r['tests_total']:<3} partial={r['partial']:.3f} "
              f"pass={r['rescore_pass']!s:5} files={r['rescore_files']}")
    text = summary_text(run_dir, scored)
    with open(os.path.join(run_dir, "summary.rescored.txt"), "w") as f:
        f.write(text)
    print(text)


def summary_text(run_dir, rows):
    meta = os.path.join(run_dir, "meta.json")
    head = ""
    if os.path.exists(meta):
        with open(meta) as f:
            head = json.dumps(json.load(f)) + "\n\n"
    return f"{head}{report.summary(rows)}\n"


def task_label(row):
    return row["task"] if row.get("rep") is None else f"{row['task']} r{row['rep']}"


def run_label(args):
    """The ablation a run is named for: --label, or the ot config file's name.

    It ends up in thumbs session ids, which take letters, digits, '-', '_'
    and '.', so "+guards" (a lever added to pi-equiv) becomes "plus-guards".
    """
    label = args.label
    if label is None and args.agent == "ot" and args.thumbs_config:
        label = os.path.splitext(os.path.basename(args.thumbs_config))[0]
    label = (label or "").replace("+", "plus-")
    return re.sub(r"[^A-Za-z0-9._-]+", "-", label).strip("-")


def make_agent(args, run_dir, base_url, slot):
    cls = AGENTS[args.agent]
    # Without --jobs the call stays the three-argument one wrappers like claude_polyglot.py patch.
    return cls(args, run_dir, base_url) if slot is None else cls(args, run_dir, base_url, slot=slot)


def make_slots(args, run_dir, started):
    """One (proxy, agent) per task that can run at once.

    Each slot has its own proxy because a task's tokens are the proxy's
    calls during its turns, and with tasks overlapping only a proxy of its
    own keeps a neighbour's calls out.  Without a proxy nothing is shared
    by time, so one agent serves every slot.  `started` collects proxies
    as they come up, so the caller can stop them if a later one fails.
    """
    if args.no_proxy:
        agent = make_agent(args, run_dir, api_base(args.upstream), None)
        return [(None, agent)] * args.jobs
    slots = []
    for n in range(1, args.jobs + 1):
        one = args.jobs == 1
        proxy = Proxy(args.upstream, os.path.join(run_dir, "proxy.jsonl" if one else f"proxy-{n}.jsonl"),
                      cache=os.path.expanduser(args.cache) if args.cache else None)
        started.append(proxy)
        slots.append((proxy, make_agent(args, run_dir, proxy.base_url, None if one else n)))
    return slots


def run_all(exercises, slots, args, run_dir):
    """Run every (rep, task), args.jobs at once, and append each row as it finishes.

    Only this thread writes results.jsonl and prints, so lines never
    interleave; rows land in finishing order, and summaries sort them.
    """
    free = queue.Queue()
    for slot in slots:
        free.put(slot)

    def work(ex, rep):
        proxy, agent = free.get()
        try:
            return run_task(ex, agent, proxy, args, run_dir, rep)
        finally:
            free.put((proxy, agent))

    rows = []
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs)
    try:
        futures = [pool.submit(work, ex, rep) for rep in range(1, args.repeat + 1) for ex in exercises]
        for fut in concurrent.futures.as_completed(futures):
            row = fut.result()
            rows.append(row)
            with open(os.path.join(run_dir, "results.jsonl"), "a") as f:
                f.write(json.dumps(row) + "\n")
            name = task_label(row) if args.repeat > 1 else row["task"]
            print(f"{name:32} pass@1={row['pass@1']!s:5} pass@2={row['pass@2']!s:5} "
                  f"{row['tests_passed']:3}/{row['tests_total']:<3} {row['wall_s']:7.1f}s "
                  f"{report.fmt(row['requests']):>3} req {report.fmt(row['prompt_tokens']):>7} in "
                  f"{report.fmt(row['completion_tokens']):>6} out", flush=True)
    except BaseException:
        STOP.set()
        pool.shutdown(wait=True, cancel_futures=True)
        raise
    pool.shutdown()
    return rows


def cmd_run(args):
    STOP.clear()
    if args.jobs < 1 or args.repeat < 1:
        raise SystemExit("--jobs and --repeat take a number from 1 up")
    if args.pi_provider:
        args.no_proxy = True
    if args.thumbs_config:
        # The agent runs in the exercise dir, so a relative path would miss.
        args.thumbs_config = os.path.abspath(os.path.expanduser(args.thumbs_config))
    if not args.no_proxy:
        args.upstream = server_root(args.upstream)
    args.subset = os.path.abspath(os.path.expanduser(args.subset))
    names = load_subset(args.subset)
    if args.only:
        names = [n for n in names if n in args.only]
    # A task listed twice would share session ids, logs and kept files with itself.
    names = list(dict.fromkeys(names))
    if not names:
        raise SystemExit(f"no tasks to run from {args.subset}")
    # Read up front, so a misspelled task fails before the run dir and the proxies exist.
    exercises = []
    for name in names:
        try:
            exercises.append(Exercise(args.repo, name))
        except (OSError, ValueError, KeyError) as e:
            raise SystemExit(f"{name} from {args.subset} isn't an exercise in {args.repo}: {e}")
    stamp = time.strftime("%Y%m%d-%H%M%S")
    label = run_label(args)
    run_dir = os.path.join(args.runs, "-".join(p for p in (args.agent, label, stamp) if p))
    os.makedirs(run_dir)
    if args.agent == "ot" and args.thumbs_config:
        shutil.copy(args.thumbs_config, os.path.join(run_dir, "thumbs-config.toml"))
    proxies = []
    rows = []
    try:
        slots = make_slots(args, run_dir, proxies)
        agent = slots[0][1]
        commit = subprocess.run(["git", "-C", args.repo, "rev-parse", "HEAD"],
                                capture_output=True, text=True).stdout.strip()
        meta = {"agent": args.agent, "version": agent.version(), "model": args.pi_model or args.model,
                "upstream": args.upstream, "kind": args.kind, "proxy": not args.no_proxy,
                "pi_provider": args.pi_provider, "api_key_cmd": bool(args.api_key_cmd),
                "subset": os.path.basename(args.subset), "subset_path": args.subset, "tasks": len(names),
                "polyglot_commit": commit, "timeout_s": args.timeout, "tries": args.tries, "label": label,
                "jobs": args.jobs, "repeat": args.repeat, "cache": args.cache,
                "command": " ".join(redact_argv(sys.argv)), "started": stamp}
        if args.agent == "ot":
            meta.update({"thumbs_bin": agent.bin, "thumbs_config": args.thumbs_config,
                         "continues": agent.can_continue(), "ot_verify": args.ot_verify})
        with open(os.path.join(run_dir, "meta.json"), "w") as f:
            json.dump(meta, f, indent=2)
        print(f"run dir {run_dir}", flush=True)
        rows = run_all(exercises, slots, args, run_dir)
    finally:
        for proxy in proxies:
            proxy.stop()
    if rows:
        text = summary_text(run_dir, rows)
        with open(os.path.join(run_dir, "summary.txt"), "w") as f:
            f.write(text)
        print(text)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    repo = os.path.join(BENCH, "polyglot-benchmark")
    venv = os.path.join(BENCH, "venv")

    run = sub.add_parser("run", help="run an agent on the subset")
    run.add_argument("--agent", choices=sorted(AGENTS), required=True)
    run.add_argument("--subset", "--tasks-file", dest="subset", default=os.path.join(HERE, "polyglot_subset.txt"),
                     help="file of task names, one per line, # comments allowed (e.g. bench/polyglot_screen.txt)")
    run.add_argument("--only", nargs="*", help="exercise names from the subset, e.g. python/bowling")
    run.add_argument("--repo", default=repo)
    run.add_argument("--runs", default=os.path.join(BENCH, "runs"))
    run.add_argument("--venv", default=venv)
    run.add_argument("--upstream", "--base-url", dest="upstream", default="http://127.0.0.1:8080",
                     help="model server root or its /v1 URL: the proxy's target, or the agent's with --no-proxy")
    run.add_argument("--kind", choices=["openai", "anthropic", "anthropic-bearer"], default="openai",
                     help="the upstream API")
    run.add_argument("--api-key-cmd", help="shell command that prints the API key; the key is never logged")
    # A screen at temperature 0 replays the calls an earlier config already made, so
    # a change only pays for the steps where it changes what the model sees.
    run.add_argument("--cache", help="response cache dir for the proxy (temperature 0 only)")
    run.add_argument("--no-proxy", action="store_true",
                     help="the agent talks to --upstream directly; tokens come from its own report")
    run.add_argument("--model", default="gemma-4-e4b")
    run.add_argument("--context", type=int, default=32768, help="context window to tell the agent about")
    run.add_argument("--timeout", type=float, default=300, help="wall-clock seconds per agent turn")
    run.add_argument("--tries", type=int, default=2)
    run.add_argument("--jobs", type=int, default=1, help="tasks at once, each with its own proxy")
    run.add_argument("--repeat", type=int, default=1, help="run the whole task set this many times into one run dir")
    run.add_argument("--pi-bin", default=os.environ.get("PI_BIN", "pi"))
    run.add_argument("--pi-provider", help="a provider built into Pi (implies --no-proxy)")
    run.add_argument("--pi-model", help="Pi's model id for --pi-provider (default --model)")
    run.add_argument("--thumbs-bin", help="default: the newest target/*/release/thumbs in this repo")
    run.add_argument("--thumbs-config", help="config file for thumbs run (an experiment or ablation, rule 16)")
    run.add_argument("--ot-verify", action="store_true",
                     help="have thumbs run --verify score each change as the bench will, for [verify] in the config")
    run.add_argument("--label", help="names the run dir <agent>-<label>-<timestamp> "
                     "(default for ot: the --thumbs-config file's name)")

    rescore = sub.add_parser("rescore", help="recompute partial credit for a run from its kept solutions")
    rescore.add_argument("run", help="run dir holding results.jsonl and work/")
    rescore.add_argument("--repo", default=repo)
    rescore.add_argument("--venv", default=venv)
    rescore.add_argument("--jobs", type=int, default=4)

    verify = sub.add_parser("verify", help="score the work in the current directory, for thumbs run --verify")
    verify.add_argument("task", help="e.g. python/bowling")
    verify.add_argument("--repo", default=repo)

    sub.add_parser("subset", help="print the subset pick").add_argument("--repo", default=repo)
    sub.add_parser("summary", help="summarize a run dir or results.jsonl").add_argument("results")
    compare = sub.add_parser("compare", help="side-by-side table for two runs")
    compare.add_argument("a", help="run dir or results.jsonl")
    compare.add_argument("b", help="run dir or results.jsonl")

    args = ap.parse_args()
    if args.cmd == "run":
        cmd_run(args)
    elif args.cmd == "rescore":
        cmd_rescore(args)
    elif args.cmd == "verify":
        cmd_verify(args)
    elif args.cmd == "subset":
        print("\n".join(make_subset(args.repo)))
    elif args.cmd == "compare":
        print(report.compare(report.read_rows(args.a), report.read_rows(args.b),
                             report.label(args.a), report.label(args.b)))
    else:
        print(report.summary(report.read_rows(args.results)))


if __name__ == "__main__":
    main()
