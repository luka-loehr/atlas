# atlas CLI

`atlas` is a single-binary Rust CLI that acts both as a **standalone cross-platform
Atlas API & S3 client** (working on any Linux or macOS machine without SSH) and as
the **homelab build & server controller** over SSH/Wake-on-LAN.

## Standalone API & S3 Client

Authenticate once with `atlas auth login --url http://<atlas-host>:8787 --key-stdin`
(saved atomically to `~/.config/atlas/credentials.json` with `0700`/`0600`
permissions) or pass `ATLAS_URL` + `ATLAS_API_KEY` (`ATLK…:atls_…` or
`ATLAS_ACCESS_KEY_ID` + `ATLAS_SECRET_ACCESS_KEY` or `ATLAS_TOKEN`).

The API and S3 client uses the system proxy settings by default. For userspace
Tailscale, set `ATLAS_TAILSCALE_PROXY` to your configured HTTP, HTTPS, SOCKS5
or SOCKS5H proxy. For example, add `ATLAS_TAILSCALE_PROXY=socks5h://127.0.0.1:1055`
to `~/.config/atlas/env` if Tailscale runs that SOCKS listener. Environment
variables override the file, and `ATLAS_TAILSCALE_PROXY=off` disables the
setting. This applies only to tailnet IP addresses and `.ts.net` hosts. An explicit
`ATLAS_PROXY` URL takes precedence for all API and S3 requests. Use
`ATLAS_PROXY=direct` to disable proxying.

| command | what it does |
|---|---|
| `atlas auth login \| status \| whoami \| logout` | verify credentials against `/v1/server`, save `0600` `credentials.json`, inspect identity |
| `atlas buckets ls \| create <name> \| info <name> \| rm <name>` | manage `media`, `files`, and custom buckets (quotas, object counts, sizes) |
| `atlas files ls [bucket[/prefix]] [-r]` (alias `atlas s3`) | list buckets or objects with S3 prefix/delimiter folding |
| `atlas files du <bucket[/dir]> [--depth N] [--top N] [--json]` | summarize logical object sizes by directory and show the largest objects |
| `atlas files put <local> <bucket/key>` | streaming upload with SigV4 (automatic 16 MiB S3 Multipart Upload above `--multipart-mb`, default 64 MiB) |
| `atlas files get <bucket/key> [out \| -] [--range A-B]` | atomic streaming download or Range slice to file or stdout |
| `atlas files cp <src> <dst> [-r]` | local↔remote or zero-reupload server-side `CopyObject` |
| `atlas files sync <src> <dst> [-j N] [--delete] [--dry-run] [--verify] [--json]` | incremental directory↔bucket sync verified by size and SHA-256, with 8 concurrent transfers by default (1–32) |
| `atlas files rm <bucket/key> [-r]` · `stat` · `search` · `presign` | single/batch delete, metadata & SHA-256 inspection, full-text search, online/offline SigV4 presigned URLs |
| `atlas photos search <q>` · `similar <id>` · `upload <paths...>` · `get <id>` · `people` · `albums` · `stats` | semantic & OCR photo search, SHA-256 deduplicated library upload, original/WebP thumbnail download |
| `atlas keys ls \| create <name> \| revoke <id> \| rm <id>` | mint scoped API/S3 keys (`--scopes`, `--buckets`, `--rps`, `--expires-days`) and revoke instantly |
| `atlas accounts ls \| create <name> \| info <id> \| rm <id>` | manage `service`, `member`, and `admin` accounts and storage quotas |
| `atlas openapi [--out FILE]` | fetch the live OpenAPI 3.1 specification (`GET /openapi.json`) |

### Inventory and storage usage

```sh
atlas files ls files/projects/ -r --all --json
atlas files ls files/projects/ -r --limit 200 --json
atlas files du files/projects --depth 2 --top 10 --json
```

A recursive listing matches the literal key prefix. End the prefix with
`/` to list only that directory. Use `--all` for one complete result, or
page through large inventories with `--limit N` (1–1000). When
`is_truncated` is true, pass the previous `next_cursor` verbatim with
`--cursor "$cursor"` and the same prefix and recursion mode. A listing can change between
requests if another client writes to the bucket.

