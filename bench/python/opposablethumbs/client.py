"""A client for a `thumbs node --stdio` child process.

Usage:

    from opposablethumbs import Client

    with Client(cwd="/tmp/work") as c:
        info = c.open(config={"model": {"model": "gemma-4-e4b"}})
        c.attach(info["id"])
        c.say(info["id"], "write hello.txt containing hi")
        turn = c.wait_turn(info["id"], timeout=600)
        print(turn.text, turn.tokens_in, turn.tokens_out)

The node speaks one JSON message per line (crates/thumbs-proto/src/lib.rs).
A reader thread appends every message to one log as it arrives, so nothing
is lost while the caller is busy, and each waiter scans the log from its own
cursor.  Replies have no request ids, so requests are sent one at a time and
the first matching reply (or `error`) after the send answers it.
"""

import collections
import glob
import json
import os
import shutil
import subprocess
import threading
import time

DEFAULT_SESSION = "main"


class ThumbsError(RuntimeError):
    """The node said `error`, exited, or couldn't be started."""


class TurnResult:
    """One finished turn, built from the events between `say` and `turn.ended`.

    `text` is the last assistant message.  Token counts come from
    `turn.ended`, or from the sum of `model.called` events when the turn ended
    without one (the node died or the wait timed out on a partial turn).
    """

    __slots__ = ("session", "text", "steps", "tokens_in", "tokens_out", "cached", "ms", "reason", "events")

    def __init__(self, session, text, steps, tokens_in, tokens_out, cached, ms, reason, events):
        self.session = session
        self.text = text
        self.steps = steps
        self.tokens_in = tokens_in
        self.tokens_out = tokens_out
        self.cached = cached
        self.ms = ms
        self.reason = reason
        self.events = events

    @classmethod
    def from_events(cls, events, session=None):
        """Summarizes event dicts: protocol `event` messages or bare trace lines."""
        events = [e for e in events if isinstance(e, dict) and "kind" in e]
        text, ended = "", None
        model_calls = []
        for e in events:
            kind = e["kind"]
            if kind == "message" and e.get("role") == "assistant":
                text = e.get("text", "")
            elif kind == "model.called":
                model_calls.append(e)
            elif kind == "turn.ended":
                ended = e
        if session is None and events:
            session = events[-1].get("s")
        if ended is not None:
            return cls(session, text, ended.get("steps", 0), ended.get("tokens_in", 0),
                       ended.get("tokens_out", 0), ended.get("cached", 0), ended.get("ms", 0),
                       ended.get("reason", ""), events)
        return cls(session, text, len(model_calls), sum(m.get("tokens_in", 0) for m in model_calls),
                   sum(m.get("tokens_out", 0) for m in model_calls), sum(m.get("cached", 0) for m in model_calls),
                   sum(m.get("ms", 0) for m in model_calls), "incomplete", events)

    @property
    def tool_calls(self):
        return [e for e in self.events if e["kind"] == "tool.called"]

    def to_dict(self, events=False):
        d = {k: getattr(self, k) for k in self.__slots__ if k != "events"}
        d["tool_calls"] = len(self.tool_calls)
        if events:
            d["events"] = self.events
        return d

    def __repr__(self):
        return "TurnResult(%s)" % ", ".join("%s=%r" % kv for kv in self.to_dict().items())


def find_thumbs(explicit=None):
    """The thumbs binary to run: `explicit`, then $THUMBS_BIN, then the
    newest build under this repo's target/, then `thumbs` on PATH."""
    if explicit:
        return explicit
    if os.environ.get("THUMBS_BIN"):
        return os.environ["THUMBS_BIN"]
    built = repo_builds()
    if built:
        return built[0]
    return shutil.which("thumbs") or "thumbs"


def repo_builds():
    """Every thumbs binary under the repo's target/<dir>/{release,debug}, newest first.

    Each agent building the repo uses its own target dir, so the newest file
    is the freshest build whichever agent made it."""
    root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
    found = []
    for profile in ("release", "debug"):
        found += glob.glob(os.path.join(root, "target", "*", profile, "thumbs"))
        found.append(os.path.join(root, "target", profile, "thumbs"))
    found = [p for p in found if os.path.isfile(p) and os.access(p, os.X_OK)]
    return sorted(set(found), key=os.path.getmtime, reverse=True)


