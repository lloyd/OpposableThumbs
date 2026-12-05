"""How fast an OpenAI-compatible server generates with N requests at once.

The hill climb (wip/20261205-hill-climb.md) runs many tasks at once to iterate faster, and
that only pays while the server's total output rate grows with the number of requests in
flight.  This sends N identical-shaped requests together, several rounds, and prints the
per-request and total generation rate for each N.

    python3 bench/throughput.py --base-url http://127.0.0.1:8080/v1 --model gemma-4-e4b --n 1,2,4,8
"""

import argparse
import concurrent.futures
import json
import time
import urllib.request

# About 1.5k prompt tokens of plain code-shaped text, so prompt processing is in the
# measurement the way it is in a real agent turn, and the answer runs to max_tokens.
FILLER = "\n".join(f"def f{i}(x):\n    return x * {i} + {i % 7}\n" for i in range(120))
PROMPT = FILLER + "\n\nExplain, function by function, what each of the functions above returns for x = 3."


def one(base_url, model, max_tokens, salt):
    body = {
        "model": model,
        "messages": [{"role": "user", "content": f"(request {salt})\n" + PROMPT}],
        "max_tokens": max_tokens,
        "temperature": 0,
        "stream": False,
    }
    req = urllib.request.Request(
        base_url.rstrip("/") + "/chat/completions",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    t0 = time.monotonic()
    with urllib.request.urlopen(req, timeout=600) as r:
        resp = json.load(r)
    return time.monotonic() - t0, resp.get("usage", {}).get("completion_tokens", 0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--n", default="1,2,4,8", help="comma-separated concurrency levels")
    ap.add_argument("--max-tokens", type=int, default=400)
    ap.add_argument("--rounds", type=int, default=2)
    args = ap.parse_args()
    print("n  rounds  total_tok  wall_s  total_tok_per_s  per_request_tok_per_s")
    salt = 0
    for n in [int(x) for x in args.n.split(",")]:
        tokens, wall, per = 0, 0.0, []
        for _ in range(args.rounds):
            t0 = time.monotonic()
            with concurrent.futures.ThreadPoolExecutor(n) as pool:
                futs = []
                for _ in range(n):
                    salt += 1
                    futs.append(pool.submit(one, args.base_url, args.model, args.max_tokens, salt))
                results = [f.result() for f in futs]
            wall += time.monotonic() - t0
            for s, c in results:
                tokens += c
                per.append(c / s if s else 0)
        print(f"{n:<2} {args.rounds:<7} {tokens:<10} {wall:<7.1f} {tokens / wall:<16.1f} {sum(per) / len(per):.1f}")


if __name__ == "__main__":
    main()
