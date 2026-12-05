"""Harbor agent that runs `thumbs run` inside a Terminal-Bench 2.0 task.

Untested: Harbor runs every task in Docker, and the machine this was written
on has none.  It follows Harbor's BaseAgent interface (name, version, setup,
run) as published in github.com/laude-institute/harbor at 88861296.

Usage, with a Linux `thumbs` build for the task image's architecture and a
model endpoint the container can reach (bench/proxy.py on the host, so
tokens are measured the same way as the Polyglot runs):

    pip install harbor
    python3 bench/proxy.py --listen 0.0.0.0:8090 --upstream http://127.0.0.1:8080
    PYTHONPATH=bench harbor run -d terminal-bench@2.0 \
        --agent harbor_agent:Thumbs --model gemma-4-e4b \
        --ak thumbs_bin=target/x86_64-unknown-linux-musl/release/thumbs \
        --ak base_url=http://host.docker.internal:8090/v1

Each task's instruction becomes the prompt.  `thumbs run --json` prints one
event per line, and the run's events land in the trial's agent log dir, so
Harbor keeps the trace beside its own verifier output.
"""

import json
import os
import shlex
from pathlib import Path

from harbor.agents.base import BaseAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

REMOTE_BIN = "/installed-agent/thumbs"
REMOTE_LOG = "/logs/agent/thumbs.jsonl"


class Thumbs(BaseAgent):
    def __init__(
        self,
        logs_dir: Path,
        model_name: str | None = None,
        thumbs_bin: str | None = None,
        base_url: str | None = None,
        timeout_sec: int = 1800,
        *args,
        **kwargs,
    ):
        super().__init__(logs_dir, model_name, *args, **kwargs)
        self.thumbs_bin = thumbs_bin or os.environ.get("THUMBS_BIN", "thumbs")
        self.base_url = base_url or os.environ.get("THUMBS_BASE_URL", "http://host.docker.internal:8090/v1")
        self.timeout_sec = int(timeout_sec)

    @staticmethod
    def name() -> str:
        return "thumbs"

    def version(self) -> str | None:
        return os.environ.get("THUMBS_VERSION")

    async def setup(self, environment: BaseEnvironment) -> None:
        await environment.exec(command="mkdir -p /installed-agent /logs/agent", user="root")
        await environment.upload_file(self.thumbs_bin, REMOTE_BIN)
        await environment.exec(command=f"chmod 755 {REMOTE_BIN}", user="root")

    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        # Harbor model names carry a provider prefix ("openai/gemma-4-e4b"); the endpoint wants the bare id.
        model = (self.model_name or "gemma-4-e4b").split("/", 1)[-1]
        command = (
            f'{REMOTE_BIN} run --cwd "$PWD" --json'
            f" --base-url {shlex.quote(self.base_url)} --model {shlex.quote(model)}"
            f" {shlex.quote(instruction)} > {REMOTE_LOG} 2>&1"
        )
        result = await environment.exec(command=command, timeout_sec=self.timeout_sec)
        context.metadata = {**(context.metadata or {}), "thumbs_exit": result.return_code}
        self.populate_context_post_run(context)

    def populate_context_post_run(self, context: AgentContext) -> None:
        log = self.logs_dir / "thumbs.jsonl"
        if not log.exists():
            return
        tokens_in = tokens_out = cached = 0
        for line in log.read_text(errors="replace").splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            # A bare trace event and a protocol `event` message both carry `kind` at the top level.
            if isinstance(event, dict) and event.get("kind") == "model.called":
                tokens_in += event.get("tokens_in", 0)
                tokens_out += event.get("tokens_out", 0)
                cached += event.get("cached", 0)
        context.n_input_tokens = tokens_in
        context.n_output_tokens = tokens_out
        context.n_cache_tokens = cached
