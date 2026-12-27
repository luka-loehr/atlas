"""Offline checks for backup scripts using only disposable fixtures."""
from pathlib import Path
import os
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]


class GitHubMirror(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.env = dict(PATH=os.environ["PATH"], HOME=tmp.name, GIT_CONFIG_NOSYSTEM="1",
                        GIT_ALLOW_PROTOCOL="file", GIT_TERMINAL_PROMPT="0")
        # Run only the worker. Never load the service, mount checks or GitHub API.
        script = (SCRIPTS / "github-sync/sync.sh").read_text()
        start = script.index("sync_repo_worker() {")
        self.worker = script[start:script.index("\n}", start) + 2]
        self.git("init", "--bare", "--initial-branch=main", "origin")
        self.git("init", "--initial-branch=main", "0")
        self.git("-C", "0", "remote", "add", "origin", str(self.root / "origin"))

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid", *args],
            text=True, cwd=self.root, env=self.env, input="",
        ).strip()

    def commit(self, branch):
        tree = self.git("-C", "origin", "mktree")
        commit = self.git("-C", "origin", "commit-tree", tree, "-m", "fixture")
        self.git("-C", "origin", "update-ref", "refs/heads/" + branch, commit)
        return commit

    def sync(self, branch="main", failure="", expected="ok"):
        # Numeric key keeps the isolated worker usable on macOS Bash 3 too.
        driver = """
set -eu
DEST=$PWD work=$PWD REVERIFY_S=0
cached_verified=(0)
g() {
    if [ "$3" = "$FAILURE" ]; then return 124; fi
    git "$@"
}
""" + self.worker + '\nsync_repo_worker result 0 "$1" now\n'
        result = subprocess.run(
            ["/bin/bash", "-c", driver, "worker", branch], cwd=self.root,
            env=dict(self.env, FAILURE=failure), text=True, capture_output=True, timeout=15,
        )
        self.assertEqual(result.returncode, int(expected != "ok"), result.stderr)
        output = (self.root / "result").read_text().strip().split("\t")
        self.assertEqual(output[0], expected)
        return output

    def test_empty_and_timeouts(self):
        self.assertEqual(self.sync()[3], "1")
        for cmd in ("rev-parse", "show-ref"):
            self.sync(failure=cmd, expected="fail")

    def test_rename_between_listing_and_fetch_retries(self):
        commit = self.commit("trunk")
        self.sync(expected="fail")
        self.assertEqual(self.sync(branch="trunk")[2:4], ["1", "0"])
        self.assertEqual(self.git("-C", "0", "rev-parse", "HEAD"), commit)

    def test_stale_checkout_is_preserved_and_flagged(self):
        commit = self.commit("main")
        self.sync()
        self.git("-C", "origin", "update-ref", "-d", "refs/heads/main")
        self.sync(expected="fail")
        self.assertEqual(self.git("-C", "0", "rev-parse", "HEAD"), commit)


if __name__ == "__main__":
    unittest.main()
