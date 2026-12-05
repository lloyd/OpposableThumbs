"""A stand-in for `thumbs node --stdio`, for the driver's unit tests.

Usage:

    python3 fake_node.py node --stdio [--cwd DIR] [--config FILE] [--tools NAME]

It speaks the same JSON lines as the real node and scripts each turn from
the text it's given:

    write NAME TEXT   calls a pretend write tool, creates NAME in the session's cwd, ends "done"
    hang              starts a turn that only ends when it's cancelled
    die               prints to stderr and exits 3 mid-turn
    junk              prints a line that isn't JSON, then echoes
    anything else     replies "echo: <text>"

Each model call counts 100 tokens in (80 cached) and 10 out.  `welcome`
carries an extra `argv` field so tests can check the flags they passed.
"""

import json
import os
import sys
import time


class Session:
    def __init__(self, sid, cwd, config):
        self.id, self.cwd, self.config = sid, cwd, config
        self.log, self.subscribed, self.turn = [], False, None

    def info(self):
        return {"id": self.id, "cwd": self.cwd, "model": "fake", "state": "working" if self.turn else "idle",
                "parent": None, "name": None, "created_at": "2026-12-04T00:00:00.000Z",
                "last_seq": len(self.log)}


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


class Node:
    def __init__(self, argv):
        self.argv = argv
        self.cwd = argv[argv.index("--cwd") + 1] if "--cwd" in argv else os.getcwd()
        self.sessions = {}
        self.open("main", None, None)

    def emit(self, s, parent, kind, **fields):
        traced = kind != "text.delta"
        seq = len(s.log) + 1 if traced else len(s.log)
        ev = {"type": "event", "seq": seq, "parent": parent, "s": s.id, "at": "2026-12-04T00:00:00.000Z",
              "kind": kind, **fields}
        if traced:
            s.log.append(ev)
        if s.subscribed:
            send(ev)
        return seq

    def open(self, sid, cwd, config):
        if sid in self.sessions:
            return self.sessions[sid]
        sid = sid or "s%d" % len(self.sessions)
        s = Session(sid, cwd or self.cwd, config or {})
        self.sessions[sid] = s
        self.emit(s, None, "session.opened", cwd=s.cwd, model="fake", prompt_hash="p", tools_hash="t",
                  config=s.config)
        return s

    def model_call(self, s, parent):
        return self.emit(s, parent, "model.called", model="fake", req="blob:a", resp="blob:b", tokens_in=100,
                         tokens_out=10, cached=80, ms=5, ttft_ms=1, finish="stop")

    def end(self, s, parent, reason):
        steps = sum(1 for e in s.log[s.turn:] if e["kind"] == "model.called")
        self.emit(s, parent, "turn.ended", reason=reason, ms=7, steps=steps, tokens_in=100 * steps,
                  tokens_out=10 * steps, cached=80 * steps)
        s.turn = None

    def say(self, s, text):
        got = self.emit(s, None, "inbox.received", **{"from": "user", "text": text, "urgent": False})
        if s.turn is not None:
            return
        s.turn = len(s.log)
        started = self.emit(s, got, "turn.started")
        self.emit(s, started, "message", role="user", text=text)
        called = self.model_call(s, started)
        words = text.split(" ", 2)
        if words[0] == "write" and len(words) == 3:
            tool = self.emit(s, called, "tool.called", call_id="c1", tool="write", version=1,
                             args=json.dumps({"path": words[1]}), input="blob:c")
            with open(os.path.join(s.cwd, words[1]), "w") as f:
                f.write(words[2])
            back = self.emit(s, tool, "tool.returned", call_id="c1", tool="write", ok=True, ms=1,
                             preview="wrote", output="blob:d", bytes=5)
            called = self.model_call(s, back)
            reply = "wrote " + words[1]
        elif text == "junk":
            sys.stdout.write("not json\n")
            reply = "echo: junk"
        elif text == "hang":
            return
        elif text == "die":
            sys.stderr.write("fake node: told to die\n")
            sys.stderr.flush()
            time.sleep(0.05)
            sys.exit(3)
        else:
            reply = "echo: " + text
        self.emit(s, called, "text.delta", text=reply)
        msg = self.emit(s, called, "message", role="assistant", text=reply)
        self.end(s, msg, "done")

    def handle(self, m):
        t = m["type"]
        if t == "hello":
            send({"type": "welcome", "node": "fake", "version": "0", "argv": self.argv,
                  "sessions": [s.info() for s in self.sessions.values()]})
        elif t == "open":
            s = self.open(m.get("session"), m.get("cwd"), m.get("config"))
            send({"type": "opened", "session": s.info()})
        elif t == "sessions":
            send({"type": "sessions", "sessions": [s.info() for s in self.sessions.values()]})
        elif t == "tools":
            send({"type": "tools", "tools": [{"name": n, "description": n, "input_schema": {}, "version": 1,
                                              "source": "builtin", "domains": [], "chest": None}
                                             for n in ("read", "write", "edit", "bash")]})
        elif m.get("session") not in self.sessions:
            send({"type": "error", "message": "no session %r; send sessions to list them" % m.get("session")})
        else:
            s = self.sessions[m["session"]]
            if t == "attach":
                for ev in s.log[max(m.get("from", 0) - 1, 0):]:
                    send(ev)
                send({"type": "live", "session": s.id, "seq": len(s.log)})
                s.subscribed = True
            elif t == "detach":
                s.subscribed = False
            elif t == "say":
                self.say(s, m["text"])
            elif t == "steer":
                fields = {"from": "user", "text": m["text"], "urgent": m.get("urgent", False)}
                self.emit(s, None, "inbox.received", **fields)
            elif t == "cancel" and s.turn is not None:
                self.end(s, len(s.log), "cancelled")


def main():
    node = Node(sys.argv[1:])
    for line in sys.stdin:
        if line.strip():
            node.handle(json.loads(line))


if __name__ == "__main__":
    main()
