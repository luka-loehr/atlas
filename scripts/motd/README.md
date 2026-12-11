# motd — compact homelab status banner on SSH login

Replaces Ubuntu's multi-screen stock MOTD (Canonical ads, ESM prompts and slow
Python `landscape-sysinfo`) with a fast (`<100 ms`), four-line summary of the
Atlas server, also callable anytime from a shell as `atlas-status`.

```
Atlas · atlas · Ubuntu 26.04.1 LTS (7.0.0-48) · i7-12700K (20T) · RTX 4060 Ti (8 GiB) · up 4d 22h
Compute  load 1.84 · cpu 47°C · gpu 44°C (2/8188 MiB) · ram 14.2/31.1 GiB (16.9 GiB avail) · zram 4.1/31.1 GiB · psi 0.00%
Storage  nvme 64% (335G free) · bulk 18% (3.0T free) · backup 19% (3.0T free, 62 snaps)
Services atlas, ml, pg, tailscale · backups ok
```

| Path | What it is |
|---|---|
| `status.sh` | installed to `/usr/local/bin/atlas-status` and symlinked at `/etc/update-motd.d/00-atlas`; supports `--plain` (`NO_COLOR`) and `--json` |
| `motd.env.example` | optional `/etc/atlas/motd.env` overrides for extra systemd units, TCP ports, mount paths or VM process counters |
| `install.sh` | installs `atlas-status`, creates `/etc/atlas/motd.env` if absent, and disables stock `/etc/update-motd.d/*` clutter + `motd-news.timer` (`--keep-stock-motd` to keep stock scripts) |

## What it reports

- **Host line**: title, short hostname, distro + kernel, auto-detected CPU model + thread count, optional NVIDIA GPU + VRAM size, and uptime.
- **Compute**: 1-minute load average, CPU package temperature (`coretemp` / `k10temp` / `zenpower` / `cpu_thermal`), GPU temperature and active VRAM (`nvidia-smi` with a 400 ms cap, skipped cleanly on CPU-only boxes), physical RAM used/total/available, `zram` or `swap` usage, and 10-second full memory PSI (`/proc/pressure/memory`).
- **Storage**: root filesystem (`nvme` when backed by NVMe, else `root`), plus `/srv/bulk` and `/srv/bulk-backup` (including snapshot count from `atlas-bulk-backup`) whenever mounted.
- **Services**: single batched `systemctl is-active` check across `atlas-server`, `atlas-ml`, `atlas-postgres`, `tailscaled` and any extra units/ports in `/etc/atlas/motd.env`, optional running VM count, open alert count from `/var/lib/atlas-alerts`, failed systemd unit count, and pending kernel reboots (`/var/run/reboot-required`).

## Install

```bash
./install.sh
atlas-status
atlas-status --json
```
