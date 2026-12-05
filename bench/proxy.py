"""Recording proxy between an agent and an OpenAI-compatible or Anthropic server.

Usage:
    python3 bench/proxy.py --listen 127.0.0.1:8090 \
        --upstream http://127.0.0.1:8080 --log ~/dev/ot-bench/proxy.jsonl \
        [--dump DIR]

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
"""

import argparse
import http.client
import http.server
import json
import os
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


class Meter:
    """Watches a response body go by and pulls out the numbers."""

    def __init__(self, started):
        self.started = started
        self.ttft = None
        self.usage = None
        self.timings = None
        self.pending = b""
        self.body = bytearray()

    def sse(self, chunk):
        self.pending += chunk
        *lines, self.pending = self.pending.split(b"\n")
        for line in lines:
            line = line.strip()
            if not line.startswith(b"data:"):
                continue
            data = line[5:].strip()
            if not data or data == b"[DONE]":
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
            self.take(json.loads(bytes(self.body)))
        except ValueError:
            pass

    def take(self, event):
        if not isinstance(event, dict):
            return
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


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    upstream = None
    log_path = None
    dump_dir = None
    log_lock = threading.Lock()

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        self.forward()

    def do_POST(self):
        self.forward()

    def do_DELETE(self):
        self.forward()

    def do_PUT(self):
        self.forward()

    def forward(self):
        started = time.monotonic()
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length) if length else b""
        headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP_HEADERS}
        headers["Content-Length"] = str(len(body))
        up = self.upstream
        conn_cls = http.client.HTTPSConnection if up.scheme == "https" else http.client.HTTPConnection
        conn = conn_cls(up.hostname, up.port, timeout=900)
        path = up.path.rstrip("/") + self.path
        meter = Meter(started)
        dump = self.dump_body(body)
        status = None
        resp_bytes = 0
        recorded = False
        try:
            conn.request(self.command, path, body=body, headers=headers)
            resp = conn.getresponse()
            status = resp.status
            streaming = "text/event-stream" in (resp.getheader("content-type") or "")
            self.send_response(resp.status, resp.reason)
            for k, v in resp.getheaders():
                if k.lower() not in HOP_HEADERS:
                    self.send_header(k, v)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            while True:
                chunk = resp.read1(65536)
                if not chunk:
                    break
                resp_bytes += len(chunk)
                if dump:
                    dump.write(chunk)
                (meter.sse if streaming else meter.whole)(chunk)
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
                self.wfile.flush()
            if not streaming:
                meter.finish_whole()
            # Logged before the last chunk, so a client that has its whole response can read its line.
            self.record(started, status, body, resp_bytes, meter, None)
            recorded = True
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except (OSError, http.client.HTTPException) as e:
            if not recorded:
                self.record(started, status, body, resp_bytes, meter, repr(e))
                recorded = True
            if status is None:
                self.send_error(502, "upstream failed")
        finally:
            conn.close()
            if dump:
                dump.close()

    def dump_body(self, body):
        if not self.dump_dir or self.command != "POST":
            return None
        stem = os.path.join(self.dump_dir, f"{time.time():.6f}")
        with open(stem + ".req.json", "wb") as f:
            f.write(body)
        return open(stem + ".resp", "wb")

    def record(self, started, status, body, resp_bytes, meter, error):
        if self.command != "POST":
            return
        prompt, completion, cached = meter.tokens()
        line = {
            "start_ts": round(time.time() - (time.monotonic() - started), 4),
            "ts": round(time.time(), 4),
            "path": self.path,
            "status": status,
            "duration_s": round(time.monotonic() - started, 4),
            "ttft_s": None if meter.ttft is None else round(meter.ttft, 4),
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "cached_tokens": cached,
            "req_bytes": len(body),
            "resp_bytes": resp_bytes,
            **describe(body),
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
    args = ap.parse_args()
    host, port = args.listen.rsplit(":", 1)
    Handler.upstream = urllib.parse.urlsplit(args.upstream)
    Handler.log_path = os.path.expanduser(args.log)
    os.makedirs(os.path.dirname(Handler.log_path) or ".", exist_ok=True)
    if args.dump:
        Handler.dump_dir = os.path.expanduser(args.dump)
        os.makedirs(Handler.dump_dir, exist_ok=True)
    server = http.server.ThreadingHTTPServer((host, int(port)), Handler)
    server.daemon_threads = True
    print(f"proxy {args.listen} -> {args.upstream}, log {Handler.log_path}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
