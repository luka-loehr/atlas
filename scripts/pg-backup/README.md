# pg-backup — nightly dump + restore drill for atlas Postgres

Logical backups of the `atlas-postgres` container (media library, knowledge
graph, embeddings, ingest queue). Everything runs through `docker exec`; no
Postgres tools needed on the host.

| Path | What it is |
|---|---|
| `backup.sh` | pg_dump (custom format, zstd), snapshot counts and globals in `/srv/backups/atlas-postgres`, archive verified with `pg_restore -l`, then retention |
| `restore-drill.sh` | restores the newest dump into scratch DB `atlas_restore_drill`, compares per-table row counts, checks embedding dimensions, drops the scratch DB (`--keep` to inspect) |
| `counts.sql` | exact row counts for every ordinary table in the public schema |
| `atlas-pg-backup.service` | oneshot wrapper around `backup.sh` (runs as the installing user, idle IO, 30 min timeout) |
| `atlas-pg-backup.timer` | nightly at 03:30 ± 10 min, `Persistent=true` |
| `install.sh` | renders both units into `/etc/systemd/system` (via `../lib/install-unit.sh`), enables the timer |

## Schedule

```bash
./install.sh                                  # install + enable
systemctl list-timers atlas-pg-backup.timer   # next run
journalctl -u atlas-pg-backup.service -n 50   # history
```

Nightly at 03:30 with a 10 min randomised delay. `Persistent=true` matters
here: atlas is powered off whenever it is not needed, so the fixed nightly
time is missed regularly and the dump is caught up shortly after the next
boot instead of being skipped.

The unit runs `backup.sh` straight out of the checkout, so re-run `install.sh`
after a pull that moves it.

`install.sh` also disables and removes any systemd **user** copy of the same
pair in `~/.config/systemd/user/` — with both a system and a user pair
installed, the dump runs twice a night against the same directory.

## Retention

- daily dumps: 14 days
- first-of-month dumps: 183 days
- a ~200 MB dump/day ⇒ worst case ≈ 4 GB on disk

## Restore (for real)

```bash
# into a fresh DB (drop/rename the broken one first):
docker exec atlas-postgres psql -U atlas -d postgres -c 'CREATE DATABASE atlas TEMPLATE template0'
docker exec -i atlas-postgres pg_restore -U atlas -d atlas --no-owner --exit-on-error \
  < /srv/backups/atlas-postgres/atlas_YYYY-MM-DD.dump
```

Run `restore-drill.sh` after any Postgres major upgrade and every few months.

Keep the matching `.dump.counts` file with each dump. The backup uses
`pg_export_snapshot()` and `pg_dump --snapshot` so ongoing writes do not
change the expected counts. The drill checks the archive SHA-256 before
restoring and compares every table, including `ingest_jobs`. Count files
follow the same retention schedule as the dumps.

For older dumps without a count file the drill warns and compares against
live data. Later writes can affect these legacy results. Only the legacy
comparison tolerates changes to `ingest_jobs`. Both modes require a readable
2048-dimensional embedding, so run the drill after the first indexing pass.

## Off-disk copy

`/srv/backups` sits on the NVMe, so on its own it does not survive that disk
dying. [`../bulk-backup/`](../bulk-backup/) copies it every hour onto the USB
backup disk (`/srv/bulk-backup/current/backups/`, versioned in
`snapshots/`). Both disks are still in the same box, so this is not an
off-site copy.

The drill stops if `atlas_restore_drill` already exists. Review any retained scratch database before another run.
