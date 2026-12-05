"""Score a `thumbs replay run`: run each exercise's tests on the files every
sampled call left, and compare designs.

Usage:
    python3 bench/replay_score.py OUT
    python3 bench/replay_score.py OUT --first-change-only --jobs 6
    python3 bench/replay_score.py OUT --json

OUT is the replay's --out directory.  Each row of OUT/results.jsonl names
the files after the call (`dir`), before it (`base`) and the exercise it
came from (`stub`).  Tests run the way bench/run_polyglot.py runs them, by
its Exercise.test: the test files are put back from the exercise, pytest
comes from --venv, Rust runs cargo test --no-fail-fast for partial credit.

Two reference rows sit beside the designs: `recorded` is the call the
original session made, applied again with the tool it used, and `before` is
the files at the point with no call at all.  A design's `gain` is its mean
partial credit minus `before`'s at the same points, so a call that breaks a
file scores below zero.

Scores are cached in OUT/scores.jsonl by a hash of each dir's files, so a
second run only tests what changed.
"""

import argparse
import concurrent.futures
import hashlib
import json
import os
import statistics
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import run_polyglot  # noqa: E402

# Left out of a dir's hash: test runs leave these behind.
SKIP = {"target", "__pycache__", ".pytest_cache", ".meta", ".git"}


def read_rows(out):
    """The rows, with dirs found under OUT, so a replay that was moved still scores."""
    with open(os.path.join(out, "results.jsonl")) as f:
        rows = [json.loads(line) for line in f if line.strip()]
    for r in rows:
        for key in ("dir", "base"):
            r[key] = os.path.join(out, r["point"], os.path.basename(r[key]))
    return rows


def exercise(stub):
    """The Polyglot exercise a stub dir is, or None when it isn't one."""
    slug = os.path.basename(stub)
    practice = os.path.dirname(stub)
    lang_dir = os.path.dirname(os.path.dirname(practice))
    if os.path.basename(practice) != "practice" or not os.path.exists(os.path.join(stub, ".meta", "config.json")):
        return None
    repo, lang = os.path.dirname(lang_dir), os.path.basename(lang_dir)
    return run_polyglot.Exercise(repo, f"{lang}/{slug}")


def files_hash(path):
    h = hashlib.sha256()
    for root, dirs, files in os.walk(path):
        dirs[:] = sorted(d for d in dirs if d not in SKIP)
        for name in sorted(f for f in files if f != "Cargo.lock"):
            p = os.path.join(root, name)
            h.update(os.path.relpath(p, path).encode() + b"\0")
            with open(p, "rb") as f:
                h.update(f.read())
    return h.hexdigest()


def test_env(venv, cargo_target):
    env = {**os.environ, "CARGO_TERM_COLOR": "never", "CARGO_TARGET_DIR": cargo_target}
    env["PATH"] = os.path.join(venv, "bin") + os.pathsep + env["PATH"]
    env.pop(run_polyglot.KEY_ENV, None)
    return env


def score_dir(path, stub, out, venv, timeout):
    """{tests_passed, tests_total, partial} for the files in path."""
    ex = exercise(stub)
    if ex is None:
        return {"tests_passed": 0, "tests_total": 0, "partial": None, "error": f"not a Polyglot exercise: {stub}"}
    # One target dir per exercise: samples differ in a file or two, so the
    # dependencies build once, and cargo's lock keeps concurrent runs apart.
    target = os.path.join(out, ".cargo-target", ex.name.replace("/", "-"))
    _, _, secs, result = ex.test(path, test_env(venv, target), timeout=timeout)
    return {**result, "test_s": round(secs, 2)}


def load_cache(out):
    cache = {}
    path = os.path.join(out, "scores.jsonl")
    if os.path.exists(path):
        with open(path) as f:
            for line in f:
                if line.strip():
                    s = json.loads(line)
                    cache[(s["dir"], s["hash"])] = s
    return cache


