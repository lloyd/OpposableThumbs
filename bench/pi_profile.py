"""Pull Pi's system prompt and tool text out of a Pi session, for ablations.

Usage:
    python3 bench/pi_profile.py [SESSION.jsonl | RUN_DIR] [--out DIR]

Writes, outside the tree (Pi's text isn't ours to commit):
    DIR/system.txt   Pi's system prompt, with the session's cwd as {cwd}
    DIR/tools.json   {"read": {"description": ..., "input_schema": ...}, ...},
                     in the order Pi sends them

A thumbs config points at them with system_prompt_file and tool_text_file,
and tool_order puts the tools in Pi's order (printed at the end).  DIR
defaults to ~/dev/ot-bench/pi-profile, and the session to the first one in
the newest ~/dev/ot-bench/runs/pi-*/pi-sessions.

Pi keeps its prompt as named sections on system messages: the first carries
every section and tool, and later ones patch sections by name (null drops
one) and add or remove tools.  This replays the system messages before the
first reply, the state Pi's first request was built from, and joins
non-empty content then the sections in order with a blank line between,
which is what getSystemMessageText does in Pi 1.8.0
(`parts.filter((part) => part.length > 0).join("\\n\\n")`).  For an
openai-completions provider Pi sends that string as one system message and
each tool's parameters untouched (no strict mode on a custom provider).
"""

import argparse
import glob
import hashlib
import json
import os
import sys

BENCH = os.path.expanduser("~/dev/ot-bench")
DEFAULT_OUT = os.path.join(BENCH, "pi-profile")


def newest_session():
    runs = sorted(glob.glob(os.path.join(BENCH, "runs", "pi-*", "pi-sessions")), key=os.path.getmtime)
    for run in reversed(runs):
        found = sorted(glob.glob(os.path.join(run, "*", "*.jsonl")))
        if found:
            return found[0]
    raise SystemExit(f"no Pi session under {BENCH}/runs/pi-*/pi-sessions; pass one")


def find_session(path):
    if path is None:
        return newest_session()
    path = os.path.expanduser(path)
    if os.path.isdir(path):
        found = sorted(glob.glob(os.path.join(path, "**", "*.jsonl"), recursive=True))
        found = [f for f in found if not os.path.basename(f).startswith(("results", "proxy"))]
        if not found:
            raise SystemExit(f"no .jsonl session under {path}")
        return found[0]
    return path


def content_text(content):
    """Pi's contentText: a string, or text blocks joined by newlines."""
    if isinstance(content, str):
        return content
    return "\n".join(b.get("text", "") for b in content or [] if b.get("type") == "text")


def extract(lines):
    """Returns (prompt, tools, cwd) from a Pi session's parsed lines."""
    cwd = None
    content, sections, tools = [], {}, {}
    for entry in lines:
        if entry.get("type") == "session":
            cwd = entry.get("cwd")
        if entry.get("type") != "message":
            continue
        msg = entry.get("message", {})
        if msg.get("role") == "assistant":
            break
        if msg.get("role") != "system":
            continue
        text = content_text(msg.get("content"))
        if text:
            content.append(text)
        for name, value in (msg.get("sections") or {}).items():
            if value is None:
                sections.pop(name, None)
            else:
                sections[name] = value
        for t in msg.get("toolsRemoved") or []:
            tools.pop(t["name"], None)
        for t in msg.get("toolsAdded") or []:
            tools.pop(t["name"], None)
            tools[t["name"]] = t
    if not sections and not content:
        raise SystemExit("the session has no system message before the first reply")
    parts = ["\n".join(content)] + list(sections.values())
    prompt = "\n\n".join(p for p in parts if p)
    return prompt, list(tools.values()), cwd


def template(prompt, cwd):
    """The prompt with the session's cwd as {cwd}, the placeholder thumbs fills."""
    for placeholder in ("{cwd}", "{date}"):
        if placeholder in prompt:
            print(f"warning: Pi's prompt already holds {placeholder}, which thumbs will fill in", file=sys.stderr)
    if not cwd or cwd not in prompt:
        print("warning: the session's cwd isn't in the prompt, so it has no {cwd}", file=sys.stderr)
        return prompt
    return prompt.replace(cwd, "{cwd}")


def tool_text(tools):
    return {t["name"]: {"description": t.get("description", ""), "input_schema": t.get("parameters", {})}
            for t in tools}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("session", nargs="?", help="a Pi session .jsonl, or a dir holding one (a pi run dir)")
    ap.add_argument("--out", default=DEFAULT_OUT, help="where system.txt and tools.json go")
    args = ap.parse_args()
    path = find_session(args.session)
    with open(path) as f:
        lines = [json.loads(line) for line in f if line.strip()]
    prompt, tools, cwd = extract(lines)
    system = template(prompt, cwd)
    text = tool_text(tools)
    out = os.path.expanduser(args.out)
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, "system.txt"), "w") as f:
        f.write(system)
    with open(os.path.join(out, "tools.json"), "w") as f:
        json.dump(text, f, indent=2)
        f.write("\n")
    digest = hashlib.sha256(system.encode()).hexdigest()[:12]
    print(f"from {path}")
    print(f"{out}/system.txt: {len(system)} chars, sha256 {digest}")
    print(f"{out}/tools.json: {', '.join(text)}")
    print(f"tool_order = {json.dumps(list(text))}")


if __name__ == "__main__":
    main()
