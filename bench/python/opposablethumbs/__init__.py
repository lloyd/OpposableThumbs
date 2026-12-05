"""Drives the thumbs engine from Python, for benchmark adapters (README rule 1).

The harness is Rust.  This package only spawns `thumbs node --stdio` and
speaks its JSON-lines protocol, so a benchmark written in Python (Harbor,
Aider's Polyglot runner) can run turns and read their events.  Stdlib only.

Usage:

    import sys; sys.path.insert(0, "bench/python")
    import opposablethumbs

    turn = opposablethumbs.run("make the tests pass", cwd="/tmp/task", timeout=600)
    print(turn.reason, turn.steps, turn.tokens_in, turn.tokens_out, turn.cached, turn.ms)

    with opposablethumbs.Client(cwd="/tmp/task") as c:      # several turns, live events
        s = c.open()["id"]
        c.attach(s)
        first = c.turn(s, "read the README")
        second = c.turn(s, "now fix the failing test")

From a shell:

    PYTHONPATH=bench/python python3 -m opposablethumbs run --cwd /tmp/task "make the tests pass"

The binary is `thumbs_bin`, else $THUMBS_BIN, else the newest build under
target/, else `thumbs` on PATH.
"""

import os

from .client import DEFAULT_SESSION, Client, ThumbsError, TurnResult, find_thumbs, repo_builds

__all__ = ["Client", "DEFAULT_SESSION", "ThumbsError", "TurnResult", "find_thumbs", "repo_builds", "run"]


def run(prompt, cwd, config=None, tools="pi", thumbs_bin=None, timeout=600, args=(), transcript=None, env=None,
        config_file=None):
    """Runs one turn in a fresh node and returns its `TurnResult`.

    `config` is a SessionConfig dict sent with `open` (such as
    `{"model": {"base_url": "http://127.0.0.1:8090/v1"}}`), or the path of a
    TOML config file passed to the node as `--config` (pass both by giving
    the file as `config_file`).  `tools` names the node's tool set
    (`--tools`); None leaves the node's default.  When the
    turn runs past `timeout` seconds it's cancelled and the partial turn comes
    back with reason "timeout"."""
    node_args = list(args)
    if tools:
        node_args += ["--tools", tools]
    file_config = config_file if config is None or isinstance(config, dict) else config
    session_config = config if isinstance(config, dict) else None
    cwd = os.path.abspath(str(cwd))
    with Client(thumbs_bin=thumbs_bin, cwd=cwd, config=file_config, args=node_args,
                transcript=transcript, env=env) as c:
        session = c.open(cwd=cwd, config=session_config)["id"]
        c.attach(session)
        c.say(session, prompt)
        try:
            return c.wait_turn(session, timeout)
        except TimeoutError:
            c.cancel(session)
            try:
                turn = c.wait_turn(session, 30)
            except (TimeoutError, ThumbsError):
                turn = TurnResult.from_events(list(c.events(session=session, timeout=0)), session)
            turn.reason = "timeout"
            return turn
