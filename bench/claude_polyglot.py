"""run_polyglot.py for a Claude endpoint that Pi's built-in provider can't find by itself.

Usage:
    python3 bench/claude_polyglot.py run --agent pi --pi-bin <pi> \\
        --pi-provider anthropic --pi-model <model id> \\
        --upstream <gateway root> --api-key-cmd '<cmd that prints a key>' \\
        [--http-proxy <url>] --subset bench/polyglot_dev.txt
    python3 bench/claude_polyglot.py run --agent ot --no-proxy --kind anthropic \\
        --upstream <gateway root> --api-key-cmd '<cmd>' --model <model id> \\
        [--http-proxy <url>] --subset bench/polyglot_dev.txt

Everything else is run_polyglot.py, unchanged.  Two things differ:

--pi-provider keeps the provider's own base URL there, so Pi talks to the
vendor even when --upstream names a gateway.  Here a provider override
also sets its baseUrl to --upstream, which is what Pi's docs say routes a
built-in provider through a proxy while keeping its models, thinking
levels and request shape.  Without --upstream on the command line, Pi
keeps its default.

--http-proxy sets HTTPS_PROXY and HTTP_PROXY for the whole run, so both
agents reach an endpoint that only answers through a forward proxy the
same way, whatever the calling shell exports.  NO_PROXY keeps localhost
direct.
"""

import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import run_polyglot  # noqa: E402

_pi_init = run_polyglot.PiAgent.__init__

# The gateway root Pi's built-in provider should use, set by main().
PI_BASE_URL = None


def pi_root(upstream):
    """Pi's Anthropic client adds /v1/messages itself, so it wants the root."""
    root = upstream.rstrip("/")
    return root[: -len("/v1")] if root.endswith("/v1") else root


def pi_init(self, args, run_dir, base_url):
    _pi_init(self, args, run_dir, base_url)
    if not (args.pi_provider and PI_BASE_URL):
        return
    if self.agent_dir is None:
        # A provider with no key command reads Pi's stored login, which lives in
        # the default agent dir, so the override can't go in a dir of its own.
        raise SystemExit("--pi-provider with a gateway --upstream needs --api-key-cmd")
    path = os.path.join(self.agent_dir, "models.json")
    with open(path) as f:
        models = json.load(f)
    models["providers"].setdefault(args.pi_provider, {})["baseUrl"] = PI_BASE_URL
    with open(path, "w") as f:
        json.dump(models, f, indent=2)


def flag_value(argv, name, remove=False):
    """The value of `--name VALUE` or `--name=VALUE` in argv, optionally removing it."""
    for i, a in enumerate(argv):
        if a == name and i + 1 < len(argv):
            value = argv[i + 1]
            if remove:
                del argv[i : i + 2]
            return value
        if a.startswith(name + "="):
            if remove:
                del argv[i]
            return a.split("=", 1)[1]
    return None


def main(argv=None):
    global PI_BASE_URL
    argv = list(sys.argv if argv is None else argv)
    proxy = flag_value(argv, "--http-proxy", remove=True)
    if proxy:
        for var in ("HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"):
            os.environ[var] = proxy
        for var in ("NO_PROXY", "no_proxy"):
            os.environ[var] = ",".join(filter(None, [os.environ.get(var), "127.0.0.1,localhost,::1"]))
    upstream = flag_value(argv, "--upstream")
    PI_BASE_URL = pi_root(upstream) if upstream else None
    run_polyglot.PiAgent.__init__ = pi_init
    sys.argv = argv
    run_polyglot.main()


if __name__ == "__main__":
    main()
