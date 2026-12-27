# healthcheck — is the box actually healthy after boot?

One-shot health check for the atlas box: proves the Rust components still
compile and the core services are actually up. No timer, no polling — it runs
once on boot, once after resume from suspend, and on demand, so it never keeps
the sleep-when-idle box awake.

## What it checks

| Check | How |
|---|---|
| `build` | `cargo check --locked --workspace` in the checkout (`~/atlas`, override with `ATLAS_REPO`) |
| `server-http` | `GET 127.0.0.1:8787/health` → 200 (the one route that needs no token) |
| `ml-http` | `GET 127.0.0.1:8786/health` → 200 or a confirmed GPU lease while ML is paused |
| `docker-stack` | `atlas-postgres` running+healthy |
| `postgres` | `pg_isready` + `SELECT 1` as user `atlas`, db `atlas`, inside the container |

During a render, Atlas can release the GPU by stopping ML. The scheduler then
refreshes an empty file in `/run/atlas-renderd`. An inactive ML service counts as
planned downtime only while the renderer is active and the file is under 45
seconds old. A failed ML unit always fails the lease check. The durable restart
marker remains private to the renderer.

Service checks retry (default 12 × 10 s under systemd, 3 × 10 s interactive —
override with `ATLAS_HEALTH_RETRIES` / `ATLAS_HEALTH_RETRY_SLEEP`) because
containers need a moment after boot/resume. The build check runs once.

Check ids are written verbatim into `status.json` and
`history.log`; nothing reads them back, so they are a label, not an interface.

## Where to see results

The systemd units write to `/var/lib/atlas/health` (they set
`ATLAS_HEALTH_DIR`); a direct run of `healthcheck.sh` defaults to
`~/atlas-health`. In that directory:

- `status.json` — machine-readable result of the last run
  (overall `ok`, per-check `ok`/`seconds`/`detail` incl. compiler errors)
- `last-run.log` — full log of the last run
- `history.log` — one line per run, e.g. `2026-07-25T16:00:00Z OK`
  or `… FAIL: build`
- `systemctl status atlas-healthcheck` — the boot/on-demand unit shows
  failed when the last check was red

## Install / run

```sh
~/atlas/scripts/healthcheck/install.sh        # install + enable both units
sudo systemctl start atlas-healthcheck        # run now via systemd
~/atlas/scripts/healthcheck/healthcheck.sh    # or run directly
```

Exit code 0 = all green, 1 = at least one check failed.

The units run as the installing user; `install.sh` creates their result
directory `/var/lib/atlas/health` owned by that user.

The units run the script straight out of the checkout, so re-run `install.sh`
after a pull that renames or moves it.

## Files

- `healthcheck.sh` — the check itself
- `atlas-healthcheck.service` — runs on boot (`WantedBy=multi-user.target`)
- `atlas-healthcheck-resume.service` — runs after resume (standard systemd
  resume hook: `WantedBy` + `After` the sleep targets)
- `install.sh` — renders units into `/etc/systemd/system` (via `../lib/install-unit.sh`), enables them
