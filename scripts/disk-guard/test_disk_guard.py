"""Fake measurements only. No mounts, root permissions or fill files needed."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class GuardTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = dict(os.environ, PATH=f"{self.root}:/usr/bin:/bin",
                        DISK_GUARD_STATE_DIR=temp.name, DISK_GUARD_POOLS="/jobs:/bulk",
                        DISK_GUARD_MOUNT="/")
        for name, body in {
            "mountpoint": 'test "$3" != /missing',
            "mv": 'exec /bin/mv -f "$2" "$3"',
            "df": """case "$4" in
                /) echo '200000000000 100000000000 100000000000' ;;
                /jobs) echo '100 96 4' ;;
                /bulk) echo '100 10 90' ;;
                /broken) exit 1 ;;
                *) exit 2 ;;
            esac""",
        }.items():
            f = self.root / name
            f.write_text("#!/bin/sh\n" + body + "\n")
            f.chmod(0o700)

    def invoke(self, *args, rc=0):
        result = subprocess.run(["bash", Path(__file__).with_name("disk-guard.sh"), *args],
                                text=True, capture_output=True, env=self.env)
        self.assertEqual(result.returncode, rc, result.stderr)
        return result

    def test_isolated_measurements(self):
        report = json.loads(self.invoke("--json").stdout)
        self.assertEqual((report["level"], report["primary_level"]), ("emergency", "ok"))
        self.assertEqual(report["free_gib"], 93)
        self.assertEqual([p["percent_used"] for p in report["pools"]], [96, 10])
        self.assertIn("/jobs", self.invoke("--status").stdout)
        self.invoke("--require-free")
        state = self.root / "disk-guard.state"
        self.assertFalse(state.exists())
        self.assertIn("escalation", self.invoke(rc=1).stderr)
        self.assertIn("prev_used=100000000000\n", state.read_text())
        self.assertEqual(self.invoke(rc=1).stderr, "")
        self.env["DISK_GUARD_POOLS"] = ""
        self.assertIn("recovered", self.invoke().stderr)

    def test_missing_and_failed_measurements(self):
        self.env["DISK_GUARD_POOLS"] = "/missing:/broken"
        report = json.loads(self.invoke("--json").stdout)
        self.assertEqual(report["level"], "critical")
        self.assertEqual([p["percent_used"] for p in report["pools"]], [None, None])
        self.env["DISK_GUARD_MOUNT"] = "/broken"
        self.assertEqual(self.invoke("--json", rc=2).stdout, "")

    def test_floor_only_on_primary(self):
        self.env.update(DISK_GUARD_FLOOR_GIB="100", DISK_GUARD_POOLS="")
        self.invoke("--require-free", rc=1)
        report = json.loads(self.invoke("--json").stdout)
        self.assertEqual(report["primary_level"], "critical")
        self.assertEqual(report["pools"], [])


if __name__ == "__main__":
    unittest.main()
