"""Recording proxy between an agent and an OpenAI-compatible or Anthropic server.

Usage:
    python3 bench/proxy.py --listen 127.0.0.1:8090 \
        --upstream http://127.0.0.1:8080 --log ~/dev/ot-bench/proxy.jsonl \
        [--dump DIR] [--cache DIR [--cache-mode rw|ro|off]]

Point the agent at http://127.0.0.1:8090/v1.  Every request is forwarded
as is, streamed responses are passed through chunk by chunk, and one JSON
line per request is appended to the log: when it started and ended, time
to first token, prompt / completion / cached tokens, request bytes and
tool count.

Token counts come from the response's `usage` when the server sends it and
from llama-server's `timings` otherwise, so an agent that doesn't ask for
streamed usage is measured the same way as one that does.  Anthropic usage
(/v1/messages) is read too, with prompt tokens counted as input plus cache
reads and writes, the way OpenAI's prompt_tokens counts them.  Request
headers, which carry API keys, are forwarded and never logged.  `--dump` also
writes each request and response body to DIR, for debugging an adapter.

`--cache DIR` answers a chat completion the proxy has seen before from DIR,
so a screen only pays for the model calls a change actually changes.  That is
only honest when the server is deterministic: temperature 0 (greedy), the
same model file, quant and server flags.  The request can't say which model
file is loaded, so use one cache directory per server setup.  A request with
temperature above 0, or with none (llama-server then samples at 0.8 unless it
was started with --temp 0), gets a warning on stderr and is cached anyway.

A replayed call is logged with cache_hit true and the original call's
duration_s, ttft_s and tokens, so totals read as if nothing was cached, and
replay_s says how long the replay took.  `--cache-mode ro` reads without
writing, for a run that must not change a shared cache.  GET /stats returns
hits, misses and bytes, and the same numbers print when the proxy stops.
"""

import argparse
import hashlib
import http.client
import http.server
import json
import os
import re
import signal
import sys
import tempfile
import threading
import time
import urllib.parse

HOP_HEADERS = {
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "host",
    "content-length",
}

# Request fields that can't change what a deterministic server says, so two
# requests that differ only here share a cache entry.  OpenAI's end-user id,
# metadata, storage, tier and routing hints are bookkeeping.  llama-server's
# id_slot picks a slot and cache_prompt reuses its KV cache: both are speed
# only, though cache_prompt can move the numerics enough to flip a greedy
# token, which the cache then pins to whichever answer it saw first.
# stream_options stays in the key, because include_usage adds a chunk to the
# stream and a replay has to be what that client would have got.
# run_polyglot.py gives every task a fresh temp dir (tempfile.mkdtemp(prefix=
# "ot-polyglot-")), and a harness's prompt names its working directory, so two
# runs of one task never send the same bytes.  The key reads every such name as
# one placeholder, and a replay swaps the stored run's name for the asking run's.
# mkdtemp names are a fixed length, so the swap never changes a byte count.
WORKDIR = re.compile(r"ot-polyglot-[A-Za-z0-9_]+")


# Test runners print how long they took ("1 error in 0.09s", "finished in
# 1.23s"), so a request after a test run differs from the last run's by a few
# digits nobody acts on.  The key reads any such duration as one placeholder.
DURATION = re.compile(r"\b\d+\.\d+s\b")
# Other bytes that change per process and that nobody acts on: Python object
# addresses and ids in reprs (<Mock at 0x10b08a5a0>, id='4480506464'), and the
# random names of the temp files thumbs saves long tool output to.
PER_PROCESS = [
    (re.compile(r"\b0x[0-9a-f]{6,}\b"), "0xADDR"),
    (re.compile(r"id='\d+'"), "id='N'"),
    (re.compile(r"thumbs-[A-Za-z0-9_]{6,}"), "thumbs-T"),
    # Cargo waiting on another task's cargo; whether it appears is timing.  The
    # pattern eats the escaped newline after it, as the line sits in JSON text.
    (re.compile(r" *Blocking waiting for file lock on [a-z ]+(\\n)?"), ""),
]


def workdir_of(body):
    m = WORKDIR.search(body.decode("utf-8", "replace") if isinstance(body, bytes) else body)
    return m.group(0) if m else None


