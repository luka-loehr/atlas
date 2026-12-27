"""Exercise the dry-run reader with a pipe in place of a physical button."""

import struct
import subprocess
import sys
import unittest
from pathlib import Path


class PowerButtonTest(unittest.TestCase):
    def test_drains_pending_presses_then_exits_at_eof(self):
        press = struct.pack("llHHi", 0, 0, 1, 116, 1)
        reader = Path(__file__).with_name("power-button.py")
        result = subprocess.run(
            # An exhausted first device must not interrupt the second one.
            [sys.executable, str(reader), "--dry-run", "/dev/null", "/dev/fd/0"],
            input=press * 5,
            capture_output=True,
            env={"PATH": ""},
            timeout=3,
            check=True,
        )
        self.assertEqual(result.stdout.count(b"GESTURE MATCHED"), 1)
        self.assertEqual(result.stdout.count(b"press "), 5)


if __name__ == "__main__":
    unittest.main()
