"""Offline regression checks. All transfers stay inside a temporary directory."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "takeout-transfer.sh"


class TakeoutTransfer(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # No SSH client or real rsync is available on the fixture PATH.
        for command in ["bash", "shasum", "basename", "rm", "sed", "cp"]:
            (self.bin / command).symlink_to(shutil.which(command))
        self.shim("sleep", "exit 0")
        self.shim("stat", """
if [[ $(/usr/bin/uname) == Darwin ]]; then
    exec /usr/bin/stat "$@"
fi
exec /usr/bin/stat -c '%s:%d:%i:%Y:%Z' "$3"
""")
        self.shim("ssh", """
[[ "$4" == fixture && $MODE != offline ]] || exit 1
cd "$HOME/remote"
exec bash -c "$5"
""")
        self.shim("mktemp", """
[[ "$1" == -- ]]
name=${2/XXXXXXXXXXXX/123456789012}
set -C
: > "$name"
echo "$name"
""")
        self.shim("sha256sum", """
[[ "$MODE" != checksum_error ]] || exit 1
exec shasum -a 256
""")
        self.shim("ln", """
[[ "$1" == -T && "$2" == -- ]]
if [[ "$MODE" == race ]]; then printf winner > "$4"; fi
[[ ! -e "$4" ]]
exec /bin/ln "$3" "$4"
""")
        self.shim("rsync", r"""
if [[ "$1" == -s ]]; then
    [[ "$MODE" != openrsync ]]
    exit
fi
[[ "${!#}" == fixture:*.part ]]
target=$HOME/remote/${!#}
target=${target/fixture:/}
if [[ "$MODE" == openrsync ]]; then
    [[ "$2" != -s ]]
    target=${target//\\/}
fi
src=${@: -2:1}
cp "$src" "$target"
case "$MODE" in
    interrupted) exit 23 ;;
    corrupt) printf b | /bin/dd of="$target" bs=1 count=1 conv=notrunc 2>/dev/null ;;
    growing) printf more >> "$src" ;;
esac
""")
        downloads = self.root / "Downloads"
        downloads.mkdir()
        self.dest = self.root / "remote" / "test folder"
        self.dest.mkdir(parents=True)
        self.source = downloads / "takeout-a part (1).zip"
        self.target = self.dest / "takeout-a part.zip"
        self.data = b"a" * 1_000_001
        self.source.write_bytes(self.data)

    def shim(self, name, script):
        tool = self.bin / name
        tool.write_text("#!/bin/bash\nset -eu\n" + script + "\n")
        tool.chmod(0o700)

    def run_pass(self, mode="normal", expected=0):
        proc = subprocess.run(
            ["/bin/bash", str(SCRIPT), "--once"], cwd=self.root, timeout=15,
            capture_output=True, text=True,
            env=dict(PATH=str(self.bin), HOME=str(self.root), MODE=mode,
                     ATLAS_SSH_HOST="fixture", REMOTE_DIR="test folder"),
        )
        self.assertEqual(proc.returncode, expected, proc.stdout + proc.stderr)
        self.assertEqual(list(self.dest.glob("*.part")), [], proc.stderr)
        return proc.stdout

    def test_new_and_identical(self):
        self.assertIn("TRANSFERRED", self.run_pass())
        self.assertFalse(self.source.exists())
        self.assertEqual(self.target.read_bytes(), self.data)
        self.source.write_bytes(self.data)
        self.assertIn("DUPLICATE-SKIP", self.run_pass())
        self.assertFalse(self.source.exists())
        self.assertEqual(self.target.read_bytes(), self.data)

    def test_macos_openrsync(self):
        self.assertIn("TRANSFERRED", self.run_pass("openrsync"))
        self.assertEqual(self.target.read_bytes(), self.data)
        self.assertFalse(self.source.exists())

    def test_existing_collision(self):
        for other in [b"b" * len(self.data), b"short"]:
            self.target.write_bytes(other)
            self.assertIn("COLLISION", self.run_pass(expected=1))
            self.assertEqual(self.source.read_bytes(), self.data)
            self.assertEqual(self.target.read_bytes(), other)

    def test_concurrent_publication(self):
        self.run_pass("race", expected=1)
        self.assertEqual(self.source.read_bytes(), self.data)
        self.assertEqual(self.target.read_bytes(), b"winner")

    def test_failure_retains_original(self):
        for mode in ["offline", "interrupted", "corrupt", "checksum_error"]:
            with self.subTest(mode=mode):
                self.run_pass(mode, expected=1)
                self.assertEqual(self.source.read_bytes(), self.data)
                self.assertFalse(self.target.exists())

    def test_active_download(self):
        marker = Path(str(self.source) + ".crdownload")
        marker.touch()
        self.run_pass()
        self.assertEqual(self.source.read_bytes(), self.data)
        marker.unlink()
        self.run_pass("growing", expected=1)
        self.assertEqual(self.source.read_bytes(), self.data + b"more")
        self.assertFalse(self.target.exists())


if __name__ == "__main__":
    unittest.main()
