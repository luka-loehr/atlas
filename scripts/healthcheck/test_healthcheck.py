import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class HealthTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = dict(os.environ, HOME=temp.name, PATH=f"{temp.name}:/usr/bin:/bin",
                        ATLAS_REPO=temp.name, ATLAS_HEALTH_DIR=temp.name,
                        ATLAS_HEALTH_RETRIES="1", ATLAS_RENDER_RUNTIME=temp.name)
        for name, body in {
            "cargo": "exit 0",
            "curl": 'case "$*" in *8786*) exit 7 ;; *) echo 200 ;; esac',
            "docker": "echo running/healthy",
            "stat": 'echo "$(($(date +%s) - ${AGE:-0}))"',
            "systemctl": 'case "$1" in is-active) exit "${DOWN:-0}" ;; *) echo "${ML:-inactive}" ;; esac',
        }.items():
            f = self.root / name
            f.write_text("#!/bin/sh\n" + body + "\n")
            f.chmod(0o700)

    def check(self, expected, **settings):
        script = Path(__file__).with_name("healthcheck.sh")
        result = subprocess.run(["bash", script], env={**self.env, **settings},
                                text=True, capture_output=True)
        self.assertEqual(result.returncode, 0 if expected else 1, result.stdout + result.stderr)
        report = json.loads((self.root / "status.json").read_text())
        self.assertEqual(report["ok"], expected)
        ml = next(c for c in report["checks"] if c["name"] == "ml-http")
        self.assertEqual(ml["ok"], expected)
        self.assertEqual("GPU leased" in ml["detail"], expected)

    def test_only_live_lease_can_explain_unavailable_ml(self):
        self.check(False)
        (self.root / "ml.lease").touch()
        self.check(True)
        self.check(False, AGE="90")
        self.check(False, DOWN="1")
        self.check(False, ML="failed")
        self.check(False, ML="active")


if __name__ == "__main__":
    unittest.main()
