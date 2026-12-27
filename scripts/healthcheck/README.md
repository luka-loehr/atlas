# healthcheck — is the box actually healthy after boot?

One-shot health check for the atlas box: proves the Rust components still
compile and the core services are actually up. No timer, no polling — it runs
once on boot, once after resume from suspend, and on demand, so it never keeps
the sleep-when-idle box awake.

## What it checks

| Check | How |
|---|---|
| `build` | `cargo check --locked --workspace` in the checkout (`~/atlas`, override with `ATLAS_REPO`) |
| `server-http` | `GET 127.0.0.1:8787/health` → 200 without a token |
| `ml-http` | `GET 127.0.0.1:8786/health` → 200 or a confirmed GPU lease while ML is paused |
| `docker-stack` | `atlas-postgres` is running and, if Docker reports health, healthy |
| `postgres` | `pg_isready` + `SELECT 1` as user `atlas`, db `atlas`, inside the container |

During a render, Atlas can release the GPU by stopping ML. The scheduler then
refreshes an empty file in `/run/atlas-renderd`. An inactive ML service counts as
planned downtime only while the renderer is active and the file is under 45
seconds old. A failed ML unit always fails the lease check. The durable restart
marker remains private to the renderer.

Each service check gets up to 12 attempts under systemd or 3 when run directly,
with 10 seconds between attempts. Set `ATLAS_HEALTH_RETRIES` and
`ATLAS_HEALTH_RETRY_SLEEP` to change these values. The build check runs once.

## Where to see results

The systemd units set `ATLAS_HEALTH_DIR` to `/var/lib/atlas/health`.
A direct run of `healthcheck.sh` defaults to `~/atlas-health`.

- `status.json` — overall `ok` and per-check `name`, `ok`, `seconds` and
  `detail` (last 2,000 characters of the final attempt)
- `last-run.log` — check outcomes and the final output of failed checks
- `history.log` — one line per completed report, with the time and either
  `OK` or `FAIL` followed by the failed check names

Use `systemctl status atlas-healthcheck` for boot and on-demand runs.
After waking the host, check `systemctl status atlas-healthcheck-resume`.

## Install / run

```sh
~/atlas/scripts/healthcheck/install.sh        # install + enable both units
sudo systemctl start atlas-healthcheck        # run now via systemd
~/atlas/scripts/healthcheck/healthcheck.sh    # or run directly
```

Exit code 0 means all checks passed. Code 1 means at least one check failed.
Code 2 indicates a setup or report publication error.

The units run as the installing user. `install.sh` creates their result
directory `/var/lib/atlas/health` owned by that user.

The supplied units run `~/atlas/scripts/healthcheck/healthcheck.sh`.
`ATLAS_REPO` changes the directory for `cargo check` only. If you move the
checkout, update both units' `ExecStart` paths and set `ATLAS_REPO` accordingly.

## Files

- `healthcheck.sh` — the check itself
- `atlas-healthcheck.service` — runs on boot (`WantedBy=multi-user.target`)
- `atlas-healthcheck-resume.service` — runs after resume (standard systemd
  resume hook: `WantedBy` + `After` the sleep targets)
- `install.sh` — renders units into `/etc/systemd/system` (via `../lib/install-unit.sh`), enables them
