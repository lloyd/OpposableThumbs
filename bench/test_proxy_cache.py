"""Tests for the proxy's response cache, against a fake upstream.  Stdlib only.

Usage:
    python3 -m unittest discover -s bench -p 'test_*.py'
"""

import http.server
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import proxy  # noqa: E402

BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
STEP = 0.05


def events(text):
    return [
        {"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"role": "assistant"}}]},
        {"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {"content": text}}]},
        {"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
         "usage": {"prompt_tokens": 50, "completion_tokens": 3, "prompt_tokens_details": {"cached_tokens": 20}}},
    ]


class Fake(http.server.BaseHTTPRequestHandler):
    """Streams an answer that names the request, slowly enough to time.

    `mode` makes it misbehave: "500" fails, "cut" drops the stream before
    [DONE], "error" sends an error event.  Every request it gets is counted.
    """

    protocol_version = "HTTP/1.1"
    mode = "ok"

    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["content-length"])))
        with self.server.lock:
            self.server.calls.append(req)
            n = len(self.server.calls)
        if self.mode == "500":
            body = b'{"error": {"message": "busy"}}'
            self.send_response(500)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        text = f"answer {n} to {req['messages'][-1]['content']}"
        if not req.get("stream"):
            body = json.dumps({"choices": [{"message": {"content": text}}],
                               "usage": {"prompt_tokens": 9, "completion_tokens": 4}}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("x-upstream", "fake")
        self.send_header("connection", "close")
        self.end_headers()
        sent = events(text)
        if self.mode == "error":
            sent = sent[:1] + [{"error": {"message": "slot died"}}]
        for i, event in enumerate(sent):
            if self.mode == "cut" and i == 2:
                break
            self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
            self.wfile.flush()
            time.sleep(STEP)
        if self.mode == "ok":
            self.wfile.write(b"data: [DONE]\n\n")
        self.close_connection = True


def serve(handler):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    server.daemon_threads = True
    server.calls = []
    server.lock = threading.Lock()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def ask(content="hi", **fields):
    return {"model": "m", "stream": True, "temperature": 0,
            "stream_options": {"include_usage": True},
            "messages": [{"role": "user", "content": content}], **fields}


class CacheTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = os.path.join(self.tmp.name, "cache")
        self.log = os.path.join(self.tmp.name, "log.jsonl")
        self.fake_handler = type("F", (Fake,), {})
        self.upstream = serve(self.fake_handler)
        self.servers = [self.upstream]
        self.proxy = self.start_proxy()

    def start_proxy(self, mode="rw", cache=True):
        handler = type("H", (proxy.Handler,), {
            "upstream": urllib.parse.urlsplit(f"http://127.0.0.1:{self.upstream.server_port}"),
            "log_path": self.log,
            "cache": proxy.Cache(self.dir, mode) if cache else None,
        })
        if handler.cache:
            # The warnings are tested from the command line, where they belong.
            handler.cache.warned.update(("none", "hot"))
        server = serve(handler)
        server.handler = handler
        self.servers.append(server)
        return server

    def tearDown(self):
        for server in self.servers:
            server.shutdown()
            server.server_close()
        self.tmp.cleanup()

    def post(self, body, server=None, path="/v1/chat/completions"):
        server = server or self.proxy
        req = urllib.request.Request(
            f"http://127.0.0.1:{server.server_port}{path}",
            data=json.dumps(body).encode(), headers={"content-type": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.read(), r.headers.get("x-proxy-cache")

    def records(self):
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def stats(self, server=None):
        server = server or self.proxy
        with urllib.request.urlopen(f"http://127.0.0.1:{server.server_port}/stats", timeout=5) as r:
            return json.loads(r.read())

    def files(self):
        return sorted(os.path.join(d, f) for d, _, fs in os.walk(self.dir) for f in fs)

    def test_second_identical_request_replays_the_first(self):
        first, how1 = self.post(ask())
        second, how2 = self.post(ask())
        self.assertEqual((how1, how2), ("miss", "hit"))
        self.assertEqual(first, second)
        self.assertIn(b"answer 1 to hi", second)
        self.assertEqual(len(self.upstream.calls), 1)
        miss, hit = self.records()
        self.assertEqual((miss["cache_hit"], hit["cache_hit"]), (False, True))
        self.assertEqual(miss["cache_key"], hit["cache_key"])
        for k in ("duration_s", "ttft_s", "prompt_tokens", "completion_tokens", "cached_tokens", "resp_bytes"):
            self.assertEqual(hit[k], miss[k], k)
        self.assertEqual((hit["prompt_tokens"], hit["completion_tokens"]), (50, 3))
        # The original took four steps of the fake's pacing; the replay doesn't wait.
        self.assertGreater(hit["duration_s"], 3 * STEP)
        self.assertLess(hit["replay_s"], STEP)
        self.assertLessEqual(hit["start_ts"], hit["ts"])
        self.assertNotIn("replay_s", miss)

    def test_task_temp_dirs_share_a_key_and_swap_on_replay(self):
        # The fake echoes the prompt, so the stored answer names the first run's dir.
        first, how1 = self.post(ask("cwd /tmp/ot-polyglot-aaaa1111"))
        second, how2 = self.post(ask("cwd /tmp/ot-polyglot-bbbb2222"))
        self.assertEqual((how1, how2), ("miss", "hit"))
        self.assertIn(b"ot-polyglot-aaaa1111", first)
        self.assertIn(b"answer 1 to cwd /tmp/ot-polyglot-bbbb2222", second)
        self.assertNotIn(b"aaaa1111", second)
        self.assertEqual(len(self.upstream.calls), 1)

    def test_test_runner_durations_share_a_key(self):
        _, how1 = self.post(ask("1 failed in 0.09s"))
        _, how2 = self.post(ask("1 failed in 0.06s"))
        _, how3 = self.post(ask("2 failed in 0.06s"))
        self.assertEqual((how1, how2, how3), ("miss", "hit", "miss"))

    def test_replay_keeps_status_and_headers(self):
        self.post(ask())
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.proxy.server_port}/v1/chat/completions",
            data=json.dumps(ask()).encode(), headers={"content-type": "application/json"})
        with urllib.request.urlopen(req, timeout=10) as r:
            self.assertEqual(r.status, 200)
            self.assertEqual(r.headers["content-type"], "text/event-stream")
            self.assertEqual(r.headers["x-upstream"], "fake")
            self.assertIsNone(r.headers.get("content-length"))

    def test_concurrent_identical_requests_ask_the_server_once(self):
        results = [None] * 4

        def go(i):
            results[i] = self.post(ask("same"))

        threads = [threading.Thread(target=go, args=(i,)) for i in range(4)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(len(self.upstream.calls), 1)
        self.assertEqual(len({body for body, _ in results}), 1)
        self.assertEqual(sorted(how for _, how in results), ["hit", "hit", "hit", "miss"])
        stats = self.stats()
        self.assertEqual((stats["hits"], stats["misses"], stats["stores"]), (3, 1, 1))

    def test_two_proxies_sharing_a_directory_race_safely(self):
        other = self.start_proxy()
        results = {}

        def go(name, server):
            results[name] = self.post(ask("race"), server=server)

        threads = [threading.Thread(target=go, args=(n, s)) for n, s in (("a", self.proxy), ("b", other))]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        # Separate processes can't wait on each other, so both ask the server.
        self.assertEqual(len(self.upstream.calls), 2)
        self.assertEqual([results["a"][1], results["b"][1]], ["miss", "miss"])
        (stored,) = self.files()
        self.assertFalse(os.path.basename(stored).startswith(".tmp-"))
        # The first answer stored stays the answer, for both proxies.
        third, how = self.post(ask("race"))
        fourth, _ = self.post(ask("race"), server=other)
        self.assertEqual(how, "hit")
        self.assertEqual(third, fourth)
        self.assertIn(third, (results["a"][0], results["b"][0]))
        self.assertEqual(self.stats()["stores"] + self.stats(other)["stores"], 1)

    def test_key_ignores_bookkeeping_and_tool_call_ids(self):
        def turn(call_id, **fields):
            return ask(messages=[
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": None, "tool_calls": [
                    {"id": call_id, "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": call_id, "content": "ok"},
            ], **fields)

        self.post(turn("aaa"))
        self.post(turn("zzz", user="u1", metadata={"run": 2}, id_slot=3, cache_prompt=True, seed=7))
        self.assertEqual(len(self.upstream.calls), 1)
        # A seed matters once sampling is random, and so does the content.
        self.post(turn("zzz", seed=7, temperature=0.7))
        self.post(ask("different"))
        self.assertEqual(len(self.upstream.calls), 3)

    def test_ids_are_renamed_by_position_not_value(self):
        def two(first, second):
            return {"messages": [
                {"role": "assistant", "tool_calls": [{"id": first}, {"id": second}]},
                {"role": "tool", "tool_call_id": first, "content": "1"},
                {"role": "tool", "tool_call_id": second, "content": "2"},
            ]}

        key = proxy.cache_key
        self.assertEqual(key("/v1/chat/completions", two("x", "y")), key("/v1/chat/completions", two("p", "q")))
        # Answers swapped between the two calls are a different conversation.
        swapped = two("x", "y")
        swapped["messages"][1]["tool_call_id"], swapped["messages"][2]["tool_call_id"] = "y", "x"
        self.assertNotEqual(key("/v1/chat/completions", two("x", "y")), key("/v1/chat/completions", swapped))

    def test_key_keeps_fields_that_change_the_bytes(self):
        key = proxy.cache_key
        base = ask()
        self.assertNotEqual(key("/v1/chat/completions", base),
                            key("/v1/chat/completions", {**base, "stream_options": None}))
        self.assertNotEqual(key("/v1/chat/completions", base), key("/v1/chat/completions", {**base, "stream": False}))
        self.assertNotEqual(key("/v1/chat/completions", base), key("/v1/chat/completions", {**base, "max_tokens": 9}))
        self.assertEqual(key("/v1/chat/completions", base),
                         key("/v1/chat/completions", dict(reversed(list(base.items())))))

    def test_whole_json_response_is_cached(self):
        first, _ = self.post(ask(stream=False))
        second, how = self.post(ask(stream=False))
        self.assertEqual((first, how), (second, "hit"))
        self.assertEqual(json.loads(second)["choices"][0]["message"]["content"], "answer 1 to hi")
        self.assertEqual(self.records()[1]["completion_tokens"], 4)

    def test_failed_or_unfinished_responses_are_not_stored(self):
        for mode in ("500", "cut", "error"):
            with self.subTest(mode=mode):
                self.fake_handler.mode = mode
                try:
                    self.post(ask(mode))
                except urllib.error.HTTPError as e:
                    self.assertEqual(e.code, 500)
                self.fake_handler.mode = "ok"
                _, how = self.post(ask(mode))
                self.assertEqual(how, "miss")
        self.assertEqual(self.stats()["stores"], 3)
        self.assertEqual(len(self.upstream.calls), 6)

    def test_truncated_file_is_a_miss(self):
        self.post(ask())
        (stored,) = self.files()
        with open(stored, "r+b") as f:
            f.truncate(os.path.getsize(stored) - 5)
        _, how = self.post(ask())
        self.assertEqual(how, "miss")
        self.assertEqual(len(self.upstream.calls), 2)

    def test_read_only_mode_replays_but_never_writes(self):
        ro = self.start_proxy(mode="ro")
        _, how = self.post(ask("fresh"), server=ro)
        self.assertEqual(how, "miss")
        self.assertEqual(self.files(), [])
        self.post(ask("warm"))
        _, how = self.post(ask("warm"), server=ro)
        self.assertEqual(how, "hit")

    def test_off_mode_and_no_cache_log_as_before(self):
        for server in (self.start_proxy(mode="off"), self.start_proxy(cache=False)):
            _, how = self.post(ask(), server=server)
            self.assertIsNone(how)
        for rec in self.records():
            self.assertNotIn("cache_hit", rec)
        self.assertEqual(self.files(), [])
        self.assertEqual(len(self.upstream.calls), 2)

    def test_other_paths_pass_through_uncached(self):
        self.post(ask(), path="/v1/messages")
        self.post(ask(), path="/v1/messages")
        self.assertEqual(len(self.upstream.calls), 2)
        self.assertNotIn("cache_hit", self.records()[0])

    def test_stats_count_hits_misses_bytes_and_hot_requests(self):
        self.post(ask())
        body, _ = self.post(ask())
        self.post(ask("warm", temperature=0.8))
        stats = self.stats()
        self.assertEqual((stats["mode"], stats["hits"], stats["misses"], stats["stores"]), ("rw", 1, 2, 2))
        self.assertEqual(stats["hit_bytes"], len(body))
        self.assertGreater(stats["miss_bytes"], len(body))
        self.assertEqual(stats["hot"], 1)
        self.assertGreater(stats["saved_s"], 3 * STEP)
        # A stats call is answered by the proxy and isn't a model call.
        self.assertEqual(len(self.records()), 3)


class CommandLineTest(unittest.TestCase):
    def test_a_cache_mode_needs_a_directory(self):
        out = subprocess.run([sys.executable, "-I", os.path.join(BENCH_DIR, "proxy.py"), "--cache-mode", "ro"],
                             capture_output=True, text=True, timeout=30)
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("needs --cache", out.stderr)

    def test_summary_prints_when_stopped(self):
        with tempfile.TemporaryDirectory() as d:
            upstream = serve(type("F", (Fake,), {}))
            with socket.socket() as s:
                s.bind(("127.0.0.1", 0))
                port = s.getsockname()[1]
            proc = subprocess.Popen(
                [sys.executable, "-I", os.path.join(BENCH_DIR, "proxy.py"), "--listen", f"127.0.0.1:{port}",
                 "--upstream", f"http://127.0.0.1:{upstream.server_port}", "--log", os.path.join(d, "log.jsonl"),
                 "--cache", os.path.join(d, "cache")],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            try:
                deadline = time.monotonic() + 10
                while True:
                    try:
                        socket.create_connection(("127.0.0.1", port), timeout=1).close()
                        break
                    except OSError:
                        if time.monotonic() > deadline:
                            raise
                        time.sleep(0.05)
                for _ in range(2):
                    req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/chat/completions",
                                                 data=json.dumps(ask(temperature=None)).encode())
                    urllib.request.urlopen(req, timeout=10).read()
            finally:
                proc.terminate()
                out, err = proc.communicate(timeout=10)
                upstream.shutdown()
                upstream.server_close()
            summary = json.loads(out.strip().splitlines()[-1].removeprefix("proxy cache "))
            self.assertEqual((summary["hits"], summary["misses"]), (1, 1))
            self.assertEqual(err.count("no temperature"), 1)


if __name__ == "__main__":
    unittest.main()