`du` always scans the whole directory a page at a time. JSON includes
`total`, `groups` and `largest`. Totals and groups contain object counts,
logical bytes and the latest modification time. Each object counts toward
one group, using up to `--depth` directory names below the target (default
1, maximum 32). Objects directly in the target use the target prefix.
Use `--depth 0` for totals only and `--top N` for up to 1000 largest keys.

`du`, `sync`, `cp -r` and `rm -r` treat a remote prefix as a directory even
without a final slash. For example, `files/projects` selects keys under
`projects/` and leaves `projects-old/` and the object `projects` alone.
Use `rm` without `-r` to remove one object.

### Plan and verify a sync

Use `s3://` for the remote side and `./` or an absolute path for local
directories. Check a plan before enabling deletions.

```sh
atlas files sync ./export s3://files/projects --dry-run --delete --json
atlas files sync ./export s3://files/projects --verify --json
atlas files sync s3://files/projects ./restore --verify -j 4 --json
```

On success, `--json` emits one report with `source`, `destination`, `dry_run`,
`transfers`, `transfer_bytes`, `unchanged`, `deletes`, `delete_bytes` and
`changes`. Changes are sorted by relative path. Each includes `action`,
`path`, `bytes` and a reason such as `missing`, `size`, `sha256`,
`missing_sha256` or `destination_only`. Plans and actual runs use the same
comparison. A plan reflects the files present when it ran.

Equal sizes require a matching SHA-256 to skip a transfer. Downloads from
`sync` and recursive copy check the listed size and any listed SHA-256 before
replacing the local file. Add `--verify` to require a digest for every sync
download and check each upload with a separate metadata request. Folder
markers are ignored during sync.

`--delete` removes destination-only files after transfers succeed. An
incomplete listing, transfer error or verification failure stops the sync
before deletion. A failure returns a nonzero exit status with a diagnostic on
stderr. Completed transfers remain in place. Retry after correcting the
problem to skip files that already match.

---

## Render queue

See the [render service guide](../../scripts/render/README.md) for host setup,
runtime options, queue limits and the HTTP API.

`atlas render` uses a dedicated render token. Configure `ATLAS_RENDER_URL` and
`ATLAS_RENDER_TOKEN` in the environment or save a private
`~/.config/atlas/render.json` with mode `0600`. Use the server's tailnet address
and the render port. Keep the token out of command arguments and project files.

```json
{
  "url": "http://atlas.your-tailnet.ts.net:8790",
  "token": "<render token>"
}
```

With a userspace Tailscale client, set `proxy` or `ATLAS_RENDER_PROXY` to a
local `socks5h://` endpoint. If the client only offers `tailscale nc`, use the
server's numeric tailnet IPv4 address over HTTP and set `tailscale_bin` and
`tailscale_socket` to absolute paths in the JSON file. Choose one connection
method. The CLI ignores ambient HTTP proxies and does not follow redirects.

```sh
atlas render info
atlas render submit ./scene --kind blender --entry scene.blend --dry-run
job=$(atlas render submit ./scene --kind blender --entry scene.blend --start 1 --end 24)
atlas render status "$job"
atlas render logs "$job"
atlas render wait "$job" && atlas render fetch "$job" --out preview.mp4
```

Use a dedicated project directory. The CLI streams a tar archive of its visible
regular files, skipping common credential files, caches, virtual environments,
`target` and `node_modules`. Links and special files are rejected. Inspect
`--dry-run` before submitting. Existing `.tar`, `.tar.gz` and `.tgz` files are
sent unchanged, including any secrets they contain. Review them separately.

- `submit` prints a job ID by default. `--wait` waits for the final job record.
  `--json` emits compact JSON. Use `--idempotency-key` to retry the same input.
- Use `--manifest FILE` for JSON job settings. Explicit options override the
  corresponding fields. Arguments after `--` replace the manifest's `args`.
  Scripts can write to `$ATLAS_OUTPUT` or create files under `$ATLAS_OUTPUT_DIR`.
- `list` shows visible jobs. `wait` returns nonzero for failed or cancelled jobs.
  `cancel ID` requests cancellation. `purge ID` deletes a terminal job and its
  stored files. Download and verify any results you need before purging.
