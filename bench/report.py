"""Summary and side-by-side tables for results.jsonl files.

Tokens can be unknown (None) when an agent talked to a remote API without
the proxy and didn't report usage itself, so every aggregate skips unknown
values and prints "?" when there are none.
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


def passes(rows, key):
    n = len(rows)
    p = sum(bool(r.get(key)) for r in rows)
    return f"{p} ({100 * p / n:.0f}%)" if n else "0"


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
        ("timeouts", str(sum(bool(r.get("timed_out")) for r in rows))),
    ]


def summary(rows):
    """One row per language and one for all, as a Markdown table."""
    groups = [(lang, [r for r in rows if r["lang"] == lang]) for lang in sorted({r["lang"] for r in rows})]
    groups.append(("all", rows))
    labels = [label for label, _ in metrics(rows)]
    out = ["| set | " + " | ".join(labels) + " |", "|---" * (len(labels) + 1) + "|"]
    for name, rs in groups:
        out.append(f"| {name} | " + " | ".join(v for _, v in metrics(rs)) + " |")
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
    a = {r["task"]: r for r in rows_a}
    b = {r["task"]: r for r in rows_b}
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
    if row.get("tests_total"):
        text += f" ({row['tests_passed']}/{row['tests_total']})"
    return text + (" pass" if row.get("pass@1") or row.get("pass@2") else "")
