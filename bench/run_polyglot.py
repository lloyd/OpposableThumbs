"""Run an agent on a fixed Aider Polyglot subset and record what it cost.

Usage:
    python3 bench/run_polyglot.py run --agent pi --pi-bin <path to pi>
    python3 bench/run_polyglot.py run --agent ot --only python/bowling
    python3 bench/run_polyglot.py subset > bench/polyglot_subset.txt
    python3 bench/run_polyglot.py summary ~/dev/ot-bench/runs/pi-<ts>/results.jsonl

Setup, outside the tree (rule 19):
    git clone https://github.com/Aider-AI/polyglot-benchmark ~/dev/ot-bench/polyglot-benchmark
    git -C ~/dev/ot-bench/polyglot-benchmark checkout <commit in polyglot_subset.txt>
    python3 -m venv ~/dev/ot-bench/venv && ~/dev/ot-bench/venv/bin/pip install pytest

Each exercise is copied, without its .meta (which holds the reference
solution), into a fresh temp dir.  The agent gets Aider's prompt shape: the
exercise's .docs, then which files to change and which hold the tests.  The
tests are restored from the original and run.  If they fail, the agent gets
one more turn with the test output (Aider's two attempts).

Every model call goes through bench/proxy.py, started here on a free port,
so tokens and request times are measured the same way for every agent.
Agent CPU time and peak RSS come from wait4() on the agent process, which
counts every descendant it waited for (the same numbers /usr/bin/time -l
prints), so tests the agent runs itself are in its CPU time.

Results go to ~/dev/ot-bench/runs/<agent>-<timestamp>/: results.jsonl (one
line per exercise), summary.txt, proxy.jsonl, and per-attempt agent and
test logs.

Agents:
    pi  Pi with its four tools, a models.json pointing at the proxy, and
        --continue for the retry turn.  Point --pi-bin at the pi binary
        itself, past any wrapper that adds a sandbox, extensions or prompt
        text, so the run measures stock Pi.
    ot  thumbs run --cwd <dir> --json --base-url <proxy>/v1 --model <model>.
        The retry is a fresh run whose prompt carries the first prompt and
        the test output, until thumbs can continue a session.
"""

import argparse
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH = os.path.expanduser("~/dev/ot-bench")
LANGS = {"python": 15, "rust": 10}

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
        for t in self.tests:
            shutil.copy(os.path.join(self.src, t), os.path.join(workdir, t))
        started = time.monotonic()
        try:
            r = subprocess.run(
                TEST_CMDS[self.lang], cwd=workdir, env=env, timeout=timeout,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                text=True, errors="replace",
            )
            ok, out = r.returncode == 0, r.stdout
        except subprocess.TimeoutExpired as e:
            ok, out = False, (e.stdout or b"").decode(errors="replace") + f"\ntests timed out after {timeout}s"
        return ok, clip(out.replace(workdir + "/", "").replace(workdir, ".")), time.monotonic() - started


def clip(text, head=120, tail=30):
    """Keep the first errors and the summary; a full cargo log can fill a small model's context."""
    lines = text.splitlines()
    if len(lines) <= head + tail:
        return text
    return "\n".join(lines[:head] + [f"... {len(lines) - head - tail} lines cut ..."] + lines[-tail:])


