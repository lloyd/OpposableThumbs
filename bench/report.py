"""Summary and side-by-side tables for results.jsonl files.

Tokens can be unknown (None) when an agent talked to a remote API without
the proxy and didn't report usage itself, so every aggregate skips unknown
values and prints "?" when there are none.

A run with --repeat has one row per task per rep.  Tables then show each
task's mean over its reps, so a task counts once whatever K is, and
`summary` adds a table of each rep's totals, whose spread is the noise a
change has to beat.
"""

import json
import os
import statistics


def known(rows, key):
    return [r[key] for r in rows if r.get(key) is not None]


def med(values):
    return statistics.median(values) if values else None


def mean(values):
    return statistics.mean(values) if values else None


def tokens(row):
    if row.get("prompt_tokens") is None or row.get("completion_tokens") is None:
        return None
    return row["prompt_tokens"] + row["completion_tokens"]


def fmt(value, digits=0):
    if value is None:
        return "?"
    return f"{value:.{digits}f}"


def count(value):
    """A count that may be a mean over reps: whole numbers stay whole."""
    return str(int(value)) if float(value).is_integer() else f"{value:.1f}"


def passes(rows, key):
    """Passes, where a task averaged over reps counts the share of reps it passed."""
    n = len(rows)
    p = sum(float(r.get(key) or 0) for r in rows)
    return f"{count(p)} ({100 * p / n:.0f}%)" if n else "0"


def metrics(rows):
    """The numbers every table shows, as (label, formatted value) pairs."""
    toks = [t for t in (tokens(r) for r in rows) if t is not None]
    partial = known(rows, "partial")
    rss = known(rows, "peak_rss_mb")
    return [
        ("tasks", str(len(rows))),
        ("pass@1", passes(rows, "pass@1")),
        ("pass@2", passes(rows, "pass@2")),
        ("mean partial", fmt(mean(partial), 3)),
        ("median partial", fmt(med(partial), 3)),
        ("median wall s", fmt(med(known(rows, "wall_s")))),
        ("total wall s", fmt(sum(known(rows, "wall_s")))),
        ("total tokens", fmt(sum(toks)) if toks else "?"),
        ("median tokens/task", fmt(med(toks))),
        ("median out tokens", fmt(med(known(rows, "completion_tokens")))),
        ("median requests", fmt(med(known(rows, "requests")))),
        ("median CPU s", fmt(med(known(rows, "cpu_s")), 1)),
        ("peak RSS MB", fmt(max(rss) if rss else None)),
        ("timeouts", count(sum(float(r.get("timed_out") or 0) for r in rows))),
    ]


def order(row):
    return row.get("task", ""), row.get("rep") or 0


MEAN_KEYS = ("pass@1", "pass@2", "partial", "partial@1", "tests_passed", "tests_total", "wall_s", "cpu_s",
             "test_s", "requests", "prompt_tokens", "completion_tokens", "cached_tokens", "timed_out")


def collapse(rows):
    """One row per task, sorted by task: each number the mean over the task's reps.

    Rows already one per task come back as they are (sorted), so a run
    without --repeat reads exactly as it always has.
    """
    by_task = {}
    for r in sorted(rows, key=order):
        by_task.setdefault(r["task"], []).append(r)
    if all(len(rs) == 1 for rs in by_task.values()):
        return [rs[0] for rs in by_task.values()]
    out = []
    for task, rs in by_task.items():
        row = {"task": task, "lang": rs[0]["lang"], "reps": len(rs)}
        for key in MEAN_KEYS:
            vals = [float(r[key]) for r in rs if r.get(key) is not None]
            row[key] = mean(vals)
        rss = known(rs, "peak_rss_mb")
        row["peak_rss_mb"] = max(rss) if rss else None
        out.append(row)
    return out


def reps(rows):
    return sorted({r["rep"] for r in rows if r.get("rep") is not None})


def spread(values, digits=0):
    """Mean and sample standard deviation, as text."""
    if not values:
        return "?"
    sd = statistics.stdev(values) if len(values) > 1 else 0.0
    return f"{statistics.mean(values):.{digits}f} sd {sd:.{digits}f}"


