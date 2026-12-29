# Atlas render queue

`atlas-renderd` runs a private job queue on one Linux host with one NVIDIA GPU.
Submit a project over Tailscale, disconnect, then use its job ID to check progress
and download verified results. The [CLI](../../crates/cli/README.md#render-queue)
and [HTTP API](#http-api) use separate credentials from the Atlas photo service.

- [Install the host and client](#install-the-host-and-client)
- [Run a first job](#run-a-first-job)
- [Choose a runtime](#choose-a-runtime)
- [Set job options](#set-job-options)
- [Resume a render](#resume-a-render)
- [Operate the queue](#operate-the-queue)

## Install the host and client

### 1. Prepare the host

Use a Linux host with systemd, polkit, Docker with the systemd cgroup driver,
the NVIDIA Container Toolkit, a working `nvidia-smi` and Tailscale running on
`tailscale0`. The host supplies GPU 0 and a Blender distribution containing
`/opt/blender/blender`. For CUDA source builds, also install a compatible CUDA
toolkit with `bin/nvcc`. Keep the job store on a filesystem with room for
archives, extracted projects, temporary files and finished renders.

Only authorize trusted clients. Jobs can execute code and read every asset
directory assigned to their owner. The daemon has access to the Docker socket.
Limit access to the chosen TCP port in your tailnet policy. The daemon binds to
its Tailscale IPv4 address and interface. HTTP travels inside the Tailscale tunnel.

With a Rust toolchain supporting edition 2024, run these from the repository
root on the host. The image build needs network access. Jobs run offline.

```sh
nvidia-smi -i 0
tailscale ip -4
cargo build --locked --release -p atlas-renderd
docker build -t atlas-render:local scripts/render/runtime
docker run --rm --gpus device=0 --entrypoint nvidia-smi atlas-render:local
```

### 2. Create a client identity

Build the client from the same checkout on the submitting machine with
`cargo install --locked --path crates/cli`. Each client needs a stable tailnet
IPv4 address and a dedicated random bearer token. This example creates a new
private config (mode `0600`) and prints only the digest for the server. Replace the server
address first. An existing config is left untouched.

```sh
python3 - <<'PY'
import hashlib, json, os, secrets
from pathlib import Path

url = "http://<server-tailnet-ipv4>:8790"
os.umask(0o077)
config = Path.home() / ".config/atlas/render.json"
config.parent.mkdir(parents=True, exist_ok=True)
token = secrets.token_urlsafe(32)
with config.open("x") as f:
    json.dump({"url": url, "token": token}, f)
print(hashlib.sha256(token.encode()).hexdigest())
PY
```

Alternatively, provide `ATLAS_RENDER_URL` and `ATLAS_RENDER_TOKEN` through the
client environment. Keep the token out of command arguments, archives and
logs. The CLI ignores ambient HTTP proxies and refuses redirects.

For userspace Tailscale, choose one of these routes in `render.json`.

- Set `proxy` to a local `socks5h://` or `socks5://` URL. The environment
  override is `ATLAS_RENDER_PROXY`.
- Set `tailscale_bin` and `tailscale_socket` to absolute paths for a peer that
  provides `tailscale nc`. Use a numeric tailnet IPv4 address with `http://`.

### 3. Install and start the service

On the host, create the private config outside the checkout. For first-time
setup, use the commands below. Replace the three placeholders in the JSON
with the two addresses from `tailscale ip -4` and the client's digest.

```sh
sudo install -d -m 0700 /etc/atlas-render
sudoedit /etc/atlas-render/config.json
```

```json
{
  "listen": "<server-tailnet-ipv4>:8790",
  "root": "/var/lib/atlas-render",
  "image": "atlas-render:local",
  "blender": "/opt/blender",
  "manage_ml": false,
  "parallel": 3,
  "reserve_mib": 512,
  "memory_mib": 5120,
  "cpus": 6,
  "clients": [
    {
      "owner": "example-client",
      "ip": "<client-tailnet-ipv4>",
      "sha256": "<lowercase-sha256-of-token>"
    }
  ]
}
```

Use a unique, stable `owner` for each client, with 1–64 ASCII letters, digits,
underscores or hyphens. Ownership controls access to stored jobs. Rotate tokens
by replacing their digests while preserving the owner. Each request must match
both the configured source IP and the digest of a 32–256 byte bearer token.

- The supplied service and cleanup helper use `/var/lib/atlas-render`. Use
  absolute directories for mounts. Optionally add `"cuda": "/usr/local/cuda"`
  at the top level to mount the host toolkit read-only.
- To give an operator a view of the queue, set `"monitor": true` only for
  that client. `atlas render info` then includes an `activity` array with
  every live job and the ten most recent completions across owners. It
  shows IDs, owners, runtimes, times, status, worker counts, progress,
  VRAM reservations and artifact counts. Logs, files, cancellation and
  deletion remain owner-only. Keep progress messages free of secrets.
- Each client can specify a non-root `uid` of at least 1000. The default UID
  and fixed GID are 65532. Choose an identity distinct from the service user
  that can read the assigned assets. Drain queued jobs before changing the UID.
- Optional per-client `"libraries": {"textures": "/srv/render-assets/textures"}`
  mounts that host directory read-only at `/library/textures` in every job for
  this owner. Library aliases follow the owner naming rules. Use dedicated
  directories and keep private configs out of them. Clients see aliases in
  `atlas render info` and cannot select host mount paths in a manifest.

Run the installer from the repository root. It creates the service account,
installs the binary, config, units and polkit rule, then enables and restarts
the daemon. Drain running jobs before reinstalling or changing configuration.

```sh
sudo scripts/render/install.sh "$PWD/target/release/atlas-renderd" /etc/atlas-render/config.json
systemctl status atlas-renderd.service
journalctl -u atlas-renderd.service -n 50
```

## Run a first job

From the client, submit a two-second color pattern. This exercises the queue,
FFmpeg, NVENC and download verification without requiring local video tools.

```sh
set -eu
atlas render info
project=$(mktemp -d)
cat > "$project/test.sh" <<'SH'
set -eu
ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=1280x720:rate=30:duration=2 \
  -c:v h264_nvenc -pix_fmt yuv420p "$ATLAS_OUTPUT"
SH
atlas render submit "$project" --kind shell --entry test.sh --dry-run
id=$(atlas render submit "$project" --kind shell --entry test.sh --vram-mib 1024)
atlas render wait "$id"
atlas render fetch "$id" --out test.mp4
```

`submit` prints the job ID. Add `--wait` to get the final job record in one
command. Use `--json` for compact machine-readable output. Waiting returns a
nonzero exit code for failure or cancellation. Stopping a local wait leaves
the job running.

| Command | Result |
| --- | --- |
| `atlas render info` | GPU readings, queue counts, VRAM budget, disk space and ML lease |
| `atlas render list` | Your jobs, newest first |
| `atlas render status ID` | Progress, error and output manifest |
| `atlas render logs ID` | Snapshot of the job log, capped at about 8 MiB |
| `atlas render cancel ID` | Cancel a queued job or request a running job to stop |
| `atlas render fetch ID [FILE] --out DEST` | Download a relative output path. Omit the path for a single output |
| `atlas render fetch ID --all --out DIR` | Preserve the complete tree in a new directory |
| `atlas render purge ID` | Permanently remove a terminal job and its stored data |

Downloads check the byte count and SHA-256 before publishing each file.
Existing files are never overwritten. After failure or cancellation, use
`fetch ID --partial` with a filename or `--all` to recover available files.
A matching checksum confirms the transfer. Inspect partial media for completeness.

## Choose a runtime

Pass a dedicated directory or a `.tar`, `.tar.gz` or `.tgz` archive. The CLI
streams visible regular files in a directory, skipping caches, common
credential files, `node_modules`, `target` and virtual environments. Review
`--dry-run` before submitting. Existing archives are uploaded unchanged.
Inspect those separately. Pack the contents of the project at the archive
root so `entry` resolves there.

| `kind` | Entry and behavior |
| --- | --- |
| `blender` | A `.blend` scene uses the frame renderer with persistent workers and optional encoding. A `.py` entry runs inside Blender and controls its own render. |
| `ffmpeg` | A media entry supplies the first input. By default the preset encodes video with NVENC and audio with AAC. Explicit arguments replace the preset. Omit the entry to supply every input in the arguments. |
| `python` | Python 3 script. The image includes NumPy, SciPy, Pillow, OpenCV, ModernGL, SoundFile and Playwright. |
| `node` | Node.js script. The image includes React, Three.js and Playwright. |
| `remotion` | A registration entry such as `src/index.tsx`. The first argument is the composition ID. Remaining arguments go to Remotion. Supports H.264 and HEVC with hardware encoding or `libx264` on CPU. |
| `browser` | An HTML entry captures a PNG in Chromium after fonts, network idle and optional `window.atlasReady`. This preset checks for hardware WebGL and WebGPU. A JavaScript entry runs under Node.js. |
| `shell` | Bash script. Use bundled tools such as FFmpeg, ImageMagick or PHP. |
| `native` | Linux executable or a single `.c`, `.cc`, `.cpp`, `.rs` or `.cu` source file. CUDA compilation requires the host toolkit mount. |

See the [image](runtime/Dockerfile) and [Python requirements](runtime/requirements.txt)
for dependencies. Include any extra assets and libraries in the project or use
an operator-provided library. Remote media and package downloads are unavailable
during a job.

Jobs start in `/work/project`. Scripts can read the original JSON manifest at
`$ATLAS_JOB` and use `$ATLAS_WORKERS`, `$ATLAS_WIDTH` and `$ATLAS_HEIGHT` for
resolved values. Write a file at `$ATLAS_OUTPUT` or create a tree under
`$ATLAS_OUTPUT_DIR` (`/work/output`). Only nonempty regular files there become
artifacts. Print lines such as `ATLAS_PROGRESS 4/12` to update the status.

## Set job options

`atlas render submit PROJECT --manifest FILE` reads a JSON object. Individual
flags override corresponding fields. Replace underscores with hyphens for CLI
flags, for example `--timeout-secs`. Arguments after `--` replace `args`.
The runtime substitutes `{output}` and `{output_dir}` inside each argument.
Blender Python scripts receive these arguments after `--`. The `.blend`
preset ignores `args` and uses the scene settings below.

```json
{
  "kind": "blender",
  "entry": "scene.blend",
  "start": 1,
  "end": 48,
  "fps": 24,
  "codec": "h264_nvenc",
  "keep_frames": true,
  "output": "preview.mp4"
}
```

| Fields | Meaning and defaults |
| --- | --- |
| `kind`, `entry`, `args` | Choose a runtime and a project-relative entry. Only FFmpeg permits an absent entry. Arguments are an array of strings. |
| `workers` | 1–8 per job. The default is one, or two for a `.blend` scene with multiple frames up to three megapixels and at least 4800 MiB of GPU budget. Remotion uses this as concurrency. Scripts decide how to use it. |
| `vram_mib` | Total estimated GPU memory for the job, including all workers. Minimum 256, maximum `vram_budget_mib` from `info`. The server estimates this when omitted. |
| `timeout_secs` | Execution deadline from 10 to 86,400 seconds. Default 7,200. Time in the queue is excluded. |
| `width`, `height` | 1–16,384 each. Default 1920 × 1080. Blender movies require even dimensions. |
| `start`, `end`, `fps`, `samples` | Inclusive Blender scene frames from 0 to 1,000,000. Default first frame 1, last equal to first. Default 30 fps (1–240) and 48 samples (1–65,536). |
| `engine`, `denoiser` | Blender scene engine `CYCLES` (default, OptiX) or `EEVEE`. Cycles denoising uses `OPTIX` by default, with `OPENIMAGEDENOISE` and `NONE` available. |
| `codec`, `output` | `h264_nvenc` by default. Also `hevc_nvenc`, `av1_nvenc`, `libx264` or `png` where supported. Output is relative to the output directory. Default `render.mp4`, or `render.png` for HTML and PNG. |
| `hw_decode` | Opt into NVDEC for a supported FFmpeg entry. Hardware decoding requires compatible input and filters. |
| `keep_frames`, `resume_from` | Retain Blender PNG checkpoints or mount a previous job's outputs. |

Codec availability depends on the GPU and driver. Pass FFmpeg filters explicitly
when resizing. A script controls its own codecs and dimensions. For example,
these commands use the built-in transcode preset and a custom filter respectively.

```sh
atlas render submit ./clip --kind ffmpeg --entry input.mp4 --hw-decode
atlas render submit ./clip --kind ffmpeg --entry input.mp4 -- \
  -vf scale=-2:720 -c:v h264_nvenc -c:a aac '{output}'
```

## Resume a render

Use `--keep-frames` on the **first** Blender movie job if you may need to
resume it. The default encoding path removes temporary frames as it goes.
For a PNG sequence use `--codec png`. Multiple frames use `frame_0001.png`,
`frame_0002.png` and so on. Automatic resume looks only for top-level
files named `frame_<number>.png`. A single PNG defaults to
`render.png`. To reuse it later, set the matching name on the first job,
for example `--output frame_0001.png` for frame 1.

Submit the same project again with `--resume-from ID` to mount the previous
job's output directory read-only at `/previous`. The source must belong to you,
be terminal and have outputs. Blender reuses matching stamped frames and keeps
new ones. Other runtimes can read `/previous` explicitly.

```sh
atlas render submit ./scene --kind blender --entry scene.blend \
  --start 1 --end 48 --fps 24 --resume-from "$prior_id"
```

Keep project files, entry path, dimensions, fps, sample count, denoiser and
engine consistent. The checkpoint signature excludes the project's `resume/`
directory and external asset libraries. Keep mounted assets unchanged. You
can import untagged PNGs in `resume/frame_0001.png` and similar paths when
retaining frames. The renderer checks dimensions and decodes each image.
You are responsible for matching imported frames to the scene.

## HTTP API

Use the server origin from the client config. Send
`Authorization: Bearer <render-token>` on every request.

| Method and path | Response |
| --- | --- |
| `GET /v1/render` | Server version, caller, GPU and aggregate queue information |
| `POST /v1/render/jobs` | `202` and a job object, or `200` for an identical idempotent retry |
| `GET /v1/render/jobs` | Array of your job summaries with `file_count` |
| `GET /v1/render/jobs/{id}` | Full job object with `outputs` entries containing `path`, `bytes` and `sha256` |
| `GET /v1/render/jobs/{id}/logs` | Plain text snapshot |
| `POST /v1/render/jobs/{id}/cancel` | Updated job object |
| `GET /v1/render/jobs/{id}/files/{path}` | Binary file. URL-encode each path segment separately |
| `DELETE /v1/render/jobs/{id}` | `204` on deletion. A job in use returns `409` |

For submission, send the tar or gzip-compressed tar as the raw request body
with `Content-Type: application/x-tar`. Set `X-Atlas-Job` to standard Base64
of the UTF-8 manifest JSON. The encoded header is limited to 16 KiB.
Chunked uploads are supported. An optional `Idempotency-Key` or CLI
`--idempotency-key` identifies retries for the same owner. Reuse it only with
the same manifest and identical archive bytes. A different request with the
same key returns `409`. Purging a job also removes its retry record.

Poll by `id` every few seconds. Jobs move from `queued` to `running`, then
`succeeded` or `failed`. Cancellation may pass through `cancelling` before
`cancelled`. Check `progress`, `error` and the log. Timestamps are Unix seconds.
A `401` indicates an IP or token mismatch. Unknown jobs, jobs owned by someone
else and unavailable files return `404`. Back off on `429` and check storage
on `507`.

## Operate the queue

The scheduler considers free GPU memory, reservations, temperature, disk space
and the host's `parallel` job limit (1–8). New starts require at least
1536 MiB of available host RAM, 2 GiB free disk space and a GPU temperature
below 84 °C. Uploads require 4 GiB free. If space falls below 1 GiB, workers
stop running jobs. The scheduler rotates owners and prioritizes
the oldest request after a minute. A reservation is an admission estimate.
Measure representative workloads before raising concurrency. Device readings
and `max_gpu_pct` reflect all work on the GPU. NVENC activity is reported
separately as `encoder_pct`. CPU preprocessing, storage and encoder throughput
can each limit GPU utilization.

Set `manage_ml` to `true` only on a host with `atlas-ml.service` where temporary
ML downtime is acceptable. The daemon records a lease before stopping an active
ML worker. It restores that worker once the queue has been idle for about eight seconds.
If the queue is blocked with no running jobs for two minutes, the service restores ML and waits 30 seconds before trying again. It also checks for a leftover lease on restart. A previously inactive worker stays inactive.

If the handoff fails, queued jobs keep their positions and the API remains
available for status and cancellation. The scheduler first restores any ML
worker it attempted to pause, then waits 30 seconds before trying again.
If restoration itself fails, the scheduler reports `lease_retry` and retries
every 30 seconds. Check both service journals if this state persists.

| Limit | Value with the supplied configuration |
| --- | --- |
| Upload | 12 GiB per archive, 90 seconds maximum idle time, three concurrent uploads |
| Unpacked project | 32 GiB and 100,000 archive entries. Only regular files and directories |
| Client queue | 24 nonterminal jobs per owner |
| Container | 6 CPUs, 5120 MiB RAM, 512 processes, 1 GiB temporary filesystem and 512 MiB shared memory |
| Shared `renders.slice` | 6 GiB memory high watermark and 8 GiB maximum for all jobs. The installer preserves an existing slice |
| Blender scene | At most 100,000 frames per job. Retain up to 20,000 PNGs, or 19,999 alongside one movie |
| Artifacts | Up to 20,000 files, with relative paths up to 1024 bytes and directories at most 24 levels deep |

Each job has a directory under `/var/lib/atlas-render/<id>/`. The service
records `state.json`, `input/job.json`, `input/project.tar` and `log` there.
The container writes to `work/` and publishes files under `work/output/`.
After a restart, queued jobs remain queued. Interrupted jobs are marked failed
or cancelled and the daemon inventories recoverable outputs. Verify results
before purging. Jobs stay on disk until purged, and an active resume job keeps
its source in use.

If a job stalls, compare `atlas render info` with `atlas render status ID`.
Check available disk space and VRAM, then inspect `atlas render logs ID` and
the host journal. Lowering the worker count can reduce both VRAM and host
memory pressure. Use the queue to cancel jobs so state and cleanup stay in sync.
### Report progress from a custom job

Write one line to stdout per update. Flush it from the wrapper if Blender writes
to a separate log. Plain text such as `ATLAS_PROGRESS 4/12` still works.

```python
import json

event = dict(seq=17, phase="render", first=601, last=1200,
             completed=143, total=600, last_verified_frame=743, elapsed_s=303)
print("ATLAS_PROGRESS " + json.dumps(event), flush=True)
```

Increase `seq` on each update, including phase changes. Use inclusive frame
numbers and set `total` to `last - first + 1`. Count a frame after its write
finishes and your job has checked it. If writes finish out of order, report
the actual count. Send a new event for encoding even when all frames are done.

Read `structured_progress` and `progress_updated_at` (Unix seconds) with
`atlas render status ID` or `atlas render list`. The time records the latest
accepted update. A long gap alone cannot tell you whether the job stopped.
The job reports these counts. Check the output hashes separately.

For queued jobs, `queue_position` starts at 1 and `admission_wait_reason`
explains the current wait. Position is an estimate. Memory requirements and
fair scheduling can change which job starts next.
