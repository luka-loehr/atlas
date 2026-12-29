# Atlas tailnet listener

The GPU and phone services listen on a fixed Tailscale IPv4 address and
bind the socket to the Linux interface named `tailscale0`. Restarting
Tailscale can replace the interface while keeping the same IP address.
The kernel still associates the original socket with the previous interface
index.

The listener checks its binding every three seconds. When the device goes
away it closes the affected listener and retries the same address on
`tailscale0`. The process retains its router, application state and workers.
Existing network requests can still be interrupted. Check a job's status
before resubmitting it. If the machine's assigned address changes, update the
service configuration before restarting the service.

## Test interface replacement

Run the integration test in a disposable Linux network and mount namespace.
It requires iproute2 and mount privileges within that namespace. The test
checks that the listener closes when the interface disappears and returns on
the new interface index. It refuses to modify an existing Tailscale device.

Build the trusted test executable as an ordinary user. Cargo prints its
path in the output of this command.

```sh
cargo test --locked -p atlas-tailnet --test replacement --no-run
```

Set `TEST_BIN` to that exact executable path before running the test.
The private sysfs mount shows only interfaces in the test namespace.

```sh
sudo unshare --mount --net --propagation private -- sh -ec '
  mount -t sysfs -o ro,nosuid,nodev,noexec sysfs /sys
  test ! -e /sys/class/net/tailscale0
  exec "$1" --ignored --nocapture
' testns "${TEST_BIN:?Set TEST_BIN to the compiled test path}"
```