def table(first, groups):
    labels = [label for label, _ in metrics(groups[0][1])]
    out = [f"| {first} | " + " | ".join(labels) + " |", "|---" * (len(labels) + 1) + "|"]
    for name, rs in groups:
        out.append(f"| {name} | " + " | ".join(v for _, v in metrics(rs)) + " |")
    return out


def summary(rows):
    """One row per language and one for all, as a Markdown table, then one row per rep when there are several."""
    tasks = collapse(rows)
    groups = [(lang, [r for r in tasks if r["lang"] == lang]) for lang in sorted({r["lang"] for r in tasks})]
    groups.append(("all", tasks))
    out = table("set", groups)
    ks = reps(rows)
    if len(ks) > 1:
        per_rep = [(f"rep {k}", [r for r in rows if r.get("rep") == k]) for k in ks]
        out += ["", f"{len(ks)} reps: the table above is each task's mean over them, and each rep's own is below.",
                ""] + table("rep", per_rep)
        partial = [mean(known(rs, "partial")) for _, rs in per_rep]
        out_tokens = [sum(known(rs, "completion_tokens")) for _, rs in per_rep]
        requests = [sum(known(rs, "requests")) for _, rs in per_rep]
        out += ["", f"across reps: mean partial {spread([p for p in partial if p is not None], 3)}, "
                f"total out tokens {spread(out_tokens)}, total requests {spread(requests)}"]
    return "\n".join(out)


def resolve(path):
    """A run dir means its rescored results when there are some, else results.jsonl."""
    if os.path.isdir(path):
        for name in ("rescored.jsonl", "results.jsonl"):
            if os.path.exists(os.path.join(path, name)):
                return os.path.join(path, name)
        raise FileNotFoundError(f"no results.jsonl in {path}")
    return path


def read_rows(path):
    with open(resolve(path)) as f:
        return [json.loads(line) for line in f if line.strip()]


def label(path):
    path = resolve(path)
    meta = os.path.join(os.path.dirname(path), "meta.json")
    run = os.path.basename(os.path.dirname(os.path.abspath(path)))
    if os.path.exists(meta):
        with open(meta) as f:
            m = json.load(f)
        name = " ".join(str(v) for v in (m.get("agent", "?"), m.get("label"), m.get("model")) if v)
        return f"{name} ({run})"
    return run


def compare(rows_a, rows_b, name_a="A", name_b="B"):
    """Side-by-side metrics over the tasks both runs have, then the per-task partial-credit diff."""
    a = {r["task"]: r for r in collapse(rows_a)}
    b = {r["task"]: r for r in collapse(rows_b)}
    common = sorted(set(a) & set(b))
    ca, cb = [a[t] for t in common], [b[t] for t in common]
    out = [f"| metric ({len(common)} common tasks) | {name_a} | {name_b} |", "|---|---|---|"]
    for (lab, va), (_, vb) in zip(metrics(ca), metrics(cb)):
        if lab != "tasks":
            out.append(f"| {lab} | {va} | {vb} |")
    out += ["", f"| task | {name_a} | {name_b} | diff |", "|---|---|---|---|"]
    for t in common:
        pa, pb = a[t].get("partial"), b[t].get("partial")
        diff = f"{pb - pa:+.3f}" if pa is not None and pb is not None else ""
        out.append(f"| {t} | {cell(a[t])} | {cell(b[t])} | {diff} |")
    for name, mine, other in ((name_a, a, b), (name_b, b, a)):
        only = sorted(set(mine) - set(other))
        if only:
            names = ", ".join(only) if len(only) <= 8 else f"{', '.join(only[:8])}, ..."
            out.append(f"\nOnly in {name}, so left out: {len(only)} tasks ({names})")
    return "\n".join(out)


def cell(row):
    if row is None:
        return "-"
    p = row.get("partial")
    if p is None:
        return "?"
    text = f"{p:.3f}"
    if row.get("reps"):
        # With --tries 1 only pass@1 is ever set, so a pass is whichever is higher.
        passed = max(row.get("pass@1") or 0, row.get("pass@2") or 0)
        return text + f" (mean of {row['reps']}, passed {count(round(passed * row['reps'], 6))})"
    if row.get("tests_total"):
        text += f" ({row['tests_passed']}/{row['tests_total']})"
    return text + (" pass" if row.get("pass@1") or row.get("pass@2") else "")