class Proxy:
    def __init__(self, upstream, log):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.log = log
        self.proc = subprocess.Popen(
            [sys.executable, "-I", os.path.join(HERE, "proxy.py"),
             "--listen", f"127.0.0.1:{self.port}", "--upstream", upstream, "--log", log],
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
            if time.monotonic() - started > timeout:
                timed_out = True
                os.killpg(proc.pid, signal.SIGKILL)
                pid, status, usage = os.wait4(proc.pid, 0)
                break
            time.sleep(0.1)
        proc.returncode = os.waitstatus_to_exitcode(status)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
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

    def __init__(self, args, run_dir, base_url):
        self.bin = args.pi_bin
        self.model = args.model
        self.agent_dir = os.path.join(run_dir, "pi-agent")
        self.sessions = os.path.join(run_dir, "pi-sessions")
        os.makedirs(self.agent_dir, exist_ok=True)
        models = {"providers": {"otbench": {
            "baseUrl": base_url, "api": "openai-completions", "apiKey": "local",
            "models": [{"id": args.model, "contextWindow": args.context, "maxTokens": 8192}],
        }}}
        with open(os.path.join(self.agent_dir, "models.json"), "w") as f:
            json.dump(models, f, indent=2)

    def version(self):
        r = subprocess.run([self.bin, "--version"], capture_output=True, text=True, env=self.env())
        return r.stdout.strip()

    def env(self):
        return {**os.environ, "PI_OFFLINE": "1"}

    def command(self, workdir, task, prompt, attempt):
        argv = [
            self.bin, "--agent-dir", self.agent_dir,
            "--session-dir", os.path.join(self.sessions, task.replace("/", "-")),
            "--provider", "otbench", "--model", self.model,
            "--tools", "read,bash,edit,write",
            "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-context-files", "--no-mcp",
            "-p",
        ]
        if attempt > 1:
            argv.append("--continue")
        return argv + ["--", prompt]


class OtAgent:
    name = "ot"

    def __init__(self, args, run_dir, base_url):
        self.bin = args.thumbs_bin
        self.model = args.model
        self.base_url = base_url
        self.first = {}

    def version(self):
        try:
            r = subprocess.run([self.bin, "--version"], capture_output=True, text=True)
            return r.stdout.strip()
        except OSError:
            return "unknown"

    def env(self):
        return dict(os.environ)

    def command(self, workdir, task, prompt, attempt):
        if attempt == 1:
            self.first[task] = prompt
        else:
            prompt = self.first[task] + "\n" + prompt
        return [self.bin, "run", "--cwd", workdir, "--json",
                "--base-url", self.base_url, "--model", self.model, prompt]


AGENTS = {"pi": PiAgent, "ot": OtAgent}


def run_task(ex, agent, proxy, args, run_dir):
    logs = os.path.join(run_dir, "logs")
    os.makedirs(logs, exist_ok=True)
    workdir = tempfile.mkdtemp(prefix="ot-polyglot-")
    ex.prepare(workdir)
    venv_bin = os.path.join(args.venv, "bin")
    env = {**agent.env(), "PATH": venv_bin + os.pathsep + os.environ["PATH"], "CARGO_TERM_COLOR": "never"}
    row = {"task": ex.name, "lang": ex.lang, "attempts": [], "pass@1": False, "pass@2": False}
    prompt = ex.prompt()
    for attempt in range(1, args.tries + 1):
        t0 = time.time()
        log_prefix = os.path.join(logs, f"{ex.name.replace('/', '-')}.{attempt}")
        stats = run_measured(agent.command(workdir, ex.name, prompt, attempt), workdir, env, args.timeout, log_prefix)
        time.sleep(0.3)
        stats.update(tally(proxy.calls(t0, time.time())))
        ok, out, test_s = ex.test(workdir, env)
        with open(log_prefix + ".test", "w") as f:
            f.write(out)
        stats.update({"tests_pass": ok, "test_s": round(test_s, 2)})
        row["attempts"].append(stats)
        if ok:
            for k in range(attempt, args.tries + 1):
                row[f"pass@{k}"] = True
            break
        prompt = ex.retry_prompt(out)
    keep = os.path.join(run_dir, "work", ex.name)
    os.makedirs(keep, exist_ok=True)
    for f in ex.solution:
        if os.path.exists(os.path.join(workdir, f)):
            shutil.copy(os.path.join(workdir, f), os.path.join(keep, os.path.basename(f)))
    shutil.rmtree(workdir, ignore_errors=True)
    for key in ("wall_s", "cpu_s", "test_s", "requests", "prompt_tokens", "completion_tokens", "cached_tokens"):
        row[key] = round(sum(a[key] for a in row["attempts"]), 2)
    row["peak_rss_mb"] = max(a["peak_rss_mb"] for a in row["attempts"])
    row["timed_out"] = any(a["timed_out"] for a in row["attempts"])
    return row


def summary(rows):
    def med(key, rs):
        return statistics.median(r[key] for r in rs) if rs else 0

    def line(label, rs):
        n = len(rs)
        p1 = sum(r["pass@1"] for r in rs)
        p2 = sum(r["pass@2"] for r in rs)
        tokens = [r["prompt_tokens"] + r["completion_tokens"] for r in rs]
        return (f"| {label} | {n} | {p1} ({100 * p1 / n:.0f}%) | {p2} ({100 * p2 / n:.0f}%) "
                f"| {med('wall_s', rs):.0f} | {sum(r['wall_s'] for r in rs):.0f} "
                f"| {statistics.median(tokens):.0f} | {med('completion_tokens', rs):.0f} | {med('requests', rs):.0f} "
                f"| {med('cpu_s', rs):.1f} | {max(r['peak_rss_mb'] for r in rs):.0f} "
                f"| {sum(r['timed_out'] for r in rs)} |")

    out = [
        "| set | tasks | pass@1 | pass@2 | median s | total s | median tokens | median out tokens "
        "| median requests | median CPU s | peak RSS MB | timeouts |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for lang in sorted({r["lang"] for r in rows}):
        out.append(line(lang, [r for r in rows if r["lang"] == lang]))
    out.append(line("all", rows))
    return "\n".join(out)


def read_rows(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def cmd_run(args):
    names = load_subset(args.subset)
    if args.only:
        names = [n for n in names if n in args.only]
    stamp = time.strftime("%Y%m%d-%H%M%S")
    run_dir = os.path.join(args.runs, f"{args.agent}-{stamp}")
    os.makedirs(run_dir)
    proxy = Proxy(args.upstream, os.path.join(run_dir, "proxy.jsonl"))
    agent = AGENTS[args.agent](args, run_dir, proxy.base_url)
    commit = subprocess.run(["git", "-C", args.repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    meta = {"agent": args.agent, "version": agent.version(), "model": args.model, "upstream": args.upstream,
            "polyglot_commit": commit, "timeout_s": args.timeout, "tries": args.tries,
            "command": " ".join(sys.argv), "started": stamp}
    with open(os.path.join(run_dir, "meta.json"), "w") as f:
        json.dump(meta, f, indent=2)
    print(f"run dir {run_dir}", flush=True)
    rows = []
    try:
        for name in names:
            row = run_task(Exercise(args.repo, name), agent, proxy, args, run_dir)
            rows.append(row)
            with open(os.path.join(run_dir, "results.jsonl"), "a") as f:
                f.write(json.dumps(row) + "\n")
            print(f"{name:32} pass@1={row['pass@1']!s:5} pass@2={row['pass@2']!s:5} "
                  f"{row['wall_s']:7.1f}s {row['requests']:3} req {row['prompt_tokens']:7} in "
                  f"{row['completion_tokens']:6} out", flush=True)
    finally:
        proxy.stop()
    if rows:
        text = f"{json.dumps(meta)}\n\n{summary(rows)}\n"
        with open(os.path.join(run_dir, "summary.txt"), "w") as f:
            f.write(text)
        print(text)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    run = sub.add_parser("run", help="run an agent on the subset")
    run.add_argument("--agent", choices=sorted(AGENTS), required=True)
    run.add_argument("--subset", default=os.path.join(HERE, "polyglot_subset.txt"))
    run.add_argument("--only", nargs="*", help="exercise names from the subset, e.g. python/bowling")
    run.add_argument("--repo", default=os.path.join(BENCH, "polyglot-benchmark"))
    run.add_argument("--runs", default=os.path.join(BENCH, "runs"))
    run.add_argument("--venv", default=os.path.join(BENCH, "venv"))
    run.add_argument("--upstream", default="http://127.0.0.1:8080")
    run.add_argument("--model", default="gemma-4-e4b")
    run.add_argument("--context", type=int, default=32768, help="context window to tell the agent about")
    run.add_argument("--timeout", type=float, default=300, help="wall-clock seconds per agent turn")
    run.add_argument("--tries", type=int, default=2)
    run.add_argument("--pi-bin", default=os.environ.get("PI_BIN", "pi"))
    run.add_argument("--thumbs-bin", default="thumbs")
    sub.add_parser("subset", help="print the subset pick").add_argument(
        "--repo", default=os.path.join(BENCH, "polyglot-benchmark"))
    sub.add_parser("summary", help="summarize a results.jsonl").add_argument("results")
    args = ap.parse_args()
    if args.cmd == "run":
        cmd_run(args)
    elif args.cmd == "subset":
        print("\n".join(make_subset(args.repo)))
    else:
        print(summary(read_rows(args.results)))


if __name__ == "__main__":
    main()