IGNORED_FIELDS = {
    "user",
    "metadata",
    "store",
    "service_tier",
    "prompt_cache_key",
    "safety_identifier",
    "id_slot",
    "cache_prompt",
}

CHUNK = 65536


class Meter:
    """Watches a response body go by and pulls out the numbers."""

    def __init__(self, started):
        self.started = started
        self.ttft = None
        self.usage = None
        self.timings = None
        self.pending = b""
        self.body = bytearray()
        # Whether the response visibly ended and carried no error, which is
        # what makes it safe to cache.
        self.done = False
        self.failed = False

    def sse(self, chunk):
        self.pending += chunk
        *lines, self.pending = self.pending.split(b"\n")
        for line in lines:
            line = line.strip()
            if not line.startswith(b"data:"):
                continue
            data = line[5:].strip()
            if data == b"[DONE]":
                self.done = True
                continue
            if not data:
                continue
            try:
                event = json.loads(data)
            except ValueError:
                continue
            self.take(event)
            if self.ttft is None and has_output(event):
                self.ttft = time.monotonic() - self.started

    def whole(self, chunk):
        if self.ttft is None:
            self.ttft = time.monotonic() - self.started
        self.body += chunk

    def finish_whole(self):
        try:
            event = json.loads(bytes(self.body))
        except ValueError:
            self.failed = True
            return
        self.take(event)
        self.done = True

    def take(self, event):
        if not isinstance(event, dict):
            return
        if event.get("error"):
            self.failed = True
        if event.get("type") == "message_stop":
            self.done = True
        # Anthropic sends input usage in message_start and output usage in
        # message_delta, so usage is merged rather than replaced.
        message = event.get("message") if isinstance(event.get("message"), dict) else {}
        for usage in (message.get("usage"), event.get("usage")):
            if usage:
                self.usage = {**(self.usage or {}), **usage}
        if event.get("timings"):
            self.timings = event["timings"]

    def tokens(self):
        if self.usage and "input_tokens" in self.usage:
            read = self.usage.get("cache_read_input_tokens") or 0
            made = self.usage.get("cache_creation_input_tokens") or 0
            return (
                (self.usage.get("input_tokens") or 0) + read + made,
                self.usage.get("output_tokens"),
                read,
            )
        if self.usage:
            details = self.usage.get("prompt_tokens_details") or {}
            return (
                self.usage.get("prompt_tokens"),
                self.usage.get("completion_tokens"),
                details.get("cached_tokens"),
            )
        if self.timings:
            cached = self.timings.get("cache_n", 0)
            return (
                self.timings.get("prompt_n", 0) + cached,
                self.timings.get("predicted_n"),
                cached,
            )
        return (None, None, None)


def has_output(event):
    if event.get("type") == "content_block_delta":
        return True
    for choice in event.get("choices") or []:
        delta = choice.get("delta") or {}
        if delta.get("content") or delta.get("reasoning_content") or delta.get("tool_calls"):
            return True
    return False


def describe(body):
    try:
        req = json.loads(body)
    except ValueError:
        return {}
    if not isinstance(req, dict):
        return {}
    return {
        "model": req.get("model"),
        "stream": bool(req.get("stream")),
        "n_tools": len(req.get("tools") or []),
        "n_messages": len(req.get("messages") or []),
    }


def cacheable(command, path):
    return command == "POST" and urllib.parse.urlsplit(path).path.endswith("/chat/completions")


def normalize_ids(messages):
    """Rename tool call ids by order of first appearance.

    llama-server makes up a random id for every tool call, and the agent
    sends it back on the next request.  Two runs that got the same calls
    would never share a key after the first one without this.  Gemma's chat
    template doesn't render the ids, so they can't change what it says.
    """
    if not isinstance(messages, list):
        return messages
    names = {}

    def alias(old):
        return names.setdefault(old, f"call_{len(names)}") if isinstance(old, str) else old

    out = []
    for m in messages:
        if isinstance(m, dict):
            m = dict(m)
            calls = m.get("tool_calls")
            if isinstance(calls, list):
                m["tool_calls"] = [
                    {**c, "id": alias(c["id"])} if isinstance(c, dict) and "id" in c else c for c in calls
                ]
            if "tool_call_id" in m:
                m["tool_call_id"] = alias(m["tool_call_id"])
        out.append(m)
    return out


