"""Offline tests for bench/harbor_agent.py.

Harbor isn't installed here and needs Docker, so these stub its three
imports and stand in for a task container with a temp dir: remote paths are
rewritten under it, `exec` runs the command with bash, and the thumbs
binary is tests/fake_node.py behind a shebang.

Usage:
    python3 -m unittest discover -s bench/python/tests -p test_harbor_agent.py -v
"""

import asyncio
import json
import os
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent.parent


class BaseAgent:
    def __init__(self, logs_dir, model_name=None, *args, **kwargs):
        self.logs_dir = Path(logs_dir)
        self.model_name = model_name


class AgentContext:
    def __init__(self):
        self.metadata = None
        self.n_input_tokens = self.n_output_tokens = self.n_cache_tokens = None


def stub_harbor():
    for name, attrs in {
        "harbor": {}, "harbor.agents": {}, "harbor.environments": {}, "harbor.models": {},
        "harbor.models.agent": {},
        "harbor.agents.base": {"BaseAgent": BaseAgent},
        "harbor.environments.base": {"BaseEnvironment": object},
        "harbor.models.agent.context": {"AgentContext": AgentContext},
    }.items():
        mod = sys.modules.setdefault(name, types.ModuleType(name))
        for k, v in attrs.items():
            setattr(mod, k, v)


stub_harbor()
sys.path.insert(0, str(BENCH))
import harbor_agent  # noqa: E402


class Result:
    def __init__(self, code, stdout):
        self.return_code, self.stdout = code, stdout


class FakeContainer:
    """Maps /installed-agent and /logs/agent under a temp root and runs commands there."""

    def __init__(self, root, logs_dir, python3=True):
        self.root, self.work = Path(root), Path(root) / "app"
        self.work.mkdir()
        self.map = {"/installed-agent": str(self.root / "installed-agent"), "/logs/agent": str(logs_dir)}
        self.python3 = python3
        self.commands = []

    def local(self, text):
        for remote, here in self.map.items():
            text = text.replace(remote, here)
        return text

    async def exec(self, command, timeout_sec=None, user=None):
        self.commands.append(command)
        if command == "command -v python3" and not self.python3:
            return Result(1, "")
        env = {**os.environ, "PATH": os.path.dirname(sys.executable) + os.pathsep + os.environ["PATH"]}
        r = subprocess.run(["bash", "-c", self.local(command)], cwd=self.work, capture_output=True, text=True,
                           timeout=timeout_sec, env=env)
        return Result(r.returncode, r.stdout)

    async def upload_file(self, source, target):
        shutil.copy(source, self.local(target))

    async def upload_dir(self, source, target):
        shutil.copytree(source, self.local(target))


class HarborAgentTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.logs = root / "logs"
        self.logs.mkdir()
        self.thumbs = root / "thumbs"
        self.thumbs.write_text(f"#!{sys.executable} -I\n" + (HERE / "fake_node.py").read_text())
        self.thumbs.chmod(0o755)
        self.box = root / "box"
        self.box.mkdir()

    def tearDown(self):
        self.tmp.cleanup()

    def test_driver_runs_the_turn_and_fills_the_context(self):
        env = FakeContainer(self.box, self.logs)
        agent = harbor_agent.Thumbs(self.logs, model_name="openai/gemma-4-e4b", thumbs_bin=str(self.thumbs),
                                    base_url="http://host:8090/v1", timeout_sec=120)
        ctx = AgentContext()
        asyncio.run(agent.setup(env))
        self.assertTrue(agent.use_driver)
        asyncio.run(agent.run("write done.txt ok", env, ctx))
        self.assertEqual((env.work / "done.txt").read_text(), "ok")
        self.assertEqual(ctx.metadata["thumbs_exit"], 0, (self.logs / "thumbs-stderr.txt").read_text())
        self.assertEqual((ctx.n_input_tokens, ctx.n_output_tokens, ctx.n_cache_tokens), (200, 20, 160))
        self.assertEqual(ctx.metadata["thumbs_turn"]["tool_calls"], 1)
        result = json.loads((self.logs / "thumbs-result.json").read_text())
        self.assertEqual((result["reason"], result["text"]), ("done", "wrote done.txt"))
        self.assertIn("--model gemma-4-e4b", env.commands[-1])

    def test_no_python_falls_back_to_thumbs_run(self):
        env = FakeContainer(self.box, self.logs, python3=False)
        agent = harbor_agent.Thumbs(self.logs, thumbs_bin=str(self.thumbs))
        asyncio.run(agent.setup(env))
        self.assertFalse(agent.use_driver)
        self.assertTrue(agent.command("hi").startswith("/installed-agent/thumbs run --cwd"))

    def test_driver_false_skips_the_probe(self):
        env = FakeContainer(self.box, self.logs)
        agent = harbor_agent.Thumbs(self.logs, thumbs_bin=str(self.thumbs), driver="false")
        asyncio.run(agent.setup(env))
        self.assertFalse(agent.use_driver)
        self.assertNotIn("command -v python3", env.commands)

    def test_bare_trace_lines_parse_too(self):
        lines = [{"seq": 1, "s": "a", "kind": "model.called", "tokens_in": 9, "tokens_out": 4, "cached": 2},
                 {"seq": 2, "s": "a", "kind": "turn.ended", "reason": "done", "ms": 1, "steps": 1,
                  "tokens_in": 9, "tokens_out": 4, "cached": 2}]
        (self.logs / "thumbs.jsonl").write_text("".join(json.dumps(x) + "\n" for x in lines) + "not json\n")
        ctx = AgentContext()
        harbor_agent.Thumbs(self.logs).populate_context_post_run(ctx)
        self.assertEqual((ctx.n_input_tokens, ctx.n_output_tokens, ctx.n_cache_tokens), (9, 4, 2))


if __name__ == "__main__":
    unittest.main()
