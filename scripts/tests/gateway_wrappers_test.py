#!/usr/bin/env python3
"""Behavior tests for the OmniRoute interactive wrapper installer."""
import json
import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "scripts" / "install-gateway-wrappers.sh"


class GatewayWrappersTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.home = pathlib.Path(self.temp.name) / "home"
        self.bin = pathlib.Path(self.temp.name) / "bin"
        self.home.mkdir()
        self.bin.mkdir()
        self.capture = pathlib.Path(self.temp.name) / "capture.json"
        self._write(
            "augmentagent",
            """#!/bin/sh
if [ "$1" != gateway ] || [ "$2" != env ]; then exit 71; fi
case "$3" in
  --claude)
    printf '%s\\n' 'export ANTHROPIC_BASE_URL=http://127.0.0.1:20128' 'export ANTHROPIC_AUTH_TOKEN=synthetic-test-key' 'export ANTHROPIC_CUSTOM_HEADERS=x-omniroute-compression:\ off' 'export CLAUDE_CODE_MAX_RETRIES=2' 'unset ANTHROPIC_API_KEY' 'unset CLAUDE_CODE_OAUTH_TOKEN'
    ;;
  --codex)
    printf '%s\\n' 'export AUGMENTAGENT_ROUTER_API_KEY=synthetic-test-key' 'unset CODEX_API_KEY' 'gateway_args=( -c "model_provider=\\"augmentagent_router\\"" -c "model_providers.augmentagent_router.wire_api=\\"responses\\"" )'
    ;;
esac
""",
        )
        recorder = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["CAPTURE"], "w") as output:
    json.dump({"argv": sys.argv[1:], "env": dict(os.environ)}, output)
sys.exit(int(os.environ.get("NATIVE_EXIT", "0")))
"""
        self._write("claude", recorder)
        self._write("codex", recorder)
        self.env = os.environ | {
            "HOME": str(self.home),
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "CAPTURE": str(self.capture),
            "ANTHROPIC_API_KEY": "native-key",
            "CLAUDE_CODE_OAUTH_TOKEN": "native-token",
            "CODEX_API_KEY": "native-key",
        }
        subprocess.run([str(INSTALLER)], env=self.env, check=True)

    def tearDown(self):
        self.temp.cleanup()

    def _write(self, name, content):
        path = self.bin / name
        path.write_text(content)
        path.chmod(0o755)

    def run_wrapper(self, name, *args, **extra_env):
        result = subprocess.run(
            [str(self.home / ".local/bin" / name), *args],
            env=self.env | extra_env,
            capture_output=True,
            text=True,
        )
        captured = json.loads(self.capture.read_text()) if self.capture.exists() else None
        return result, captured

    def test_claude_wrapper_uses_gateway_contract_and_normalizes_models(self):
        result, captured = self.run_wrapper(
            "claude-omniroute", "--model", "claude-opus-test", "--model=cc/claude-haiku-test", "-p", "say hi"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(captured["argv"], ["--model", "cc/claude-opus-test", "--model=cc/claude-haiku-test", "-p", "say hi"])
        env = captured["env"]
        self.assertEqual(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:20128")
        self.assertEqual(env["ANTHROPIC_AUTH_TOKEN"], "synthetic-test-key")
        self.assertEqual(env["CLAUDE_CODE_MAX_RETRIES"], "2")
        self.assertNotIn("ANTHROPIC_API_KEY", env)
        self.assertNotIn("CLAUDE_CODE_OAUTH_TOKEN", env)

    def test_codex_wrapper_uses_contract_without_secret_in_source(self):
        result, captured = self.run_wrapper("codex-omniroute", "prompt")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(captured["argv"][:4], ["-c", 'model_provider="augmentagent_router"', "-c", 'model_providers.augmentagent_router.wire_api="responses"'])
        self.assertEqual(captured["env"]["AUGMENTAGENT_ROUTER_API_KEY"], "synthetic-test-key")
        self.assertNotIn("CODEX_API_KEY", captured["env"])
        self.assertNotIn("synthetic-test-key", (self.home / ".local/bin/codex-omniroute").read_text())

    def test_native_failure_is_returned(self):
        result, _ = self.run_wrapper("claude-omniroute", "-p", "fail", NATIVE_EXIT="23")
        self.assertEqual(result.returncode, 23)


if __name__ == "__main__":
    unittest.main()