class Client:
    """A `thumbs node --stdio` child and the messages it has sent.

    `thumbs_bin` is a path, or a list of words to run in its place (such as
    `[sys.executable, "fake_node.py"]` in tests).  `config` is a TOML config
    file for the node (`--config`), `args` are extra flags for `thumbs node`,
    and `transcript` is a path that gets every line the node sends, for
    keeping beside a bench run's results.  `timeout` bounds the wait for a
    reply to a request such as `open`, not a turn.
    """

    def __init__(self, thumbs_bin=None, cwd=None, config=None, args=(), env=None,
                 client="opposablethumbs-py", filter=None, transcript=None, timeout=30):
        self.bin = find_thumbs(thumbs_bin)
        self.timeout = timeout
        if isinstance(self.bin, (str, os.PathLike)) and os.sep in str(self.bin):
            # The child starts in `cwd`, where a path relative to the caller's directory means nothing.
            self.bin = os.path.abspath(self.bin)
        prefix = list(self.bin) if isinstance(self.bin, (list, tuple)) else [self.bin]
        argv = prefix + ["node", "--stdio"]
        if cwd:
            argv += ["--cwd", str(cwd)]
        if config:
            argv += ["--config", str(config)]
        argv += [str(a) for a in args]
        self.argv = argv
        self._log = []
        self._cursors = {}
        self._last_seq = {}
        self._cond = threading.Condition()
        self._send_lock = threading.Lock()
        self._request_lock = threading.Lock()
        self._closed = False
        self._stderr = collections.deque(maxlen=50)
        try:
            self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                         stderr=subprocess.PIPE, cwd=cwd or None, env=env,
                                         text=True, encoding="utf-8", errors="replace", bufsize=1)
        except OSError as e:
            raise ThumbsError(f"could not start {self.bin}: {e}. Set THUMBS_BIN or pass thumbs_bin.") from e
        self._transcript = open(transcript, "a") if transcript else None
        self._reader = threading.Thread(target=self._read, name="thumbs-stdout", daemon=True)
        self._reader.start()
        self._stderr_reader = threading.Thread(target=self._drain_stderr, name="thumbs-stderr", daemon=True)
        self._stderr_reader.start()
        try:
            self.welcome = self._request({"type": "hello", "client": client, "filter": filter}, ("welcome",))
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self, grace=5):
        """Closes stdin so the node exits, then kills it if it lingers."""
        if self.proc.poll() is None:
            try:
                self.proc.stdin.close()
            except OSError:
                pass
            try:
                self.proc.wait(grace)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self._reader.join(grace)
        self._stderr_reader.join(grace)
        for pipe in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                pipe.close()
            except OSError:
                pass
        if self._transcript:
            self._transcript.close()
            self._transcript = None

    def _read(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            if self._transcript:
                self._transcript.write(line + "\n")
                self._transcript.flush()
            try:
                msg = json.loads(line)
            except ValueError:
                msg = None
            # Kept, but not as an `error`: a stray print shouldn't fail the request in flight.
            if not isinstance(msg, dict):
                msg = {"type": "invalid", "line": line[:2000]}
            with self._cond:
                if not self._is_replayed(msg):
                    self._log.append(msg)
                self._cond.notify_all()
        with self._cond:
            self._closed = True
            self._cond.notify_all()

    def _is_replayed(self, msg):
        """Whether `msg` is an event this client already has.  A second
        `attach` replays from `from`, and keeping both copies would count a
        turn's tokens twice.  Text deltas share the seq of the event before
        them and are never replayed, so they always count."""
        if msg.get("type") != "event" or msg.get("kind") == "text.delta":
            return False
        s, seq = msg.get("s"), msg.get("seq", 0)
        if seq <= self._last_seq.get(s, 0):
            return True
        self._last_seq[s] = seq
        return False

    def _drain_stderr(self):
        for line in self.proc.stderr:
            self._stderr.append(line.rstrip("\n"))

    def stderr_tail(self):
        """The node's last few stderr lines, for error messages."""
        return "\n".join(self._stderr)

    def _died(self):
        # stdout closes a moment before the exit code and the last stderr lines are in.
        try:
            code = self.proc.wait(1)
        except subprocess.TimeoutExpired:
            code = None
        self._stderr_reader.join(1)
        tail = self.stderr_tail()
        return ThumbsError(f"thumbs node exited (code {code})" + (f":\n{tail}" if tail else ""))

    def send(self, msg):
        """Sends one client message dict as a line."""
        line = json.dumps({k: v for k, v in msg.items() if v is not None}) + "\n"
        with self._send_lock:
            try:
                self.proc.stdin.write(line)
                self.proc.stdin.flush()
            except (OSError, ValueError) as e:
                raise self._died() from e

    def _wait_for(self, start, match, timeout):
        """The index and message of the first log entry at or after `start`
        for which `match` is true.  A `ThumbsError` when the node exits first,
        `TimeoutError` when `timeout` seconds pass."""
        deadline = None if timeout is None else time.monotonic() + timeout
        i = start
        with self._cond:
            while True:
                while i < len(self._log):
                    if match(self._log[i]):
                        return i, self._log[i]
                    i += 1
                if self._closed:
                    raise self._died()
                left = None if deadline is None else deadline - time.monotonic()
                if left is not None and left <= 0:
                    raise TimeoutError(f"no reply from thumbs node in {timeout}s")
                self._cond.wait(left)

    def _request(self, msg, want, timeout=None):
        with self._request_lock:
            with self._cond:
                start = len(self._log)
            self.send(msg)
            _, reply = self._wait_for(start, lambda m: m.get("type") in want + ("error",),
                                      self.timeout if timeout is None else timeout)
        if reply["type"] == "error":
            raise ThumbsError(reply.get("message", "error"))
        return reply

    def open(self, session=None, cwd=None, config=None):
        """Opens a session, or returns `session` if it's already open.
        `config` is a partial SessionConfig dict over the node's defaults."""
        cwd = None if cwd is None else os.path.abspath(str(cwd))
        reply = self._request({"type": "open", "session": session, "cwd": cwd, "config": config}, ("opened",))
        return reply["session"]

    def attach(self, session=DEFAULT_SESSION, from_=0, timeout=None):
        """Subscribes to `session`, replaying from seq `from_`, and returns the
        seq it caught up to.  After the first attach `wait_turn` looks from
        that point on, so a turn from before it isn't taken for the next one.
        Attaching again keeps that place, and drops the replayed copies."""
        with self._request_lock:
            with self._cond:
                start = len(self._log)
            self.send({"type": "attach", "session": session, "from": from_})
            i, reply = self._wait_for(
                start, lambda m: m.get("type") == "error" or (m.get("type") == "live" and m.get("session") == session),
                self.timeout if timeout is None else timeout)
        if reply["type"] == "error":
            raise ThumbsError(reply.get("message", "error"))
        with self._cond:
            self._cursors.setdefault(session, i + 1)
        return reply["seq"]

    def detach(self, session):
        self.send({"type": "detach", "session": session})

    def say(self, session, text):
        self.send({"type": "say", "session": session, "text": text})

    def steer(self, session, text, urgent=False):
        self.send({"type": "steer", "session": session, "text": text, "urgent": bool(urgent)})

    def cancel(self, session):
        self.send({"type": "cancel", "session": session})

    def sessions(self):
        return self._request({"type": "sessions"}, ("sessions",))["sessions"]

    def tools(self):
        return self._request({"type": "tools"}, ("tools",))["tools"]

    def events(self, session=None, kinds=None, timeout=None):
        """Yields every message from the start of the log, then live ones as
        they arrive, until the node exits.  `session` and `kinds` narrow it to
        events of that session and those kinds.  With `timeout`, stops after
        that many seconds with nothing new."""
        i = 0
        while True:
            with self._cond:
                while i >= len(self._log) and not self._closed:
                    if not self._cond.wait(timeout) and timeout is not None:
                        return
                if i >= len(self._log):
                    return
                msg = self._log[i]
            i += 1
            if session is not None and msg.get("s") != session:
                continue
            if kinds is not None and msg.get("kind") not in kinds:
                continue
            yield msg

    def wait_turn(self, session=DEFAULT_SESSION, timeout=600):
        """Waits for the session's next `turn.ended` and returns the turn.

        On `TimeoutError` the turn keeps running in the node; `cancel` it or
        call `wait_turn` again.  If the node exits mid-turn this raises
        `ThumbsError` with its stderr."""
        start = self._cursors.get(session, 0)

        def ended(m):
            return m.get("type") == "event" and m.get("s") == session and m.get("kind") == "turn.ended"

        i, _ = self._wait_for(start, ended, timeout)
        with self._cond:
            self._cursors[session] = i + 1
            events = [m for m in self._log[start:i + 1] if m.get("type") == "event" and m.get("s") == session]
        return TurnResult.from_events(events, session)

    def turn(self, session, text, timeout=600):
        """`say` then `wait_turn`."""
        self.say(session, text)
        return self.wait_turn(session, timeout)
