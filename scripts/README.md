# scripts — operational tools

Everything that keeps the box itself alive and honest, plus the installer of
the Atlas services. Machine-level setup lives
in [docs/SETUP.md](../docs/SETUP.md).

Two shapes in here, and the difference is the naming convention:

- **A directory per component that systemd runs.** It contains the executable,
  its `atlas-*.service`/`.timer` units, an `install.sh` that installs them into
  `/etc/systemd/system` (units that name the installing user or its home are rendered via [`lib/install-unit.sh`](lib/install-unit.sh)) and enables them, and a `README.md`. Unit names carry
  the `atlas-` prefix because systemd is a global namespace; files inside the
  directory don't, because the directory already names them.
- **A loose `*.sh` at the top level** for one-shots you run by hand — no unit,
  no install step.

One deliberate exception to the first shape: [`proxy/`](proxy/)'s
`caddy.service`/`cloudflared.service` carry no `atlas-` prefix — they intentionally shadow the distro packages' units of the
same names (see the comment in `proxy/install.sh`).

Most units run the scripts straight out of `~/atlas`, so re-run the relevant
`install.sh` after a pull that moves or renames one. Units that run as root or
handle credentials (`bulk-backup`, `github-sync`, `agentbrain-backup`, `alerts`, `power-button`, `power`'s `atlas-rtcwake`)
run a root-owned copy in `/usr/local` instead: re-run their `install.sh` after
any change to their scripts.

| Path | What it is |
|---|---|
| [`atlas/`](atlas/) | The Atlas services themselves: `atlas-postgres`, `atlas-server` and `atlas-ml` units, the env template, `install.sh` (what `atlas deploy` runs) and `models.sh` (llama.cpp + model files) |
| [`healthcheck/`](healthcheck/) | One-shot box health check (workspace build, atlas-server :8787, atlas-ml :8786, database container, Postgres) — on boot, on resume, on demand; result in `/var/lib/atlas/health/status.json` (`~/atlas-health/` when run by hand) |
| [`firewall/`](firewall/) | nftables table confining atlas-server :8787 to loopback + tailnet, and the unit that loads it before the network comes up |
| [`disk-guard/`](disk-guard/) | Five-minute check that root is not filling up — 85/90/95 % thresholds, a burn-rate trend trigger, an 80 G floor below which builds refuse to start, alerts to the journal |
| [`pg-backup/`](pg-backup/) | Nightly `pg_dump` of the atlas database to `/srv/backups/atlas-postgres` with retention, plus a restore drill that verifies row counts |
| [`bulk-backup/`](bulk-backup/) | Hourly `rsync` of `/srv/bulk` and `/srv/backups` onto the encrypted USB disk (LUKS2 + btrfs, `/srv/bulk-backup`) with a read-only snapshot per run — 24 hourly, then one per day with no limit — a mass-change brake, and a monthly scrub |
| [`github-sync/`](github-sync/) | Every repo of the account and its orgs, cloned to `/srv/bulk/github` through a read-only GitHub App, run by the bulk backup right before it snapshots |
| [`agentbrain-backup/`](agentbrain-backup/) | Sync your agentbrain memories to the server: the full archive, hourly, with a download-only backup key, verified and versioned (run by the bulk backup right before it snapshots, or on its own timer) |
| [`alerts/`](alerts/) | Mail to the owner through an HTTP mail API: `OnFailure=` of the backup jobs, an hourly staleness/disk/SMART check, a weekly report, smartd warnings |
| [`power/`](power/) | Host power units: keep Wake-on-LAN armed on the NIC, make the Intel RAPL energy counters readable so atlas-server can report CPU power, and the morning auto-boot schedule (RTC wake at 06:30 Mon–Fri, 08:00 Sat–Sun; optional legacy `atlas-poweroff.timer` disabled by default) |
| [`power-button/`](power-button/) | Clean shutdown on three fast presses of the physical power button — logind is told to ignore the key and a small root daemon owns the gesture, because the firmware wins any long-press race |
| [`proxy/`](proxy/) | Host side of `atlas dev --public`: persistent Caddy + named Cloudflare Tunnel units behind the stable `*.your-domain.com` dev subdomains, with the one-time Cloudflare bootstrap (`setup.sh`) |
| [`motd/`](motd/) | Fast (`<100 ms`), four-line SSH login summary (`atlas-status` + `/etc/update-motd.d/00-atlas`, with `--plain` and `--json`) covering CPU/GPU temps, RAM/zram/PSI, mounts + backup snapshots, services and pending reboots |
| [`lib/`](lib/) | `install-unit.sh`, the helper the `install.sh` scripts source to fill the installing user and home into a unit |
| `takeout-transfer.sh` | Mac-side: watches `~/Downloads` and moves finished Google Takeout zip parts to the server |
| `cargo-dev-profile.sh` | Mac/server one-shot: sets `debug = "line-tables-only"` for dev/test builds machine-wide, refusing to land while any build is live |
| `release-mac.sh` | Mac-side: archives the Mac app, signs it with a Developer ID, notarizes and staples it, and uploads the zip plus a Sparkle `appcast.xml` to the GitHub release of a tag |

## Units at a glance

| Unit | Schedule | Installed by |
|---|---|---|
| `atlas-postgres.service`, `atlas-server.service`, `atlas-ml.service` | boot | [`atlas/install.sh`](atlas/install.sh) |
| `atlas-healthcheck.service` | boot | [`healthcheck/install.sh`](healthcheck/install.sh) |
| `atlas-healthcheck-resume.service` | resume from suspend | ″ |
| `atlas-firewall.service` | boot, before the network | [`firewall/install.sh`](firewall/install.sh) |
| `atlas-disk-guard.timer` | every 5 min, first run 3 min after boot | [`disk-guard/install.sh`](disk-guard/install.sh) |
| `atlas-pg-backup.timer` | nightly 03:30 ± 10 min, `Persistent` | [`pg-backup/install.sh`](pg-backup/install.sh) |
| `atlas-bulk-backup.timer` | hourly ± 5 min, `Persistent` | [`bulk-backup/install.sh`](bulk-backup/install.sh) |
| `atlas-bulk-backup-scrub.timer` | monthly, the 1st 11:00 ± 2 h, `Persistent` | ″ |
| `atlas-github-sync.service` | with every `atlas-bulk-backup` run (`WantedBy=`/`Before=`) | [`github-sync/install.sh`](github-sync/install.sh) |
| `atlas-agentbrain-backup.service` | with every `atlas-bulk-backup` run (`WantedBy=`/`Before=`), or hourly ± 5 min (`Persistent`) on `atlas-agentbrain-backup.timer` without it | [`agentbrain-backup/install.sh`](agentbrain-backup/install.sh) |
| `atlas-backup-check.timer` | hourly at :30 ± 5 min, and 20 min after boot | [`alerts/install.sh`](alerts/install.sh) |
| `atlas-backup-report.timer` | Mondays 09:00, `Persistent` | ″ |
| `atlas-wol.service`, `atlas-rapl-readable.service` | boot | [`power/install.sh`](power/install.sh) |
| `atlas-rtcwake.service` | boot and every shutdown (arms the RTC alarm for the next 06:30 Mon–Fri or 08:00 Sat–Sun) | ″ |
| `atlas-poweroff.timer` | optional legacy daily 21:55 shutdown unit (disabled by default in `install.sh`), not `Persistent` | ″ |
| `atlas-power-button.service` | boot | [`power-button/install.sh`](power-button/install.sh) |
| `caddy.service`, `cloudflared.service` | boot (steady-state dev-proxy infra) | [`proxy/install.sh`](proxy/install.sh) |

The calendar timers set `Persistent=true` for the same reason: atlas is
powered off whenever it is not needed, and a plain calendar schedule silently
drops every run that falls into a powered-off window. `atlas-disk-guard.timer`
and `atlas-backup-check.timer` are the exceptions on purpose — a catch-up run
of a "how are things right now" check is worthless; the backup check runs
20 min after boot instead. `atlas-poweroff.timer` is the third: a box booted
after 21:55 must not power off the moment it comes up.

## cargo-dev-profile.sh

Appends `[profile.dev]`/`[profile.test]` `debug = "line-tables-only"` to
`~/.cargo/config.toml` (`$CARGO_HOME/config.toml` if set; an existing file is
backed up next to it first), so every Rust tree on the box — including ones
checked out later — drops the type and variable DWARF while keeping
file/line backtraces. It goes in the cargo config rather than a manifest
because a manifest change would surface as an unrelated diff in every
checkout of the repo.

Measured on this box (serde/serde\_json probe, 2026-07-27): DWARF 5.74 MB →
4.39 MB, linked binary 6.34 MB → 4.98 MB, **~21 % smaller**, and a panic still
reports `at ./src/main.rs:9:13`. Expect more on a first-party-heavy crate and
less on a thin one — but not the "more than half" figure that gets quoted for
this setting.

Two things make the timing matter, which is why this is a guarded script and
not a one-line edit:

- Profile settings are part of cargo's fingerprint, so the first build in
  **every** tree afterwards is a full cold rebuild. Landing it while a build
  is mid-run hands it a surprise cold rebuild.
- Cargo has no garbage collector. It builds the new artifacts *alongside* the
  old ones under new hashes rather than replacing them — a single `target/` on
  this box already carries four distinct `libserde` builds for this reason. So
  `target/` grows before it shrinks. Clear the dead trees first.

```bash
./cargo-dev-profile.sh          # status / dry run — safe any time
./cargo-dev-profile.sh --apply  # land it
```

It exits non-zero with `HOLD` if any `cargo`/`rustc` process is running, so it
is safe to retry from a timer or a heartbeat until a window opens. `--force`
overrides the guard. Re-running after a successful apply is a no-op.

## release-mac.sh

Builds, packages (`.dmg` + Sparkle `.zip`), optionally notarizes, checksums
(SHA-256), and publishes the Atlas macOS app for a release tag:

```bash
DEVELOPMENT_TEAM=<your Apple team ID> ./release-mac.sh v0.7.0
./release-mac.sh --adhoc --arch arm64 v0.7.0-local   # local unsigned test build
```

It regenerates the Xcode project (`xcodegen`), archives the `Atlas` scheme
(`--arch universal` by default, or `--arch arm64`), exports it signed with the
team's Developer ID, notarizes and staples the ticket (unless `--skip-notarize`
or `--adhoc`), builds a `.dmg` and Sparkle `.zip` plus SHA-256 checksums,
generates `appcast.xml` with Sparkle's `generate_appcast`, and uploads the
artifacts to the GitHub release with `gh release upload --clobber` (unless
`--skip-upload`).

