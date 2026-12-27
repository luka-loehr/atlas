"""Offline bulk-backup checks. The fixture cannot call rsync or btrfs."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "bulk-backup" / "backup.sh"
MARKER = ".atlas-backup-source"


class BulkBackup(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.bin = self.root / "bin"
        self.disk = self.root / "disk"
        self.current = self.disk / "current"
        self.snap = self.disk / "snapshots"
        self.state = self.root / "state"
        self.active = self.root / "active"
        self.hold = self.state / "hold"
        for path in [self.bin, self.current, self.snap, self.state, self.active]:
            path.mkdir(parents=True)
        (self.active / MARKER).touch()
        (self.current / "active").mkdir()
        (self.root / "lock").touch()
        for i in range(1, 13):
            self.latest = self.snap / f"2000-01-{i:02}T0000Z"
            self.latest.mkdir()
        self.script = SCRIPT
        for cmd in "awk basename cat grep head mkdir mv sort tail touch tr wc".split():
            (self.bin / cmd).symlink_to(shutil.which(cmd))
        self.shim("flock", "exit 0")
        self.shim("mountpoint", '[[ "$2" == "$HOME/active" ]]')
        self.shim("findmnt", """
case "$*" in
  *FSTYPE*) echo 'btrfs test-disk test-uuid' ;;
  *SOURCE*) echo 'UUID=test-uuid' ;;
  *OPTIONS*) echo rw ;;
  *) exit 2 ;;
esac
""")
        self.shim("rsync", """
[[ "${!#}" == "$HOME/disk/current/active/" ]]
echo "$(( $(cat "$HOME/used") + WRITE_PCT ))" > "$HOME/used"
printf '%s' "$ITEMS"
exit "$RSYNC_CODE"
""")
        self.shim("df", """
[[ "${!#}" == "$HOME/disk" ]]
if [[ $1 == --output=pcent ]]; then cat "$HOME/used"; else echo 12345; fi
""")
        self.shim("btrfs", """
path=${!#}
case "$*" in
  'device stats '*|'-q subvolume sync '*|'-q filesystem sync '*) exit 0 ;;
  '-q subvolume delete '*)
    [[ "$path" == "$HOME/disk/snapshots/"* ]]
    mv "$path" "$HOME/deleted-${path##*/}"
    echo "$(( $(cat "$HOME/used") - DROP_PCT ))" > "$HOME/used"
    ;;
  '-q subvolume snapshot -r '*)
    [[ "$path" == "$HOME/disk/snapshots/"* ]]
    [[ "$SNAPSHOT_OK" == 1 ]] || exit 5
    mkdir "$path"
    ;;
  *) exit 2 ;;
esac
""")
        self.shim("rm", """
case "$1" in
  -rf)
    [[ "$2" == --one-file-system && "$3" == "$HOME/disk/current/"* ]]
    target=${3%/}
    mv "$target" "$HOME/removed-${target##*/}"
    ;;
  -f)
    [[ "$2" == "$HOME/state/pending" || "$2" == "$HOME/state/room-futile" ]]
    if [[ -f $2 ]]; then mv "$2" "$HOME/old-${2##*/}"; fi
    ;;
  *) exit 2 ;;
esac
""")
        # Linux uses the unmodified script with GNU date and find. On macOS
        # only, adapt BSD find/date and skip the unrelated Bash 4 tier logic.
        if sys.platform == "darwin":
            source = SCRIPT.read_text()
            start = source.index("# --- retention")
            end = source.index("\nmake_room\n", start)
            self.script = self.root / "run.sh"
            self.script.write_text("""
mapfile() {
    [[ $2 == all ]] || exit 2
    all=()
    while IFS= read -r entry; do all+=("$entry"); done
}
""" + source[:start] + source[end:])
            self.shim("date", """
case "$*" in
  '-u -d '*) echo 2020-01-01T0000Z ;;
  '-Is') echo 2026-01-01T000000Z ;;
  *) exec /bin/date "$@" ;;
esac
""")
        else:
            (self.bin / "date").symlink_to(shutil.which("date"))
        self.shim("find", r"""
if [[ $1 == . && $COUNT_OK == 0 ]]; then
    printf .
    exit 1
