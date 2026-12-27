"""Offline checks for backup scripts using only disposable fixtures."""
from pathlib import Path
import os
import shutil
import subprocess
import time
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


class RestoreDrill(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.backups = self.root / "backup"
        self.backups.mkdir()
        # Restrict the fixture to local file utilities and a Docker protocol stub.
        for utility in ("cat chmod cut date diff dirname du find ls mkdir mkfifo "
                        "mktemp mv rm wc").split():
            (self.root / utility).symlink_to(shutil.which(utility))
        checksum = self.root / "sha256sum"
        if command := shutil.which("sha256sum"):
            checksum.symlink_to(command)
        else:  # Older macOS runners only provide shasum.
            checksum.write_text("#!/bin/bash\nexec /usr/bin/shasum -a 256\n")
            checksum.chmod(0o700)
        tool = self.root / "docker"
        tool.write_text(r"""#!/bin/bash
set -eu
test "$1" = exec
shift
if [ "$1" = -i ]; then shift; fi
test "$1" = fixture
shift
case "$1" in
pg_dump)
    [[ "$*" == *"--snapshot=00000003-0000000C-1"* ]]
    test -f exported
    echo archive ;;
pg_dumpall) echo globals ;;
pg_restore)
    if [ "$2" != -l ]; then [[ "$*" == *"--exit-on-error"* ]]; fi
    test "$(cat)" = archive ;;
psql)
    case "$*" in
    *"DROP DATABASE"*) echo dropped > dropped ;;
    *"CREATE DATABASE"*) if [ "$MODE" = occupied ]; then exit 1; fi ;;
    *"-XqAt "*" -d atlas")
        read -r begin
        read -r snapshot
        test "$begin" = 'BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;'
        test "$snapshot" = 'SELECT pg_export_snapshot();'
        echo open > exported
        echo 00000003-0000000C-1
        cat > sql
        rm exported
        [[ "$(cat sql)" == *'\gexec'* ]]
        printf 'embeddings|1\ningest_jobs|2\n'
        if [ "$MODE" = interrupted ]; then exit 1; fi ;;
    *"-XqAt "*" -d atlas_restore_drill")
        cat > restored-sql
        echo 'embeddings|1'
        if [ "$MODE" = changed ]; then echo 'ingest_jobs|3'
        elif [ "$MODE" != missing ]; then echo 'ingest_jobs|2'; fi ;;
    *vector_dims*) if [ "$MODE" != unindexed ]; then echo 2048; fi ;;
    *pg_class*) printf 'embeddings\ningest_jobs\n' ;;
    *" -d atlas "*) echo live > consulted-live; echo 9 ;;
    *" -d atlas_restore_drill "*) echo 1 ;;
    *) exit 20 ;;
    esac ;;
*) exit 21 ;;
esac
""")
        tool.chmod(0o700)

    def simulate(self, script, mode="", expected=0):
        proc = subprocess.run(
            ["/bin/bash", str(SCRIPTS / "pg-backup" / script)], cwd=self.root,
            env=dict(PATH=str(self.root), HOME=str(self.root), TMPDIR=str(self.root),
                     CONTAINER="fixture", BACKUP_DIR=str(self.backups), MODE=mode),
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(proc.returncode, expected, proc.stdout + proc.stderr)
        return proc.stdout + proc.stderr

    def test_existing_drill_is_preserved(self):
        self.simulate("backup.sh")
        self.simulate("restore-drill.sh", "occupied", 1)
        self.assertFalse((self.root / "dropped").exists())
        self.assertFalse((self.root / "restored-sql").exists())
        self.simulate("restore-drill.sh")
        self.assertTrue((self.root / "dropped").exists())

    def test_snapshot_and_mismatches(self):
        self.simulate("backup.sh")
        self.assertIn("PASS", self.simulate("restore-drill.sh"))
        for mode in ("missing", "changed", "unindexed"):
            self.assertIn("FAIL", self.simulate("restore-drill.sh", mode, 1))
        self.assertFalse((self.root / "consulted-live").exists())
        next(self.backups.glob("*.dump")).write_text("different archive")
        self.assertIn("checksum mismatch", self.simulate("restore-drill.sh", expected=1))

    def test_failed_snapshot_never_publishes(self):
        self.simulate("backup.sh", "interrupted", 1)
        self.assertFalse(list(self.backups.glob("*.dump")))
        self.assertFalse(list(self.backups.glob("*.counts")))

    def test_legacy_dump_still_checks_live(self):
        (self.backups / "atlas_2020-01-01.dump").write_text("archive")
        self.assertIn("legacy backup", self.simulate("restore-drill.sh", expected=1))
        self.assertTrue((self.root / "consulted-live").exists())

    def test_retention_pairs(self):
        for day in ("01", "02"):
            for suffix in ("dump", "dump.counts"):
                item = self.backups / f"atlas_2000-01-{day}.{suffix}"
                item.touch()
                old = time.time() - 21 * 86400
                os.utime(item, (old, old))
        self.simulate("backup.sh")
        self.assertEqual(len(list(self.backups.glob("*2000-01-01.*"))), 2)
        self.assertEqual(len(list(self.backups.glob("*2000-01-02.*"))), 0)


if __name__ == "__main__":
    unittest.main()
