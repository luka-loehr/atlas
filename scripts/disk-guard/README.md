# Disk guard

The guard measures the primary filesystem and each mounted storage pool
independently. A VM pool or render spool can fill up even when the primary
filesystem has hundreds of GiB free. A loop device also consumes space on
its backing filesystem, so adding the readings would double count space.

The default pools are `/var/lib/kiste`, `/var/lib/atlas-render`, `/srv/bulk`
and `/srv/bulk-backup`. Set `DISK_GUARD_POOLS` to a colon-separated list
to require specific mounts. An absent required mount is critical. An empty
list disables pool checks. The host needs Bash, Python 3, GNU coreutils,
`awk` and `mountpoint` from util-linux.

In JSON, `level` is the worst level across all volumes. `primary_level` and
the existing numeric fields describe the primary mount. Each entry in
`pools` has its own level, percentage and byte counters. A null percentage
means the pool measurement was unavailable. If the primary measurement
fails, the guard exits 2 without publishing a report. The build floor and
trend apply only to the primary mount.

```bash
atlas-disk-guard --status        # where we are now, no alerts
atlas-disk-guard --require-free  # exit 1 if below the floor — the pre-build gate
atlas-disk-guard --json          # machine-readable, also written to disk.json in the state directory
sudo systemctl start atlas-disk-guard.service   # a full check, alerts included
```

Runs every five minutes via `atlas-disk-guard.timer`, the first time three
minutes after boot.

## Install

```bash
./install.sh
```

`install.sh` renders `atlas-disk-guard.service`/`.timer` into
`/etc/systemd/system` (via `../lib/install-unit.sh`), links
`/usr/local/bin/atlas-disk-guard` to `disk-guard.sh` in the checkout, and
enables and starts the timer. The unit expects the checkout at `~/atlas`
and runs as the installing user. The installer creates `/var/lib/atlas/health`
for that user and the unit sets `DISK_GUARD_STATE_DIR` to this directory.
Direct runs default to `~/atlas-health`.

```bash
systemctl list-timers atlas-disk-guard.timer
journalctl -u atlas-disk-guard.service -n 50
journalctl -p err -b | grep disk-guard          # just the alerts
```

## The 80 GiB build floor

**`--require-free` exits 1 below 80 GiB free on the primary filesystem.**
The [Atlas installer](../atlas/install.sh) runs this check when the guard is
installed. Other builds must call the gate explicitly.

- A cold full `cargo test --workspace` on a large workspace costs roughly
  20–35 G of `target/`. The largest tree observed was 35 G (inflated by a
  double-profile build); typical trees sit at 6–16 G.
- Several build trees can be live on this box at once, and a self-hosted
  CI runner adds a further one.
- 80 G therefore covers **two concurrent cold workspace builds** with room left,
  rather than one.
- At the measured peak burn of 1.8 G/min, 80 G is ~44 minutes of pure runaway —
  eight or nine timer intervals, enough for an alert to land and for a manual
  reclaim.
- It is 8.5% of the volume, so the floor and the 90% critical threshold
  (≈94 G free) sit close together on purpose: by the time percent-used says
  critical, the floor is the next thing you hit.
- Postgres, the ingest workers and a ~200 MB nightly dump all need to keep
  writing while this is true.

## What fires an alert

The highest applicable level wins. A missing required pool or any mounted
pool that cannot be measured counts as critical.

| Level | Condition |
|---|---|
| `warn` | ≥ 85% used |
| `critical` | ≥ 90% used or less than 80 GiB free on the primary filesystem at any usage percentage |
| `emergency` | ≥ 95% used |
| `warn` (trend) | green now, but the burn rate reaches the floor within 60 min for **two consecutive** intervals |
| recovery | back to ok after any alert |

The **trend trigger** is the part that would have caught 2026-07-27. Each run
stores `(timestamp, bytes used)` and the next one derives G/min from the delta,
so a build storm is visible while the box still looks fine on percentage. A
window shorter than 30 s or longer than an hour is discarded rather than
believed — that filters double-fires and reboot-sized gaps.

It needs **two consecutive hot intervals**, and that requirement was earned:
the first live run of this guard reported "1.91 G/min, 49 min from the floor"
and one minute later free space had gone *up* by 7 G. A build releasing its
intermediates makes a single interval read hot and the next read negative — free
space here oscillated 179 → 173 → 180 G inside three minutes. Two samples means
roughly ten minutes of sustained burn before anyone is told, costing ~18 G of
the 80 G headroom at the worst rate ever measured. Cheap, next to an alert
nobody trusts.

Percent is read as df's `Use%`, i.e. `used/(used+avail)`. That excludes the ~39 G
of root-reserved blocks from the denominator, so it is the number a non-root
writer actually runs out against. Root-owned writers (the docker daemon, hence
Postgres) get that reserve as a last cushion after everything else has failed —
which is the right way round, but do not plan on it.

Under systemd, alerts go to the journal at `err` priority. A level above the
last reported alert triggers an immediate alert. Reminders wait six hours.
Direct runs print alerts to standard error.

The guard is purely advisory: it never deletes anything, and it does not touch
`~/photos`, `~/drive/blobs`, Postgres, or `/srv/backups`.

## The pre-build gate

Anything about to start a Rust build should gate on the floor:

```bash
atlas-disk-guard --require-free || exit 1
cargo test --workspace --locked
```

It explains the refusal and exits 1. This is deliberately a
gate you call, not a wrapper that intercepts `cargo` — an interceptor that
misfires blocks every build on the box, and the cost of a missed gate is one
alert five minutes later.

## Verified

2026-07-27: `fallocate -l 50G /var/tmp/disk-guard-selftest.fill` took root from
81% to 86%. The guard reported `warn`; escalation to `critical` and `emergency`,
the 6 h suppression of an unchanged level, the trend trigger at a synthesised
2 G/min, and the refusal from `--require-free` were each exercised. The fill
was removed and the recovery notice sent. `/var/tmp` was used because `/tmp` on
this box is a 16 G tmpfs and filling it would have consumed RAM, not disk.

## Tuning

| Variable | Default | Purpose |
|---|---|---|
| `DISK_GUARD_FLOOR_GIB` | `80` | the floor — read the arithmetic above before changing |
| `DISK_GUARD_WARN_PCT` | `85` | warn threshold |
| `DISK_GUARD_CRIT_PCT` | `90` | critical threshold |
| `DISK_GUARD_EMERG_PCT` | `95` | emergency threshold |
| `DISK_GUARD_PROJECT_MIN` | `60` | trend trigger: minutes-to-floor that count as imminent |
| `DISK_GUARD_RENOTIFY_SEC` | `21600` | how long an unchanged level stays quiet |
| `DISK_GUARD_MOUNT` | `/` | filesystem to watch |
| `DISK_GUARD_STATE_DIR` | `~/atlas-health` (the unit sets `/var/lib/atlas/health`) | burn-rate state and `disk.json` |
| `DISK_GUARD_NOTE` | — | text prepended to every report; used by the self-test so a provoked alert is distinguishable from a real one |

## Related tools

The [workspace profiles](../../Cargo.toml) reduce debug build size.
[Bulk backup](../bulk-backup/) mirrors data onto a separate device.
Run the guard tests with `python3 -m unittest discover -s scripts/disk-guard`.