fi
if [[ $OSTYPE == darwin* ]]; then
    if [[ $1 == . ]]; then
        [[ ${@: -2:1} == -printf && ${!#} == . ]]
        exec /usr/bin/find "${@:1:$#-2}" -exec /usr/bin/printf . \;
    fi
    for d in "$1"/*; do
        if [[ -d $d ]]; then echo "${d##*/}"; fi
    done
    exit 0
fi
exec /usr/bin/find "$@"
""")

    def shim(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
        path.chmod(0o700)

    def mirror(self, name="retired"):
        directory = self.current / name
        for root in [directory, self.latest / name]:
            root.mkdir()
            (root / MARKER).touch()
        return directory

    def run_pass(self, expected=0, used=80, **options):
        (self.root / "used").write_text(str(used))
        env = dict(PATH=self.bin, HOME=self.root, BULK_BACKUP_DEST=self.disk,
                   BULK_BACKUP_LABEL="test-disk", BULK_BACKUP_SOURCES=self.active,
                   BULK_BACKUP_MUST_BE_MOUNTED=self.active, STATE_DIRECTORY=self.state,
                   ATLAS_BACKUP_LOCK=self.root / "lock", ITEMS="", RSYNC_CODE=0,
                   DROP_PCT=1, WRITE_PCT=0, SNAPSHOT_OK=1, COUNT_OK=1, TZ="UTC")
        env.update(options)
        result = subprocess.run(
            ["/bin/bash", str(self.script)], text=True, capture_output=True,
            env={k: str(v) for k, v in env.items()}, cwd=self.root, timeout=15,
        )
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def status(self):
        return json.loads((self.state / "status.json").read_text())

    def test_limit_across_both_calls(self):
        self.run_pass(used=99)
        self.assertEqual(self.status()["snapshots"], 4)
        self.assertEqual(self.status()["oldest"], "2000-01-09T0000Z")

    def test_split_budget(self):
        self.run_pass(used=91, WRITE_PCT=5, MAX_SPACE_PRUNE=3)
        self.assertEqual(self.status()["snapshots"], 9)
        self.assertEqual(self.status()["used_pct"], 93)

    def test_zero_cap(self):
        self.run_pass(used=99, MAX_SPACE_PRUNE=0)
        self.assertEqual(self.status()["snapshots"], 12)

    def test_keep_min(self):
        self.run_pass(used=99, KEEP_MIN=11)
        self.assertEqual(self.status()["snapshots"], 11)

    def test_futile_drop_stops_second_pass(self):
        self.run_pass(used=99, DROP_PCT=0)
        self.assertEqual(self.status()["snapshots"], 11)
        self.assertTrue((self.state / "room-futile").exists())

    def test_healthy_no_change_and_normal_rsync(self):
        self.run_pass()
        self.assertEqual(self.status()["snapshots"], 12)
        items = "*deleting   bulk/github/obj\n>f+++++++++ active/new\n>f.st...... active/edit\n"
        self.run_pass(ITEMS=items, MASS_CHANGE_LIMIT=1)
        self.assertEqual(self.status()["changes"], 3)
        self.assertEqual(self.status()["snapshots"], 13)

    def test_combined_mirrors_hold_without_pruning(self):
        a = self.mirror("old a")
        b = self.mirror("old b")
        (a / "sub").mkdir()
        (a / "sub" / "one\nfile").touch()
        previous = sorted(self.snap.iterdir())
        self.run_pass(1, used=99, MASS_CHANGE_LIMIT=5)
        self.assertIn("6 ", self.hold.read_text())
        self.assertTrue(a.is_dir() and b.is_dir())
        self.assertEqual(sorted(self.snap.iterdir()), previous)
        self.assertIn("held after", self.run_pass(1, used=99))
        self.assertEqual(sorted(self.snap.iterdir()), previous)

    def test_at_limit_and_github_exemption(self):
        mirror = self.mirror("bulk")
        (mirror / "github").mkdir()
        (mirror / "github" / "objects").touch()
        (mirror / "github-other").touch()
        self.run_pass(MASS_CHANGE_LIMIT=3)
        self.assertFalse(mirror.exists())
        self.assertTrue((self.latest / "bulk" / MARKER).is_file())
        self.assertEqual(self.status()["changes"], 3)
        self.assertEqual(self.status()["snapshots"], 13)

    def test_pending_and_current_losses_add_up(self):
        directory = self.mirror()
        (self.state / "pending").touch()
        (self.state / "changes").write_text("*deleting   active/prior\n")
        self.run_pass(1, MASS_CHANGE_LIMIT=3, ITEMS=">f.st...... active/edit\n")
        self.assertIn("4 ", self.hold.read_text())
        self.assertTrue(directory.is_dir())

    def test_snapshot_failure_keeps_journal_for_retry(self):
        directory = self.mirror()
        self.run_pass(5, SNAPSHOT_OK=0)
        self.assertFalse(directory.exists())
        self.run_pass(1, MASS_CHANGE_LIMIT=2, ITEMS="*deleting   active/extra\n")
        self.assertIn("3 ", self.hold.read_text())

    def test_failed_inventory_or_rsync_does_not_remove_mirror(self):
        directory = self.mirror()
        for opts in [dict(COUNT_OK=0), dict(RSYNC_CODE=23)]:
            self.run_pass(1, used=99, **opts)
            self.assertTrue(directory.is_dir())
            self.assertEqual(len(list(self.snap.iterdir())), 12)

    def test_broken_limits_do_not_disable_guards(self):
        directory = self.mirror()
        for option in ["MAX_SPACE_PRUNE", "MASS_CHANGE_LIMIT"]:
            self.run_pass(1, used=99, **{option: "unknown"})
            self.assertTrue(directory.is_dir())
            self.assertEqual(len(list(self.snap.iterdir())), 12)

    def test_refuse_symlink_mirror(self):
        directory = self.mirror()
        target = self.root / "elsewhere"
        directory.rename(target)
        directory.symlink_to(target, target_is_directory=True)
        self.run_pass(1, used=99)
        self.assertTrue(directory.is_symlink())
        self.assertEqual(len(list(self.snap.iterdir())), 12)

    def test_refuse_unmarked_or_unsnapped_mirror(self):
        directory = self.mirror()
        (directory / MARKER).unlink()
        self.run_pass(1, used=99)
        self.assertTrue(directory.is_dir())
        (directory / MARKER).touch()
        (self.latest / "retired" / MARKER).unlink()
        self.run_pass(1, used=99)
        self.assertTrue(directory.is_dir())
        self.assertEqual(len(list(self.snap.iterdir())), 12)


if __name__ == "__main__":
    unittest.main()