def cache_key(path, req):
    req = {k: v for k, v in req.items() if k not in IGNORED_FIELDS}
    # Greedy decoding never draws a random number, so the seed is noise; a
    # harness that sends a fresh one per call would otherwise never hit.
    if req.get("temperature") == 0:
        req.pop("seed", None)
    if "messages" in req:
        req["messages"] = normalize_ids(req["messages"])
    canon = json.dumps(
        {"path": urllib.parse.urlsplit(path).path, "body": req},
        sort_keys=True, separators=(",", ":"), ensure_ascii=False,
    )
    canon = DURATION.sub("N.Ns", WORKDIR.sub("ot-polyglot-W", canon))
    for pattern, placeholder in PER_PROCESS:
        canon = pattern.sub(placeholder, canon)
    return hashlib.sha256(canon.encode()).hexdigest()


class Cache:
    """Responses on disk, one file per key: a JSON header line, then the raw body.

    Writes go to a temp file that is then hard-linked into place, so a
    reader never sees half a file, and when proxies sharing the directory
    race on one key the first answer stays put for every later replay.
    Within one proxy a second identical request waits for the first instead
    of asking the server again.
    """

    def __init__(self, root, mode="rw"):
        self.root = root
        self.mode = mode
        self.lock = threading.Lock()
        self.inflight = {}
        self.warned = set()
        self.counts = dict.fromkeys(
            ("hits", "misses", "stores", "hit_bytes", "miss_bytes", "hot", "unkeyed"), 0)
        self.saved_s = 0.0

    def count(self, **deltas):
        with self.lock:
            for k, v in deltas.items():
                self.counts[k] += v

    def stats(self):
        with self.lock:
            return {"mode": self.mode, "dir": self.root, **self.counts, "saved_s": round(self.saved_s, 3)}

    def key(self, path, body):
        try:
            req = json.loads(body)
        except ValueError:
            req = None
        if not isinstance(req, dict):
            self.count(unkeyed=1)
            return None
        temperature = req.get("temperature")
        if temperature is None:
            self.warn("none", "a request has no temperature: cached answers are only "
                      "repeatable if the server samples at temperature 0")
        elif isinstance(temperature, (int, float)) and temperature > 0:
            self.count(hot=1)
            self.warn("hot", f"a request has temperature {temperature}: cached answers "
                      "are one sample, not the answer")
        return cache_key(path, req)

    def warn(self, kind, text):
        with self.lock:
            if kind in self.warned:
                return
            self.warned.add(kind)
        print(f"proxy cache warning: {text}", file=sys.stderr, flush=True)

    def path(self, key):
        return os.path.join(self.root, key[:2], key)

    def load(self, key):
        try:
            with open(self.path(key), "rb") as f:
                head, _, body = f.read().partition(b"\n")
            meta = json.loads(head)
        except (OSError, ValueError):
            return None
        if not isinstance(meta, dict) or meta.get("body_len") != len(body):
            return None
        return meta, body

    def claim(self, key):
        """Return (hit, None), or (None, release) when this request should ask the server."""
        while True:
            with self.lock:
                waiting = self.inflight.get(key)
                if waiting is None:
                    self.inflight[key] = threading.Event()
                    break
            waiting.wait(900)
            hit = self.load(key)
            if hit:
                return hit, None
        # The leader that just finished may have stored it between our first
        # look and the claim.
        hit = self.load(key)
        if hit:
            self.release(key)
            return hit, None
        return None, lambda: self.release(key)

    def release(self, key):
        with self.lock:
            event = self.inflight.pop(key, None)
        if event:
            event.set()

    def store(self, key, meta, body):
        final = self.path(key)
        if os.path.exists(final):
            return
        os.makedirs(os.path.dirname(final), exist_ok=True)
        head = json.dumps({**meta, "body_len": len(body)}).encode()
        fd, tmp = tempfile.mkstemp(dir=os.path.dirname(final), prefix=".tmp-")
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(head + b"\n" + bytes(body))
            try:
                os.link(tmp, final)
            except FileExistsError:
                return
            except OSError:
                os.replace(tmp, final)
                tmp = None
        finally:
            if tmp:
                try:
                    os.unlink(tmp)
                except OSError:
                    pass
        self.count(stores=1)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    upstream = None
    log_path = None
    dump_dir = None
    cache = None
    log_lock = threading.Lock()

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        if self.path == "/stats":
            self.send_stats()
        else:
            self.forward()

    def do_POST(self):
        self.forward()

    def do_DELETE(self):
        self.forward()

    def do_PUT(self):
        self.forward()

    def send_stats(self):
        body = json.dumps(self.cache.stats() if self.cache else {"mode": "off"}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def forward(self):
        started = time.monotonic()
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length) if length else b""
        cache = self.cache if self.cache and self.cache.mode != "off" else None
        key = cache.key(self.path, body) if cache and cacheable(self.command, self.path) else None
        release = None
        dump = self.dump_body(body)
        try:
            if key:
                hit = cache.load(key)
                if hit is None and cache.mode == "rw":
                    hit, release = cache.claim(key)
                if hit:
                    self.replay(started, body, key, *hit, dump)
                    return
            self.relay(started, body, key, dump)
        finally:
            if release:
                release()
            if dump:
                dump.close()

    def relay(self, started, body, key, dump):
        headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP_HEADERS}
        headers["Content-Length"] = str(len(body))
        up = self.upstream
        conn_cls = http.client.HTTPSConnection if up.scheme == "https" else http.client.HTTPConnection
        conn = conn_cls(up.hostname, up.port, timeout=900)
        path = up.path.rstrip("/") + self.path
        meter = Meter(started)
        keep = bytearray() if key and self.cache.mode == "rw" else None
        extra = {"cache_hit": False, "cache_key": key} if key else {}
        status = None
        resp_bytes = 0
        recorded = False
        try:
            conn.request(self.command, path, body=body, headers=headers)
            resp = conn.getresponse()
            status = resp.status
            streaming = "text/event-stream" in (resp.getheader("content-type") or "")
            kept_headers = [(k, v) for k, v in resp.getheaders() if k.lower() not in HOP_HEADERS]
            self.send_response(resp.status, resp.reason)
            for k, v in kept_headers:
                self.send_header(k, v)
            if key:
                self.send_header("X-Proxy-Cache", "miss")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            while True:
                chunk = resp.read1(CHUNK)
                if not chunk:
                    break
                resp_bytes += len(chunk)
                if dump:
                    dump.write(chunk)
                if keep is not None:
                    keep += chunk
                (meter.sse if streaming else meter.whole)(chunk)
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.flush()
            if not streaming:
                meter.finish_whole()
            duration = time.monotonic() - started
            prompt, completion, cached = meter.tokens()
            if key:
                self.cache.count(misses=1, miss_bytes=resp_bytes)
                # The same number as the stored copy, so a hit and its miss agree.
                extra["duration_s"] = round(duration, 4)
            if keep is not None and status == 200 and meter.done and not meter.failed:
                self.cache.store(key, {
                    "status": status, "reason": resp.reason, "headers": kept_headers,
                    "duration_s": round(duration, 4),
                    "ttft_s": None if meter.ttft is None else round(meter.ttft, 4),
                    "prompt_tokens": prompt, "completion_tokens": completion, "cached_tokens": cached,
                    "stored_ts": round(time.time(), 4),
                    "workdir": workdir_of(body),
                }, keep)
            # Logged before the last chunk, so a client that has its whole response can read its line.
            self.record(started, status, body, resp_bytes, (prompt, completion, cached), meter.ttft, None, extra)
            recorded = True
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except (OSError, http.client.HTTPException) as e:
            if not recorded:
                self.record(started, status, body, resp_bytes, meter.tokens(), meter.ttft, repr(e), extra)
                recorded = True
            if status is None:
                self.send_error(502, "upstream failed")
        finally:
            conn.close()

    def replay(self, started, body, key, meta, data, dump):
        """Send a stored response as fast as the client takes it."""
        extra = {
            "cache_hit": True,
            "cache_key": key,
            "duration_s": meta.get("duration_s"),
        }
        tokens = (meta.get("prompt_tokens"), meta.get("completion_tokens"), meta.get("cached_tokens"))
        self.cache.count(hits=1, hit_bytes=len(data))
        with self.cache.lock:
            self.cache.saved_s += meta.get("duration_s") or 0
        old, new = meta.get("workdir"), workdir_of(body)
        if old and new and old != new:
            if len(old) == len(new):
                data = data.replace(old.encode(), new.encode())
            else:
                extra["workdir_unswapped"] = True
        recorded = False
        try:
            self.send_response(meta["status"], meta.get("reason"))
            for k, v in meta.get("headers") or []:
                self.send_header(k, v)
            self.send_header("X-Proxy-Cache", "hit")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            if dump:
                dump.write(data)
            for i in range(0, len(data), CHUNK):
                piece = data[i:i + CHUNK]
                self.wfile.write(b"%x\r\n%s\r\n" % (len(piece), piece))
            self.wfile.flush()
            extra["replay_s"] = round(time.monotonic() - started, 4)
            self.record(started, meta["status"], body, len(data), tokens, meta.get("ttft_s"), None, extra)
            recorded = True
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except OSError as e:
            if not recorded:
                extra["replay_s"] = round(time.monotonic() - started, 4)
                self.record(started, meta["status"], body, len(data), tokens, meta.get("ttft_s"), repr(e), extra)

    def dump_body(self, body):
        if not self.dump_dir or self.command != "POST":
            return None
        stem = os.path.join(self.dump_dir, f"{time.time():.6f}")
        with open(stem + ".req.json", "wb") as f:
            f.write(body)
        return open(stem + ".resp", "wb")

    def record(self, started, status, body, resp_bytes, tokens, ttft, error, extra):
        if self.command != "POST":
            return
        prompt, completion, cached = tokens
        line = {
            "start_ts": round(time.time() - (time.monotonic() - started), 4),
            "ts": round(time.time(), 4),
            "path": self.path,
            "status": status,
            "duration_s": round(time.monotonic() - started, 4),
            "ttft_s": None if ttft is None else round(ttft, 4),
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "cached_tokens": cached,
            "req_bytes": len(body),
            "resp_bytes": resp_bytes,
            **describe(body),
            **extra,
        }
        if error:
            line["error"] = error
        with self.log_lock, open(self.log_path, "a") as f:
            f.write(json.dumps(line) + "\n")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--listen", default="127.0.0.1:8090")
    ap.add_argument("--upstream", default="http://127.0.0.1:8080")
    ap.add_argument("--log", default=os.path.expanduser("~/dev/ot-bench/proxy.jsonl"))
    ap.add_argument("--dump", help="directory to write request and response bodies to")
    ap.add_argument("--cache", help="directory of cached chat completions (temperature 0 servers only)")
    ap.add_argument("--cache-mode", choices=("rw", "ro", "off"),
                    help="rw reads and writes (the default with --cache), ro only reads, off ignores --cache")
    args = ap.parse_args()
    mode = args.cache_mode or ("rw" if args.cache else "off")
    if mode != "off" and not args.cache:
        ap.error(f"--cache-mode {mode} needs --cache DIR")
    host, port = args.listen.rsplit(":", 1)
    Handler.upstream = urllib.parse.urlsplit(args.upstream)
    Handler.log_path = os.path.expanduser(args.log)
    os.makedirs(os.path.dirname(Handler.log_path) or ".", exist_ok=True)
    if args.dump:
        Handler.dump_dir = os.path.expanduser(args.dump)
        os.makedirs(Handler.dump_dir, exist_ok=True)
    if mode != "off":
        root = os.path.expanduser(args.cache)
        os.makedirs(root, exist_ok=True)
        Handler.cache = Cache(root, mode)
    server = http.server.ThreadingHTTPServer((host, int(port)), Handler)
    server.daemon_threads = True
    # The runner stops the proxy with SIGTERM, and the summary should still print.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    cache_note = f", cache {Handler.cache.root} ({mode})" if Handler.cache else ""
    print(f"proxy {args.listen} -> {args.upstream}, log {Handler.log_path}{cache_note}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        if Handler.cache:
            print("proxy cache " + json.dumps(Handler.cache.stats()), flush=True)


if __name__ == "__main__":
    main()
