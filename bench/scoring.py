"""Parsers for test runs and agent output, so every number has one definition.

Partial credit is tests passed over tests in the exercise's own test files.
A run that doesn't compile, is cut off, or stops early (cargo stops at the
first failing test binary) still has a total: the tests counted in the
files.  Unit tests an agent adds to its solution don't count, since only
the exercise's tests are in the denominator.
"""

import json
import os
import re

PYTEST_COUNT = re.compile(r"(\d+) (passed|failed|errors?|skipped|xfailed|xpassed)\b")
PYTEST_PROGRESS = re.compile(r"^(?:\S+\.py\s+)?([.FEsxX]+)\s*(?:\[\s*\d+%\])?$")
CARGO_RESULT = re.compile(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored")
CARGO_RUNNING = re.compile(r"^\s*Running (\S+)")
CARGO_TEST_LINE = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\b")


def parse_pytest(output):
    """(passed, total) from pytest's output; total is 0 when it doesn't say."""
    lines = output.splitlines()
    for line in reversed(lines):
        text = line.strip("= ").strip()
        if not re.search(r"\bin [\d.]+s\b", text):
            continue
        counts = {}
        for n, kind in PYTEST_COUNT.findall(text):
            counts[kind.rstrip("s") if kind.startswith("error") else kind] = int(n)
        if not counts and "no tests ran" not in text:
            continue
        passed = counts.get("passed", 0)
        if "during collection" in output:
            return passed, 0
        return passed, sum(counts.values())
    # No summary: the run was cut off, so count the dots pytest printed so far.
    passed = 0
    for line in lines:
        m = PYTEST_PROGRESS.match(line.strip())
        if m and (".py" in line or "%]" in line):
            passed += m.group(1).count(".")
    return passed, 0


def parse_cargo(output):
    """(passed, total) over the tests/ binaries in cargo test's output."""
    section = None
    results = {}
    seen = {}
    for line in output.splitlines():
        m = CARGO_RUNNING.match(line)
        if m:
            section = m.group(1)
            continue
        if line.strip().startswith("Doc-tests"):
            section = None
            continue
        if not section or not section.startswith("tests/"):
            continue
        m = CARGO_RESULT.search(line)
        if m:
            results[section] = tuple(int(g) for g in m.groups())
            continue
        m = CARGO_TEST_LINE.match(line.strip())
        if m:
            ok, total = seen.get(section, (0, 0))
            seen[section] = (ok + (m.group(2) == "ok"), total + 1)
    passed = total = 0
    for sec in set(results) | set(seen):
        if sec in results:
            p, f, i = results[sec]
            passed, total = passed + p, total + p + f + i
        else:
            ok, n = seen[sec]
            passed, total = passed + ok, total + n
    return passed, total


def count_tests(lang, paths):
    """Tests defined in the given files: `def test_` for Python, `#[test]` for Rust."""
    n = 0
    for path in paths:
        if not os.path.exists(path):
            continue
        with open(path, errors="replace") as f:
            for line in f:
                s = line.strip()
                if lang == "python" and re.match(r"def test_\w*\s*\(", s):
                    n += 1
                elif lang == "rust" and s.startswith("#[test]"):
                    n += 1
    return n


def score(lang, output, test_files):
    """tests_passed, tests_total and partial for one test run."""
    passed, parsed_total = (parse_pytest if lang == "python" else parse_cargo)(output)
    total = max(parsed_total, count_tests(lang, test_files), passed)
    return {
        "tests_passed": passed,
        "tests_total": total,
        "partial": round(passed / total, 4) if total else 0.0,
    }


def json_lines(text):
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if isinstance(obj, dict):
            yield obj


def parse_pi_usage(text):
    """Token use from `pi --mode json` output, one assistant message_end per model call.

    Pi reports `input` without the cached part, so prompt tokens are
    input + cacheRead + cacheWrite, which is what the proxy counts.
    """
    usage = {"requests": 0, "prompt_tokens": 0, "completion_tokens": 0, "cached_tokens": 0, "max_prompt_tokens": 0}
    for event in json_lines(text):
        msg = event.get("message")
        if event.get("type") != "message_end" or not isinstance(msg, dict) or msg.get("role") != "assistant":
            continue
        u = msg.get("usage") or {}
        prompt = (u.get("input") or 0) + (u.get("cacheRead") or 0) + (u.get("cacheWrite") or 0)
        usage["requests"] += 1
        usage["prompt_tokens"] += prompt
        usage["completion_tokens"] += u.get("output") or 0
        usage["cached_tokens"] += u.get("cacheRead") or 0
        usage["max_prompt_tokens"] = max(usage["max_prompt_tokens"], prompt)
    return usage if usage["requests"] else None


def parse_ot_summary(text):
    """The last JSON object `thumbs run --json` printed that carries token counts, or None."""
    found = None
    for obj in json_lines(text):
        if "tokens_in" in obj or "tokens_out" in obj:
            found = obj
    if found is None:
        try:
            obj = json.loads(text)
        except ValueError:
            return None
        found = obj if isinstance(obj, dict) and "tokens_in" in obj else None
    return found


def ot_usage(summary):
    if not summary:
        return None
    requests = next((summary[k] for k in ("requests", "model_calls", "steps") if k in summary), None)
    return {
        "requests": requests,
        "prompt_tokens": summary.get("tokens_in"),
        "completion_tokens": summary.get("tokens_out"),
        "cached_tokens": summary.get("cached", summary.get("cached_tokens")),
    }


def ot_session(summary):
    if not summary:
        return None
    return summary.get("session") or summary.get("session_id")
