"""Runs one thumbs turn and prints its result as JSON.

Usage:

    PYTHONPATH=bench/python python3 -m opposablethumbs run --cwd DIR [options] "prompt"

Options:
    --thumbs-bin PATH     the thumbs binary (default: $THUMBS_BIN, the newest build under target/, `thumbs`)
    --config FILE         a TOML node config, passed to `thumbs node --config`
    --session-config JSON a SessionConfig object sent with `open`, e.g. '{"max_steps": 20}'
    --base-url URL        shorthand for the session config's model.base_url
    --model NAME          shorthand for the session config's model.model
    --tools NAME          the node's tool set (default "pi"; "" for the node's default)
    --timeout SECONDS     cancel the turn after this long (default 600)
    --transcript FILE     append every line the node sends to FILE
    --events              include the turn's events in the printed JSON

It prints one JSON object (session, text, steps, tokens_in, tokens_out,
cached, ms, reason, tool_calls) and exits 0 when the turn ended "done", 1
when it ended any other way, and 2 when the node couldn't run it.
"""

import argparse
import json
import sys

from . import ThumbsError, run


def main(argv=None):
    p = argparse.ArgumentParser(prog="python3 -m opposablethumbs", description="Drive a thumbs node.")
    sub = p.add_subparsers(dest="command", required=True)
    r = sub.add_parser("run", help="run one turn and print it as JSON")
    r.add_argument("prompt")
    r.add_argument("--cwd", required=True)
    r.add_argument("--thumbs-bin")
    r.add_argument("--config")
    r.add_argument("--session-config")
    r.add_argument("--base-url")
    r.add_argument("--model")
    r.add_argument("--tools", default="pi")
    r.add_argument("--timeout", type=float, default=600)
    r.add_argument("--transcript")
    r.add_argument("--events", action="store_true")
    a = p.parse_args(argv)

    session_config = json.loads(a.session_config) if a.session_config else {}
    model = {k: v for k, v in (("base_url", a.base_url), ("model", a.model)) if v}
    if model:
        session_config.setdefault("model", {}).update(model)
    try:
        turn = run(a.prompt, a.cwd, config=session_config or None, config_file=a.config,
                   tools=a.tools or None, thumbs_bin=a.thumbs_bin, timeout=a.timeout, transcript=a.transcript)
    except (ThumbsError, TimeoutError) as e:
        print(json.dumps({"error": str(e)}))
        return 2
    print(json.dumps(turn.to_dict(events=a.events)))
    return 0 if turn.reason == "done" else 1


if __name__ == "__main__":
    sys.exit(main())
