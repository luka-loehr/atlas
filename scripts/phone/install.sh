#!/usr/bin/env bash
# Install a trusted local platform-tools build and a private list of USB serials.
set -euo pipefail
cd "$(dirname "$0")"
: "${1:?absolute path to the atlas-phoned binary}"
: "${2:?absolute path to a private config.json}"
: "${3:?absolute path to the Linux platform-tools adb binary}"
[[ $EUID = 0 && $1 == /* && $2 == /* && $3 == /* && -x "$1" && -r "$2" && -x "$3" ]]
umask 077
units=/etc/systemd/system
rules=/etc/udev/rules.d
if [[ ${4:-} == --trial ]]; then
    units=/run/systemd/system
    rules=/run/udev/rules.d
    [[ ! -e /etc/systemd/system/atlas-phoned.service ]]
elif [[ $# != 3 ]]; then
    exit 2
fi
if ! id atlas-phone >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --home-dir /var/lib/atlas-phone --shell /usr/sbin/nologin atlas-phone
fi
[[ $(id -u atlas-phone) != 0 && $(id -gn atlas-phone) == atlas-phone ]]
install -d -o atlas-phone -g atlas-phone -m 0700 /var/lib/atlas-phone /var/lib/atlas-phone/.android
install -d -o root -g atlas-phone -m 0750 /etc/atlas-phone
install -d -o root -g root -m 0755 /usr/local/lib/atlas-phone
[[ -d $rules ]] || install -d -m 0755 "$rules"
# Use validated serials only. Check the staged files as the actual service
# account before replacing the current rules, configuration or executable.
config=/etc/atlas-phone/config.json
daemon=/usr/local/bin/atlas-phoned
install -m 0640 -o root -g atlas-phone "$2" "$config.new"
install -m 0755 "$1" "$daemon.new"
if ! runuser -u atlas-phone -- "$daemon.new" --check-config "$config.new"; then
    rm -f "$config.new" "$daemon.new"
    exit 1
fi
rule=90-atlas-phone.rules
python3 - "$config.new" > "/etc/atlas-phone/serials.new" <<'PY'
import json, re, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
seen = set()
for device in cfg["devices"]:
    serial = device["serial"]
    if not re.fullmatch(r"[a-zA-Z0-9._-]{1,128}", serial) or serial in seen:
        raise SystemExit("Invalid or duplicate USB serial")
    seen.add(serial)
    print(serial)
if not seen:
    raise SystemExit("No USB devices configured")
PY
while read -r serial; do
    printf 'ACTION=="add|change", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{serial}=="%s", OWNER:="root", GROUP:="atlas-phone", MODE:="0660"\n' "$serial"
done < /etc/atlas-phone/serials.new > "$rules/$rule.new"
mv "$rules/$rule.new" "$rules/$rule"
mv "$config.new" "$config"
mv "$daemon.new" "$daemon"
install -m 0755 "$3" /usr/local/lib/atlas-phone/adb.new
mv /usr/local/lib/atlas-phone/adb.new /usr/local/lib/atlas-phone/adb
install -m 0644 atlas-phone-adb.service atlas-phoned.service "$units/"
if [[ $units == /etc/systemd/system ]]; then
    rm -f /run/systemd/system/atlas-phone-adb.service /run/systemd/system/atlas-phoned.service "/run/udev/rules.d/$rule"
fi
udevadm control --reload
while read -r serial; do
    udevadm trigger --action=change --subsystem-match=usb --attr-match="serial=$serial"
done < /etc/atlas-phone/serials.new
udevadm settle --timeout=10
mv /etc/atlas-phone/serials.new /etc/atlas-phone/serials
systemctl daemon-reload
if [[ $units == /etc/systemd/system ]]; then
    systemctl enable atlas-phone-adb.service atlas-phoned.service
fi
systemctl restart atlas-phone-adb.service atlas-phoned.service