- `fetch ID [FILE] --out DEST` downloads one output by relative path.
  `fetch ID --all --out DIR` creates a new directory and preserves the output
  tree. Each file becomes visible only after its size and SHA-256 match. Existing
  files are never overwritten. Pass `--partial` to explicitly recover files from
  a failed or cancelled job.
- Use `atlas render submit --help` for scene, encoding, parallelism and
  checkpoint options. Omitting `--workers` lets the server select a worker count.

## Phone automation

See the [phone service guide](../../scripts/phone/README.md) for host setup,
USB authorization and device access settings.

`atlas phone` controls authorized Android devices over Tailscale. Each client
has its own device list and a dedicated token. Set `ATLAS_PHONE_URL` and
`ATLAS_PHONE_TOKEN` through the environment or save
`~/.config/atlas/phone.json` with mode `0600`.

```json
{
  "url": "http://atlas.your-tailnet.ts.net:8792",
  "token": "<phone token>"
}
```

The same userspace Tailscale options as [render](#render-queue) apply. Set
`proxy` or `ATLAS_PHONE_PROXY` for SOCKS5, or set both `tailscale_bin` and
`tailscale_socket` for a numeric tailnet IPv4 endpoint. Keep phone credentials
separate from render and photo credentials.

Use `list` to find a configured device name. Inspect `status` for connectivity,
permitted packages and remaining lease time. Acquire a lease before any action
or capture. Repeat `lease` to renew it. A lease lasts 120 seconds by default,
with a range of 1–900 seconds. Release it after the last operation completes.

```sh
atlas phone list
atlas phone status demo
atlas phone lease demo --seconds 120
atlas phone screen demo --out screen.png
atlas phone ui demo --out view.xml
atlas phone release demo
```

Commands return JSON. Use `--json` for compact output. Captures are saved as
new private files and the CLI prints their path, size and local SHA-256.
Screenshots, UI hierarchies and recordings can contain sensitive information.

| Command after `atlas phone` | Behavior |
| --- | --- |
| `tap NAME X Y` | Tap at screen coordinates |
| `swipe NAME X Y X2 Y2 [--duration-ms N]` | Swipe over 1–10,000 ms, default 300 |
| `key NAME KEY` | Send a supported key. Use `paste` for the device clipboard or `key --help` for the list |
| `text NAME` | Read one line from stdin. Use 1–256 ASCII letters, digits, spaces or `.,_@:+-/=` |
| `wake NAME`, `sleep NAME` | Change the display power state |
| `rotate NAME DEGREES`, `reset-rotation NAME` | Lock to 0, 90, 180 or 270 degrees, or release rotation |
| `launch NAME PACKAGE`, `stop NAME PACKAGE` | Start or stop an allowed application |
| `open NAME PACKAGE URL` | Open a simple HTTPS link in an allowed application |
| `record NAME --out clip.mp4 [--seconds N] [--bitrate-mbps N]` | Record 1–90 seconds at 1–16 Mbps. Defaults are 10 seconds and 8 Mbps |
| `upload NAME FILE [--name DEST]` | Stream an MP4, PNG, JPEG or WebP file up to 512 MiB. The result includes a media URI |
| `share NAME PACKAGE URI` | Open an allowed app's share composer using the upload URI. Sending remains a separate action |

For `open`, use an HTTPS URL up to 2048 characters with a DNS hostname.
The service allows simple paths and query strings. Omit ports, fragments,
percent escapes and ampersands. Keep sensitive data out of link arguments.

Use a destination filename with a stem of 1–96 ASCII letters, digits, underscores
or hyphens and an extension of `.mp4`, `.png`, `.jpg`, `.jpeg` or `.webp`.
The service checks the file header. Pass the `uri` field from the upload
response to `share` on the same device.

Keep at least two seconds more on the lease than the requested recording
length. A recording can run while the lease holder performs other actions.
A device reconnect invalidates the lease. Check status and acquire a fresh
lease before continuing.

## Homelab Server & Build Control

`atlas` also controls the atlas homelab server from a workstation. It wraps SSH for everyday access,
manages power via Wake-on-LAN, offloads project builds and dev servers to the
server's Docker engine, publishes dev servers on the tailnet or on stable
`your-domain.com` subdomains, and installs the Atlas services
([atlas-server](../server) and [atlas-ml](../ml)) on the server.

Everything goes over `ssh`. Project source comes from GitHub, not from this
machine. The binary is Unix-only — a bare `atlas` replaces its own process with
`ssh`, so you get a real interactive session, not a wrapper. Anything the
dispatcher does not recognize as a verb is passed through verbatim as a remote
command (`atlas nvidia-smi`).

For the full story — how builds sync, how the images are structured, the config
schema in depth, repo-hash namespacing, and the dev-networking design — see the
[builder README](../../builder/README.md).

## Command surface

### Machine

| command | what it does |
|---|---|
| `atlas` | interactive SSH session (execs `ssh -t <host>`) |
| `atlas <cmd ...>` | run any command on the server (`atlas nvidia-smi`) |
| `atlas boot` (`up`, `wake`) | Wake-on-LAN, wait until reachable (120 s) |
| `atlas shutdown` (`off`, `poweroff`) | `sudo poweroff`, wait until down (60 s) |
| `atlas restart` (`reboot`) | `sudo reboot`, wait for down then back up |
| `atlas status` | up/down + which route answered (LAN / tailnet) |
| `atlas doctor` | preflight: reachability, docker, disk, images, tunnel, Caddy, sudo |

`boot`/`shutdown`/`restart` are synchronous — they poll to the target state, so
they chain in scripts (`atlas boot && atlas build`).

### Build

All build-family commands need an `atlas.toml`.
Shared flags: `--branch B` / `-b B` (default `main`), `--local` / `-l` (build
the working tree, no push), `--path D` / `-p D` (subdir as its own root),
`--target T` / `-t T` (a named `[target.T]` section). `--` ends atlas flags.
`--local` ⊥ `--branch`;
`--path` ⊥ `--target`.

| command | what it does |
|---|---|
| `atlas build [-b B]` | build a pushed branch on atlas (fetched from GitHub); artifacts stay on atlas |
| `atlas build --local` | build the local working tree (uncommitted, no push) |
| `atlas build --path D` | build subdir D as its own root (its own `atlas.toml`) |
| `atlas build --target T` | build the named `[target.T]` from the root config |
| `atlas build ... -- ...` | everything after `--` goes to the build command |
| `atlas test [-b B] [-- a]` | run tests on atlas (`cargo`/`npm test`); exit code returns |
| `atlas exec [-b B] -- CMD` | fresh-sync, then run CMD in the build root on atlas |
| `atlas run [-b B] -- CMD` | run a BUILT artifact on atlas (no sync, no rebuild) |
| `atlas watch` | local: watch the working tree, re-run `build --local` on change |

`test`/`exec`/`run` share `--local` / `--path D` / `--target T` and run with
`--network host`. `exec`/`run` take a program and its arguments verbatim — for
shell features, invoke a shell: `atlas exec -- sh -c 'a && b'`.

### Serve

| command | what it does |
|---|---|
| `atlas dev [-b B]` | dev server on atlas, on the tailnet (private, stable URL) |
| `atlas dev [-b B] --public` | publish at `https://<name>.your-domain.com` (stable) |
| `atlas dev [-b B] url\|logs\|stop` | print URL / follow dev logs / stop + tear down this project's route |
| `atlas start [-b B]` | run the BUILT result of this branch (never builds) |
| `atlas start [-b B] status\|logs\|stop` | inspect / tear down the started app |
| `atlas deploy` or `atlas deploy install` | reset the server checkout to `origin/main`, build + install atlas-server and atlas-ml on the server · `deploy logs\|status\|stop\|restart` |
| `atlas connect` | print the `atlas://connect?…` link that connects the iOS app (server address + token) |
| `atlas share setup` | deploy [atlas-share](../../share/) to your Cloudflare account for share links; asks which of your domains links live on (`atlas-share.<domain>`) or uses workers.dev. `--domain D`, `--workers-dev`, `--url U` skip the question |
| `atlas share status \| ls \| rm <id>` | is it live · live links with progress and time left · stop a link |
| `atlas share destroy` | remove everything setup made from Cloudflare (links, bucket, Worker with its cron, secrets and domains) and disconnect the server; `--yes` skips the question |

### Observe

| command | what it does |
|---|---|
| `atlas ls` | fleet: every project on atlas — branches, running, URL, disk |
| `atlas logs [-b B] [-f] [--dev\|--start]` | `docker logs` of this project's dev/start container (last 200 lines; `-f` follows) |
| `atlas health [-b B] [--local]` | HTTP-probe the dev/start URL (with `--local`: `127.0.0.1:<port>` on the server) at `health`; non-zero exit if unhealthy |
| `atlas open [-b B]` | open the dev/start URL in the local browser (runs macOS `open`) |
| `atlas info` | this project: name, repo, hash, remote dir, image, URL, secrets |

### Config

| command | what it does |
|---|---|
| `atlas secrets push [file]` | upload this project's env file (never in git, `0600` on atlas) |
| `atlas secrets list` / `secrets rm` | which projects have one · drop this project's |
| `atlas migrate [--force]` | converts a `.atlas-build.toml` config file to `atlas.toml` (deleting the source); `--force` overwrites an existing `atlas.toml` |
| `atlas help` (`-h`, `--help`) | usage |
| `atlas --version` (`-V`, `version`) | print the version |

## Configuration file — `atlas.toml`

Per-project config lives in an `atlas.toml` at the project root; the CLI walks
up from the current directory until it finds one — `atlas.toml` is the only
filename it looks for. It is a flat `key = value` list (not full TOML) with
quoted or bare values, `#` comments, and optional `[target.NAME]` sections.

Source comes from **GitHub**, not from this machine: the server clones the repo
and keeps a worktree per branch. Push before you build. `--branch B` / `-b B`
selects the branch (default `main`); `--local` builds the working tree instead.

```toml
name      = "my-app"         # required — project id + container prefix (A-Za-z0-9._-)
image     = "universal"      # required — builder key: universal | mobile
dir       = "web"            # subdir (relative to this file) the build/dev runs in
build     = "pnpm build"     # build command (required for `atlas build`)
artifacts = "dist"           # whitespace-separated paths, relative to `dir`, the build must produce (required for `atlas build`)
test      = "pnpm test"      # test command for `atlas test` (default: detect)
dev       = "pnpm dev --host 0.0.0.0 --port 3000"  # dev-server command
start     = "pnpm start"     # run the BUILT artifact, for `atlas start` (default: detect)
install   = "pnpm install"   # dep install before dev (default: detect from lockfile)
repo      = "https://..."    # git URL to clone (default: this checkout's origin)
port      = 3000             # port the server binds (default 3000)
health    = "/api/health"    # path `atlas health` probes (default /)
```

Choose a project port that is free on the host. Atlas reserves ports 22,
2019, 5432, 8080 and 8785–8787. If the optional render and phone services
are installed, also avoid their configured ports (8790 and 8792 in the
service guides).

See the [builder README](../../builder/README.md#configuration--atlastoml) for the
full schema table, `[target.NAME]` semantics, and lockfile-based install/start
detection.

### Repo-hash namespacing

Each project's remote directory and container names are keyed by `name` **and**
a short deterministic hash of the origin git URL —
`~/atlas-builds/<name>-<hash8>/`. Two different repos that happen to share a
`name` (e.g. a `test-harness` config that ships in both a frontend and a
backend repo) cannot clobber each other's build tree, state, or
containers. The hash is stable across machines, installs and Rust releases; the
tailnet dev port and the public subdomain label stay name-based on purpose (URL
stability). See [the builder README](../../builder/README.md#repo-hash-namespacing--why-a-name-is-not-enough).

## Dev networking — one-liner

`atlas dev` is **tailnet-private by default** (`tailscale serve` →
`https://<tailnet host>:<port>`, port derived from `name` so it never moves);
`atlas dev --public` publishes at a **stable** subdomain —
`https://<name>.your-domain.com` for `main`, `https://<name>-<dns-branch>.your-domain.com`
otherwise — via a persistent host Cloudflare Tunnel + host Caddy and a wildcard
`*.your-domain.com` DNS record. `atlas dev --public` needs no Cloudflare token at
runtime; it only upserts a Caddy route. If the tunnel or Caddy is down it prints
`run scripts/proxy/install.sh on atlas` and exits non-zero.

## Build & install

Requires Rust 1.88 or newer (edition 2024, let chains) and a Unix OS (the CLI
uses `exec()`; it does not build on Windows).

```bash
cargo install --path crates/cli    # from the repo root — installs `atlas` into ~/.cargo/bin
```

Client-side you need `ssh` (a host alias matching `ATLAS_SSH_HOST` with
non-interactive key auth), and `git` for reading a project's `origin` remote.
`--local` builds (and `atlas watch`) also need `rsync`, `atlas health` needs
`curl`, and `atlas share setup` / `share destroy` need Node.js (`npx`, for
Cloudflare's wrangler) and must run inside a checkout of this repository (or
with `ATLAS_SHARE_DIR` pointing at its `share/` directory).
Machine-level setup is covered in [docs/SETUP.md](../../docs/SETUP.md).

## Configuration (environment)

Every value resolves in order: environment variable → the optional file
`~/.config/atlas/env` (plain `KEY=VALUE` lines, `#` comments, optional quotes) →
a generic built-in default. The file keeps personal addresses out of shell
profiles and the repo.

| Variable | Default | Purpose |
|---|---|---|
| `ATLAS_SSH_HOST` | `atlas` | ssh host (alias from `~/.ssh/config`) |
| `ATLAS_LAN_ADDR` | `192.168.1.100:22` | LAN ssh route, `host:port` (empty = skip) |
| `ATLAS_TAILNET_ADDR` | `atlas.your-tailnet.ts.net:22` | tailnet ssh route, `host:port` (empty = skip); its host is also where `atlas dev` / `atlas start` publish — while it is still the placeholder, tailnet dev refuses to start |
| `ATLAS_WOL_MAC` | `aa:bb:cc:dd:ee:ff` | server NIC MAC for Wake-on-LAN (placeholder — `boot` warns until set) |
| `ATLAS_WOL_BROADCAST` | `192.168.1.255:9` | broadcast `addr:port` for the magic packet |
| `ATLAS_SERVER_URL` | tailnet host + `:8787` | atlas-server `host:port`, printed after `atlas deploy` and put into the `atlas connect` link |
| `ATLAS_DEV_DOMAIN` | *(empty)* | your Cloudflare-managed domain for `atlas dev --public` URLs (`<name>.<domain>`); empty = tailnet dev only. Bring-up: [`scripts/proxy/`](../../scripts/proxy/) |

The CLI relies on SSH `ControlMaster` multiplexing from `~/.ssh/config`
(`ControlPath ~/.ssh/cm/%r@%h:%p`, `ControlPersist`); it never sets conflicting
`-o ControlMaster` / `-S` flags of its own.

## Server prerequisites

- a systemd Linux with sshd on port 22 and Wake-on-LAN enabled — see
  [docs/SETUP.md](../../docs/SETUP.md)
- this repository cloned at `~/atlas` with a reachable git remote
  (`build`/`dev` build images from it; `deploy` resets it to `origin/main`)
- Docker Engine, with the SSH user in the `docker` group
- `git`, and credentials for any private repo you build (the server clones over
  https, so `~/.git-credentials` or a credential helper)
- passwordless sudo: `poweroff` and `reboot` (power commands), `chown`
  (`build`/`test`/`exec`/`run`), `tailscale serve` (`atlas dev` / `atlas start`),
  `sed` (`atlas connect`, `atlas share`), `systemctl` and `tee` (`atlas deploy`,
  `atlas share setup`/`destroy`), and for `atlas deploy` also `install`, `test`,
  `rm`, `mkdir` and `mv`; `atlas doctor` checks `sudo -n true`
- for `atlas dev --public`: the dev-subdomain proxy infra (host Caddy + a named
  Cloudflare Tunnel + a `*.your-domain.com` wildcard DNS record), installed once
  by [`scripts/proxy/`](../../scripts/proxy/) and verified by `atlas doctor`
- a Rust toolchain sourced from `~/.cargo/env` (only needed for `atlas deploy`)
