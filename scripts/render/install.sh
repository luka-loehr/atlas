#!/usr/bin/env bash
# Install an already built binary, image and operator-supplied configuration.
set -euo pipefail
cd "$(dirname "$0")"
: "${1:?pass an absolute path to the atlas-renderd binary}"
: "${2:?pass an absolute path to the private config.json}"
[[ $EUID = 0 && -x "$1" && -r "$2" ]]
if ! getent group atlas-jobs >/dev/null; then groupadd -g 65532 atlas-jobs; fi
[[ $(getent group atlas-jobs | cut -d: -f3) = 65532 ]]
if ! id atlas-render >/dev/null 2>&1; then
    useradd --system --gid atlas-jobs --no-create-home --home-dir /var/lib/atlas-render --shell /usr/sbin/nologin atlas-render
fi
[[ $(id -u atlas-render) != 65532 ]]
install -d -o atlas-render -g atlas-jobs -m 0700 /var/lib/atlas-render
install -d -o root -g atlas-jobs -m 0750 /etc/atlas-render /etc/atlas-render/docker
install -m 0640 -o root -g atlas-jobs "$2" /etc/atlas-render/config.json.new
mv /etc/atlas-render/config.json.new /etc/atlas-render/config.json
install -m 0755 "$1" /usr/local/bin/atlas-renderd.new
mv /usr/local/bin/atlas-renderd.new /usr/local/bin/atlas-renderd
install -Dm755 atlas-render-release /usr/local/libexec/atlas-render-release
install -Dm644 atlas-render.rules /etc/polkit-1/rules.d/49-atlas-render.rules
install -m644 atlas-renderd.service /etc/systemd/system/
if [[ ! -e /etc/systemd/system/renders.slice ]]; then
    install -m644 renders.slice /etc/systemd/system/
fi
systemctl daemon-reload
systemctl enable atlas-renderd.service
systemctl restart atlas-renderd.service
