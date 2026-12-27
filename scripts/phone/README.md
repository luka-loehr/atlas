# Smartphone Automation API

Control named Android phones attached to a Linux host by USB. Each client
sees its assigned phones and takes a short lease on one phone before sending
input, transferring media, recording video or inspecting the screen. Separate
phones can work in parallel. The [CLI reference](../../crates/cli/README.md#phone-automation)
covers every command.

## What a client can do

An authorized client can operate the foreground UI and see what is on screen.
Use dedicated test phones. Keep passwords, private notifications and personal
accounts off them. App allowlists apply to launch, stop, link and share requests.
They cannot confine a tap, swipe or capture to a particular app. Grant access
only to trusted operators. Releasing a lease leaves the app and UI in place.

The service binds a Tailscale IPv4 address on `tailscale0`. Configure your
tailnet policy to allow only the relevant nodes to reach the chosen port.
Each request also needs its own bearer token from the configured IP. Use
different tokens from those used for rendering or photo storage. Keep
the config, USB serials, keys and recordings outside version control.

## Install

1. Install a recent Rust toolchain, systemd, Python 3, udev, `runuser`
   (util-linux), Tailscale and
   the Linux [Android SDK Platform-Tools](https://developer.android.com/tools/releases/platform-tools).
   Enable USB debugging on each phone you own or administer. Use a data cable
   and read its serial locally with `adb devices -l`. Finish any existing ADB
   work and stop the old bridge before the service takes over the USB device.
2. Build from the repository root. Build the client on each submitting machine.

   ```sh
   cargo build --locked --release -p atlas-phoned
   cargo install --locked --path crates/cli
   ```

3. Run this once per client. Substitute the host's address from `tailscale ip -4`.
   It creates a private config and prints only the digest for the server.

   ```sh
   python3 - <<'PY'
   from pathlib import Path
   import hashlib, json, os, secrets
   os.umask(0o077)
   path = Path.home() / ".config/atlas/phone.json"
   path.parent.mkdir(parents=True, exist_ok=True)
   token = secrets.token_urlsafe(48)
   with path.open("x") as f:
       json.dump({"url": "http://<server-tailnet-ipv4>:8792", "token": token}, f)
   print(hashlib.sha256(token.encode()).hexdigest())
   PY
   ```

4. Prepare the following JSON in a private file on the server. Replace both
   IP placeholders, the digest, both USB serials and the sample package IDs.
   For a single phone remove the second device and its name from the client.

   ```json
   {
     "listen": "<server-tailnet-ipv4>:8792",
     "devices": [
       {"name":"demo", "serial":"REPLACE_SERIAL_A", "packages":["org.example.demo"]},
       {"name":"test2", "serial":"REPLACE_SERIAL_B", "packages":[]}
     ],
     "clients": [
       {
         "owner":"operator",
         "ip":"<client-tailnet-ipv4>",
         "sha256":"<lowercase-sha256-of-token>",
         "devices":["demo","test2"]
       }
     ]
   }
   ```

5. Install the service from the repository root using absolute paths.

   ```sh
   sudo scripts/phone/install.sh "$PWD/target/release/atlas-phoned" \
     /etc/atlas-phone/config.json /opt/platform-tools/adb
   systemctl is-active atlas-phone-adb atlas-phoned
   ```

   The installer checks the candidate configuration as the service user before
   replacing the active files. You can also run
   `atlas-phoned --check-config CONFIG.json` locally. This checks the device
   and client mappings without opening a socket or contacting a phone.

   The installer creates a dedicated unprivileged user, serial-specific USB
   rules, a private state directory and two systemd services. The ADB bridge
   has a private network namespace and a local Unix socket under
   `/run/atlas-phone`. Its identity persists in `/var/lib/atlas-phone/.android`.
   Keep that directory private. The HTTP service has no direct USB access.

6. Unlock each device and approve the host's USB debugging prompt on the
   device. For unattended reconnects on a dedicated host choose the option to
   remember the computer. Confirm `ready` from the client. ADB authorization
   remains under device control. See the [Android debugging guide](https://developer.android.com/tools/adb).

## Run a session

```sh
set -eu
atlas phone list
atlas phone status demo
atlas phone lease demo --seconds 120
trap 'atlas phone release demo' EXIT
atlas phone wake demo
atlas phone launch demo org.example.demo
atlas phone ui demo --out screen.xml
atlas phone screen demo --out before.png
atlas phone tap demo 200 480
atlas phone record demo --seconds 5 --out clip.mp4
```

Pick coordinates from the UI hierarchy or a screenshot of the specific
device. Store captures privately. The API does not expose a shell, APK
installation, arbitrary device filesystem reads or clipboard reads. Use
`atlas phone text demo` with a single line of supported ASCII on stdin.
`atlas phone key demo paste` requests a paste from the phone's own clipboard.

### Add, rename or remove a phone

Use a unique, stable name of 1–64 ASCII letters, numbers, underscores or
hyphens. Map it to the exact USB serial and list the allowed third-party
app IDs. Add that name to each authorized client's `devices` array. Use
separate clients for operators who should contend for a lease. An empty
package list still permits input and screen capture.

For a rename, update both the device entry and every referring client.
To revoke a client remove its entry, or replace its digest to rotate its key.
Wait for active recordings and uploads to finish, then rerun the installer
with the updated private config. This regenerates the USB rules and restarts
both services. Unplug a retired phone and revoke USB debugging authorization
on that phone. A previously configured phone can be unplugged and reattached
without restarting Atlas. New serials always require explicit enrollment.

The API polls USB state every three seconds. A missing cable reports
`disconnected`, a pending authorization reports `unauthorized`, and an
unusable transport reports `offline` or `unavailable`. Check the cable,
the device prompt and both services with
`journalctl -u atlas-phone-adb -u atlas-phoned -n 50`. A bridge restart or a
changed USB transport clears the lease. Wait for `ready` and acquire a fresh
lease. No input is replayed after a disconnect.

## HTTP reference

Use the origin from the phone client config. Send
`Authorization: Bearer <phone-token>` on every request. Send JSON bodies
with `Content-Type: application/json`. Path names below are relative to
`/v1/phones`.

| Request | Result |
| --- | --- |
| `GET /v1/phones` | Server version, caller and scoped device list |
| `GET /{name}` | Name, state, packages, busy and recording flags, remaining lease seconds and whether the caller holds it |
| `POST /{name}/lease` | Acquire or renew with `{"seconds":120}`. Send `{}` for the default. Range 1–900 seconds |
| `DELETE /{name}/lease` | Release an idle lease |
| `POST /{name}/action` | One action object, returning `{"ok":true}` on completion |
| `GET /{name}/screen` | PNG screenshot |
| `GET /{name}/ui` | UI Automator XML |
| `POST /{name}/record` | MP4 video, for example `{"seconds":10,"bitrate_mbps":8}` |
| `POST /{name}/media/{filename}` | Raw media body. Returns the generated path, byte count and MediaStore URI |

An active lease is required for every operation below the lease routes.
One ordinary action may run alongside one recording per phone. Reserve
at least the recording duration plus two seconds on the lease. Recording
length is 1–90 seconds at 1–16 Mbps. Allow time for the final file transfer.

| Action value | Other JSON fields |
| --- | --- |
| `tap` | `x`, `y` in pixels |
| `swipe` | `x`, `y`, `x2`, `y2`, optional `duration_ms` from 1 to 10000 |
| `key` | `key`, see `atlas phone key --help` for names |
| `text` | `text` with 1–256 ASCII letters, digits, spaces or `.,_@:+-/=` |
| `wake`, `sleep`, `reset-rotation` | No arguments |
| `rotate` | `rotation` in degrees, 0, 90, 180 or 270 |
| `launch`, `stop` | `package` |
| `open` | `package` and a simple HTTPS `url` |
| `share` | `package` and the uploaded media `uri` on this device |

Example input body is `{"action":"tap","x":200,"y":480}`. Coordinates
must be between 0 and 16383. Wait for the next screen or UI before making
decisions. A successful command means Android accepted the operation.
Verify the result before retrying an action with external effects.

Uploads are limited to 512 MiB. Use a name with 1–96 ASCII letters, digits,
underscores or hyphens followed by an MP4, PNG, JPEG or WebP extension.
The service checks the header, assigns a random prefix and indexes the
file in `Movies/Atlas` or `Pictures/Atlas`. Uploaded files remain on the device.
Share requests use a MediaStore URI from these directories to open a target
app's composer. Screen recording and UI capture use temporary files.

Expect `401` for authentication failures, `403` for a prohibited app,
`404` for an unknown or unassigned phone, `409` for lease or operation
conflicts and `503` for an unavailable phone. A bridge failure can return
`502` or `504`. Inspect the current state before retrying.