def score_all(rows, out, venv, jobs, timeout, rescore=False):
    """Scores for every dir the rows name, by dir: after each call, and each point's base."""
    wanted = {}
    for r in rows:
        wanted[r["dir"]] = r["stub"]
        wanted[r["base"]] = r["stub"]
    cache = {} if rescore else load_cache(out)
    scores, todo = {}, []
    for d, stub in wanted.items():
        if not os.path.isdir(d):
            continue
        key = (d, files_hash(d))
        if key in cache:
            scores[d] = cache[key]
        else:
            todo.append((d, stub, key[1]))
    if todo:
        print(f"testing {len(todo)} dirs ({len(scores)} cached)", file=sys.stderr)
    with open(os.path.join(out, "scores.jsonl"), "a") as log, \
            concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        futures = {pool.submit(score_dir, d, stub, out, venv, timeout): (d, h) for d, stub, h in todo}
        for fut in concurrent.futures.as_completed(futures):
            d, h = futures[fut]
            s = {"dir": d, "hash": h, **fut.result()}
            scores[d] = s
            log.write(json.dumps(s) + "\n")
            log.flush()
    return scores


def mean(values):
    values = [v for v in values if v is not None]
    return statistics.mean(values) if values else None


def summarize(rows, scores):
    """One dict per design, the reference rows first, then designs by name."""
    def partial(d):
        return (scores.get(d) or {}).get("partial")

    groups = {}
    before = {}
    for r in rows:
        groups.setdefault(r["design"], []).append(r)
        before.setdefault(r["point"], partial(r["base"]))
    groups["before"] = [
        {"point": p, "dir": next(r["base"] for r in rows if r["point"] == p), "args_valid": None,
         "applied": None, "tokens_out": None}
        for p in before
    ]
    order = ["before", "recorded"] + sorted(k for k in groups if k not in ("before", "recorded"))
    table = []
    for name in order:
        rs = groups.get(name)
        if not rs:
            continue
        after = [partial(r["dir"]) for r in rs]
        gains = [a - before[r["point"]] for a, r in zip(after, rs)
                 if a is not None and before.get(r["point"]) is not None]
        rate = lambda key: mean([float(r[key]) for r in rs if r.get(key) is not None])  # noqa: E731
        table.append({
            "design": name,
            "samples": len(rs),
            "points": len({r["point"] for r in rs}),
            "valid": rate("args_valid"),
            "applied": rate("applied"),
            "partial": mean(after),
            "gain": mean(gains),
            "passed": sum(1 for a in after if a == 1.0),
            "tokens_out": mean([r.get("tokens_out") for r in rs]),
        })
    return table


def fmt(v, digits=2):
    return "-" if v is None else f"{v:.{digits}f}"


def render(table):
    head = f"{'design':<20} {'samples':>7} {'points':>6} {'valid':>6} {'applied':>7} {'partial':>7} {'gain':>6} {'passed':>6} {'out tok':>8}"
    lines = [head]
    for t in table:
        lines.append(
            f"{t['design']:<20} {t['samples']:>7} {t['points']:>6} {fmt(t['valid']):>6} {fmt(t['applied']):>7} "
            f"{fmt(t['partial']):>7} {fmt(t['gain']):>6} {t['passed']:>6} {fmt(t['tokens_out'], 0):>8}"
        )
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out", help="the replay's --out dir")
    ap.add_argument("--venv", default=os.path.join(run_polyglot.BENCH, "venv"))
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--timeout", type=float, default=120, help="seconds per test run")
    ap.add_argument("--first-change-only", action="store_true", help="only points with no earlier change")
    ap.add_argument("--pure-only", action="store_true", help="leave out points after a command that may have changed files")
    ap.add_argument("--rescore", action="store_true", help="ignore cached scores")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()
    out = os.path.abspath(os.path.expanduser(args.out))
    rows = read_rows(out)
    if args.first_change_only:
        rows = [r for r in rows if r.get("first_change")]
    if args.pure_only:
        rows = [r for r in rows if not r.get("impure")]
    if not rows:
        sys.exit("no rows to score")
    scores = score_all(rows, out, args.venv, args.jobs, args.timeout, args.rescore)
    table = summarize(rows, scores)
    print(json.dumps(table, indent=2) if args.json else render(table))


if __name__ == "__main__":
    main()
