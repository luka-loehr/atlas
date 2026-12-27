"""Check release command selection without building, signing or publishing."""
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "release-mac.sh"


class MacRelease(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        (self.root / "app").mkdir()
        (self.root / "scripts").mkdir()
        self.script = self.root / "scripts" / SCRIPT.name
        shutil.copyfile(SCRIPT, self.script)
        # Allow only ordinary file operations. Every build, Apple and
        # publishing tool in the fixture PATH is a local stub.
        for name in ["bash", "cat", "cp", "mkdir", "dirname", "basename",
                     "mktemp", "rm", "ln", "shasum"]:
            (self.bin / name).symlink_to(shutil.which(name))

        self.shim("uname", "echo Darwin")
        self.shim("defaults", "echo 1.0")
        self.shim("lipo", "echo arm64 x86_64")
        self.shim("xcodegen", ":")
        self.shim("xcodebuild", """
if [[ "$1" == -exportArchive ]]; then
    while [[ "$1" != -exportPath ]]; do shift; done
    mkdir -p "$2/Atlas.app"
fi
""")
        self.shim("codesign", ":")
        self.shim("ditto", """
if [[ "$1" == -c ]]; then echo zip > "${!#}"; else mkdir -p "${!#}"; fi
""")
        self.shim("hdiutil", 'echo dmg > "${!#}"')
        self.shim("gh", r"""
if [[ "$1" == repo ]]; then echo fixture/fork; exit 0; fi
printf "%s\n" "$@" > "$HOME/upload-args"
""")
        sparkle = self.root / "build-mac/SourcePackages/artifacts/sparkle/Sparkle/bin"
        sparkle.mkdir(parents=True)
        self.shim(sparkle / "generate_appcast", """
printf '%s\\n' "$@" > "$HOME/appcast-args"
if [[ "$FEED" == ok ]]; then echo universal > "${!#}/appcast.xml"; fi
""")
        self.upload = self.root / "upload-args"
        self.feed = self.root / "dist/mac/appcast.xml"
        self.args = self.root / "appcast-args"

    def shim(self, name, body):
        tool = self.bin / name
        tool.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
        tool.chmod(0o700)

    def simulate(self, *args, feed="ok", expected=0, repo="fixture/atlas"):
        proc = subprocess.run(
            ["/bin/bash", str(self.script), "--skip-notarize", *args, "v1.0"],
            cwd=self.root, timeout=15, capture_output=True, text=True,
            env=dict(PATH=str(self.bin), HOME=str(self.root), TMPDIR=str(self.root),
                     GITHUB_REPO=repo, DEVELOPMENT_TEAM="fake", FEED=feed),
        )
        self.assertEqual(proc.returncode, expected, proc.stdout + proc.stderr)

    def test_universal_then_arm64(self):
        self.simulate()
        self.assertIn("https://github.com/fixture/atlas/releases/download/v1.0/", self.args.read_text())
        self.assertIn("dist/mac/appcast.xml", self.upload.read_text().splitlines())
        self.assertIn("--repo\nfixture/atlas\n", self.upload.read_text())
        self.feed.write_text("unchanged")
        self.args.unlink()
        self.simulate("--arch", "arm64")
        self.assertFalse(self.args.exists())
        self.assertEqual(self.feed.read_text(), "unchanged")
        self.assertNotIn("appcast", self.upload.read_text())
        self.assertIn("Atlas-1.0-arm64.zip", self.upload.read_text())
        self.assertIn("Atlas-1.0-arm64.dmg", self.upload.read_text())

    def test_inferred_repository(self):
        self.simulate(repo="")
        self.assertIn("https://github.com/fixture/fork/releases/download/v1.0/", self.args.read_text())
        self.assertIn("--repo\nfixture/fork\n", self.upload.read_text())

    def test_disabled_appcast(self):
        self.simulate("--skip-appcast")
        self.assertFalse(self.args.exists())
        self.assertNotIn("appcast", self.upload.read_text())

    def test_missing_appcast_stops_upload(self):
        self.simulate(feed="missing", expected=1)
        self.assertFalse(self.upload.exists())

    def test_local_only(self):
        self.simulate("--skip-upload")
        self.assertTrue(self.feed.exists())
        self.assertFalse(self.upload.exists())


if __name__ == "__main__":
    unittest.main()
