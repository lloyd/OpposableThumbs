"""Tests for the bench scripts, stdlib only.

Usage:
    python3 -m unittest discover -s bench -p 'test_*.py'
"""

import http.server
import json
import os
import sys
import tempfile
import threading
import time
import unittest
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import proxy  # noqa: E402
import run_polyglot  # noqa: E402

SSE = [
    {"choices": [{"index": 0, "delta": {"role": "assistant"}}]},
    {"choices": [{"index": 0, "delta": {"content": "hi"}}]},
    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
     "usage": {"prompt_tokens": 40, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 32}}},
]
WHOLE = {"choices": [{"message": {"content": "hi"}}], "timings": {"prompt_n": 8, "cache_n": 30, "predicted_n": 3}}


class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if req.get("stream"):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("connection", "close")
            self.end_headers()
            for event in SSE:
                self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
                self.wfile.flush()
                time.sleep(0.05)
            self.wfile.write(b"data: [DONE]\n\n")
            self.close_connection = True
        else:
            body = json.dumps(WHOLE).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)


def serve(handler):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class ProxyTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.log = os.path.join(self.tmp.name, "log.jsonl")
        self.upstream = serve(Upstream)
        handler = type("H", (proxy.Handler,), {
            "upstream": proxy.urllib.parse.urlsplit(f"http://127.0.0.1:{self.upstream.server_port}"),
            "log_path": self.log,
        })
        self.proxy = serve(handler)

    def tearDown(self):
        self.proxy.shutdown()
        self.upstream.shutdown()
        self.tmp.cleanup()

    def post(self, body):
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.proxy.server_port}/v1/chat/completions",
            data=json.dumps(body).encode(), headers={"content-type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.read()

    def records(self):
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def test_stream_passes_through_and_records_usage(self):
        tool = {"type": "function", "function": {"name": "bash", "parameters": {}}}
        out = self.post({"model": "m", "stream": True, "messages": [{"role": "user", "content": "x"}], "tools": [tool]})
        self.assertEqual(out.count(b"data: "), len(SSE) + 1)
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (40, 2, 32))
        self.assertEqual((rec["n_tools"], rec["n_messages"], rec["stream"]), (1, 1, True))
        self.assertGreater(rec["ttft_s"], 0.04)
        self.assertGreater(rec["duration_s"], rec["ttft_s"])
        self.assertLessEqual(rec["start_ts"], rec["ts"])

    def test_whole_response_falls_back_to_timings(self):
        self.assertEqual(json.loads(self.post({"model": "m", "messages": []})), WHOLE)
        (rec,) = self.records()
        self.assertEqual((rec["prompt_tokens"], rec["completion_tokens"], rec["cached_tokens"]), (38, 3, 30))
        self.assertEqual(rec["n_tools"], 0)


class RunnerTest(unittest.TestCase):
    def test_subset_file_is_the_pick(self):
        repo = os.path.expanduser("~/dev/ot-bench/polyglot-benchmark")
        if not os.path.isdir(repo):
            self.skipTest("polyglot-benchmark not cloned")
        subset = os.path.join(os.path.dirname(os.path.abspath(__file__)), "polyglot_subset.txt")
        self.assertEqual(run_polyglot.load_subset(subset), run_polyglot.make_subset(repo))

    def test_clip_keeps_head_and_tail(self):
        text = "\n".join(str(i) for i in range(500))
        lines = run_polyglot.clip(text).splitlines()
        self.assertEqual(lines[0], "0")
        self.assertEqual(lines[-1], "499")
        self.assertEqual(len(lines), 151)
        self.assertEqual(run_polyglot.clip("a\nb"), "a\nb")

    def test_run_measured_counts_cpu_and_kills_on_timeout(self):
        with tempfile.TemporaryDirectory() as d:
            burn = [sys.executable, "-c", "import time\nt=time.time()\nwhile time.time()-t<0.5: pass"]
            stats = run_polyglot.run_measured(burn, d, dict(os.environ), 30, os.path.join(d, "a"))
            self.assertEqual(stats["exit"], 0)
            self.assertFalse(stats["timed_out"])
            self.assertGreater(stats["cpu_s"], 0.3)
            self.assertGreater(stats["peak_rss_mb"], 1)
            sleep = [sys.executable, "-c", "import time; time.sleep(30)"]
            stats = run_polyglot.run_measured(sleep, d, dict(os.environ), 0.5, os.path.join(d, "b"))
            self.assertTrue(stats["timed_out"])
            self.assertLess(stats["wall_s"], 5)

    def test_summary_counts_passes(self):
        row = {"lang": "python", "pass@1": False, "pass@2": True, "wall_s": 10, "prompt_tokens": 100,
               "completion_tokens": 10, "requests": 3, "cpu_s": 1.0, "peak_rss_mb": 200, "timed_out": False}
        table = run_polyglot.summary([row, {**row, "pass@2": False}])
        self.assertIn("| all | 2 | 0 (0%) | 1 (50%) |", table)


if __name__ == "__main__":
    unittest.main()
