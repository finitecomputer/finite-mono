"""The Runtime image's cloudflared and ngrok explain the rule and fail (FIN-979)."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
STUB = REPO_ROOT / "containers" / "agent" / "tunnel-not-allowed.sh"


class TunnelStubTest(unittest.TestCase):
    def run_as(self, name: str) -> subprocess.CompletedProcess[str]:
        # The image installs the stub under each name, so $0 is that name.
        with tempfile.TemporaryDirectory() as directory:
            command = Path(directory) / name
            command.write_bytes(STUB.read_bytes())
            command.chmod(0o755)
            return subprocess.run(
                [str(command), "tunnel", "--url", "http://localhost:8080"],
                capture_output=True,
                text=True,
                env={"PATH": os.environ["PATH"]},
                timeout=10,
            )

    def test_each_name_fails_and_explains_the_rule(self) -> None:
        for name in ("cloudflared", "ngrok"):
            with self.subTest(name=name):
                result = self.run_as(name)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, "")
                lines = result.stderr.splitlines()
                self.assertEqual(
                    lines[0],
                    f"{name} is not available on this computer: "
                    "tunnels and port forwarding are not allowed here.",
                )
                self.assertIn("publish it with Finite Sites", result.stderr)
                self.assertIn("suggest hosting it elsewhere", result.stderr)

    def test_the_repository_copy_is_executable(self) -> None:
        self.assertTrue(os.access(STUB, os.X_OK))


if __name__ == "__main__":
    unittest.main()
