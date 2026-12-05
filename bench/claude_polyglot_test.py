"""Tests for claude_polyglot.py, stdlib only.

Usage:
    python3 -m unittest discover -s bench -p 'claude_*test.py'
"""

import argparse
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import claude_polyglot  # noqa: E402


def pi_args(**over):
    args = dict(pi_bin="pi", pi_provider="anthropic", pi_model="claude-test", model="claude-test",
                api_key_cmd="echo key", kind="anthropic", context=32768)
    args.update(over)
    return argparse.Namespace(**args)


class ClaudePolyglotTest(unittest.TestCase):
    def setUp(self):
        self.saved = claude_polyglot.PI_BASE_URL

    def tearDown(self):
        claude_polyglot.PI_BASE_URL = self.saved

    def test_pi_root_drops_v1_and_slashes(self):
        self.assertEqual(claude_polyglot.pi_root("https://gw.example/v1/"), "https://gw.example")
        self.assertEqual(claude_polyglot.pi_root("https://gw.example"), "https://gw.example")

    def test_flag_value_reads_both_forms_and_can_remove(self):
        argv = ["x", "--http-proxy", "http://p:1", "--upstream=https://gw", "--agent", "pi"]
        self.assertEqual(claude_polyglot.flag_value(argv, "--upstream"), "https://gw")
        self.assertEqual(claude_polyglot.flag_value(argv, "--http-proxy", remove=True), "http://p:1")
        self.assertEqual(argv, ["x", "--upstream=https://gw", "--agent", "pi"])
        self.assertIsNone(claude_polyglot.flag_value(argv, "--missing"))

    def test_built_in_provider_gets_the_gateway_base_url(self):
        claude_polyglot.PI_BASE_URL = "https://gw.example"
        with tempfile.TemporaryDirectory() as run_dir:
            agent = claude_polyglot.run_polyglot.PiAgent.__new__(claude_polyglot.run_polyglot.PiAgent)
            claude_polyglot.pi_init(agent, pi_args(), run_dir, "unused")
            with open(os.path.join(agent.agent_dir, "models.json")) as f:
                provider = json.load(f)["providers"]["anthropic"]
        self.assertEqual(provider["baseUrl"], "https://gw.example")
        self.assertEqual(provider["apiKey"], "$" + claude_polyglot.run_polyglot.KEY_ENV)

    def test_without_upstream_pi_keeps_its_default(self):
        claude_polyglot.PI_BASE_URL = None
        with tempfile.TemporaryDirectory() as run_dir:
            agent = claude_polyglot.run_polyglot.PiAgent.__new__(claude_polyglot.run_polyglot.PiAgent)
            claude_polyglot.pi_init(agent, pi_args(), run_dir, "unused")
            with open(os.path.join(agent.agent_dir, "models.json")) as f:
                provider = json.load(f)["providers"]["anthropic"]
        self.assertNotIn("baseUrl", provider)

    def test_gateway_without_a_key_command_is_refused(self):
        claude_polyglot.PI_BASE_URL = "https://gw.example"
        with tempfile.TemporaryDirectory() as run_dir:
            agent = claude_polyglot.run_polyglot.PiAgent.__new__(claude_polyglot.run_polyglot.PiAgent)
            with self.assertRaises(SystemExit):
                claude_polyglot.pi_init(agent, pi_args(api_key_cmd=None), run_dir, "unused")


if __name__ == "__main__":
    unittest.main()
