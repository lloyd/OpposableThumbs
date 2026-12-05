"""Harbor agent that runs a thumbs turn inside a Terminal-Bench 2.0 task.

Untested: Harbor runs every task in Docker, and the machine this was written
on has none.  It follows Harbor's BaseAgent interface (name, version, setup,
run) as published in github.com/laude-institute/harbor at 88861296.

Usage, with a Linux `thumbs` build for the task image's architecture and a
model endpoint the container can reach (bench/proxy.py on the host, so
tokens are measured the same way as the Polyglot runs):

    pip install harbor
    python3 bench/proxy.py --listen 0.0.0.0:8090 --upstream http://127.0.0.1:8080
    PYTHONPATH=bench harbor run -d terminal-bench@2.0 \\
        --agent harbor_agent:Thumbs --model gemma-4-e4b \\
        --ak thumbs_bin=target/x86_64-unknown-linux-musl/release/thumbs \\
        --ak base_url=http://host.docker.internal:8090/v1

Each task's instruction becomes the prompt.  Harbor's `exec` runs a command
in the container to completion and gives no stdin, so the host can't hold a
node's stdio open.  Instead the Python driver (bench/python/opposablethumbs)
is copied in beside the binary and runs the turn there: it talks to
`thumbs node --stdio`, cancels the turn cleanly at the timeout, and writes
every protocol line to the trial's agent log.  Images without python3 fall
back to `thumbs run --json`.  Either way the host reads the log back with
the same driver's `TurnResult.from_events`, so token counts are computed
the same way as every other driver run.  `--ak driver=false` forces the
fallback.
"""

import json
import os
import shlex
import sys
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

DRIVER_DIR = Path(__file__).resolve().parent / "python"
sys.path.insert(0, str(DRIVER_DIR))

from opposablethumbs import TurnResult  # noqa: E402

REMOTE_BIN = "/installed-agent/thumbs"
REMOTE_PY = "/installed-agent/python"
REMOTE_LOG = "/logs/agent/thumbs.jsonl"
REMOTE_RESULT = "/logs/agent/thumbs-result.json"


class Thumbs(BaseAgent):
    def __init__(
        self,
        logs_dir: Path,
        model_name: str | None = None,
        thumbs_bin: str | None = None,
        base_url: str | None = None,
        timeout_sec: int = 1800,
        driver: str | bool = True,
        *args,
        **kwargs,
    ):
        super().__init__(logs_dir, model_name, *args, **kwargs)
        self.thumbs_bin = thumbs_bin or os.environ.get("THUMBS_BIN", "thumbs")
        self.base_url = base_url or os.environ.get("THUMBS_BASE_URL", "http://host.docker.internal:8090/v1")
        self.timeout_sec = int(timeout_sec)
        # Harbor passes --ak values as strings.
        self.want_driver = str(driver).lower() not in ("false", "0", "no")
        self.use_driver = False

    @staticmethod
    def name() -> str:
        return "thumbs"

    def version(self) -> str | None:
        return os.environ.get("THUMBS_VERSION")

    async def setup(self, environment: BaseEnvironment) -> None:
        await environment.exec(command="mkdir -p /installed-agent /logs/agent", user="root")
        await environment.upload_file(self.thumbs_bin, REMOTE_BIN)
        await environment.exec(command=f"chmod 755 {REMOTE_BIN}", user="root")
        if self.want_driver:
            probe = await environment.exec(command="command -v python3")
            if probe.return_code == 0:
                await environment.upload_dir(str(DRIVER_DIR / "opposablethumbs"), f"{REMOTE_PY}/opposablethumbs")
                self.use_driver = True

    def command(self, instruction: str) -> str:
        """The shell command that runs the turn in the container."""
        # Harbor model names carry a provider prefix ("openai/gemma-4-e4b"); the endpoint wants the bare id.
        model = (self.model_name or "gemma-4-e4b").split("/", 1)[-1]
        if self.use_driver:
            # The driver cancels at its own timeout and still writes a result, so it gets a minute less than Harbor.
            timeout = max(self.timeout_sec - 60, 60)
            return (
                f"PYTHONPATH={REMOTE_PY} python3 -m opposablethumbs run --cwd \"$PWD\""
                f" --thumbs-bin {REMOTE_BIN} --base-url {shlex.quote(self.base_url)} --model {shlex.quote(model)}"
                f" --timeout {timeout} --transcript {REMOTE_LOG}"
                f" {shlex.quote(instruction)} > {REMOTE_RESULT} 2>/logs/agent/thumbs-stderr.txt"
            )
        return (
            f'{REMOTE_BIN} run --cwd "$PWD" --json'
            f" --base-url {shlex.quote(self.base_url)} --model {shlex.quote(model)}"
            f" {shlex.quote(instruction)} > {REMOTE_LOG} 2>&1"
        )

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        result = await environment.exec(command=self.command(instruction), timeout_sec=self.timeout_sec)
        context.metadata = {
            **(context.metadata or {}),
            "thumbs_exit": result.return_code,
            "thumbs_driver": self.use_driver,
        }
        self.populate_context_post_run(context)

    def populate_context_post_run(self, context: AgentContext) -> None:
        log = self.logs_dir / "thumbs.jsonl"
        if not log.exists():
            return
        events = []
        for line in log.read_text(errors="replace").splitlines():
            try:
                events.append(json.loads(line))
            except ValueError:
                continue
        turn = TurnResult.from_events(events)
        context.n_input_tokens = turn.tokens_in
        context.n_output_tokens = turn.tokens_out
        context.n_cache_tokens = turn.cached
        context.metadata = {**(context.metadata or {}), "thumbs_turn": turn.to_dict()}