| Variable | Default | Purpose |
|---|---|---|
| `DEVELOPMENT_TEAM` | — (required unless `--adhoc`) | Apple team ID used for the archive and the Developer ID export |
| `NOTARY_PROFILE` | `atlas-notary` | keychain profile for `notarytool` |
| `ATLAS_MAC_ARCH` | `universal` | Default architecture slice(s) (`universal` or `arm64`) |
| `DMG_VOLNAME` | `Atlas` | Mounted DMG volume name |

Needed once per Mac: a "Developer ID Application" certificate of the team in
the keychain, notarization credentials
(`xcrun notarytool store-credentials atlas-notary`), the Sparkle EdDSA private
key in the keychain (its public half is `SUPublicEDKey` in
`app/Mac/Info.plist`), `xcodegen`, and `gh` logged in.

## takeout-transfer.sh

Polling loop (every 30 s) for multi-part Google Takeout downloads: each
completed `takeout-*.zip` in `~/Downloads` is rsynced to
`<server>:~/takeout/photos/`, its remote size is verified, and only then is
the local copy deleted. Parts still downloading are skipped (`.crdownload`
marker plus a size-stability check), browser duplicate suffixes like
`" (1)".zip` are normalized, and a part already on the server with matching
size is treated as a duplicate. One log line per event, so it pairs well
with any notification wrapper.

```bash
./takeout-transfer.sh          # runs until interrupted
```

| Variable | Default | Purpose |
|---|---|---|
| `ATLAS_SSH_HOST` | `atlas` | ssh/rsync target (host alias from `~/.ssh/config`; prefer a direct LAN alias over a relayed route for 50 GB parts) |
| `REMOTE_DIR` | `takeout/photos` | destination directory on the server, relative to the remote `$HOME` |
| `TAKEOUT_GLOB` | `takeout-*.zip` | which files to pick up — narrow it to one export's timestamp (e.g. `takeout-20260101T000000Z-*.zip`) to leave other Takeout downloads alone |

Notes: the local size check uses BSD `stat -f%z` (macOS); the remote check
uses GNU `stat -c%s` (Linux). Verification is size-only, not a checksum.

