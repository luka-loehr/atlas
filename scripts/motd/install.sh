#!/usr/bin/env bash
# Install/refresh the compact Atlas SSH MOTD banner and `atlas-status` CLI.
#
#   ./install.sh                    install and silence stock distro MOTD noise
#   ./install.sh --keep-stock-motd  install alongside existing /etc/update-motd.d scripts
set -euo pipefail
cd "$(dirname "$0")"

keep_stock=0
[ "${1:-}" = "--keep-stock-motd" ] && keep_stock=1

sudo install -d -m 0755 /etc/atlas
if [ ! -f /etc/atlas/motd.env ]; then
  sudo install -o root -g root -m 0644 motd.env.example /etc/atlas/motd.env
fi

if [ -d /etc/update-motd.d ]; then
  sudo rm -f /etc/update-motd.d/00-atlas
  if [ "$keep_stock" = 0 ]; then
    if [ -f /etc/default/motd-news ]; then
      sudo sed -i 's/^ENABLED=.*/ENABLED=0/' /etc/default/motd-news
    fi
    sudo systemctl disable --now motd-news.timer 2>/dev/null || true
    for f in /etc/update-motd.d/*; do
      [ -e "$f" ] && [ ! -L "$f" ] && sudo chmod -x "$f" 2>/dev/null || true
    done
    sudo rm -f /etc/motd /run/motd.dynamic 2>/dev/null || true
  fi
fi

sudo install -o root -g root -m 0755 status.sh /usr/local/bin/atlas-status
if [ -d /etc/update-motd.d ]; then
  sudo ln -sf /usr/local/bin/atlas-status /etc/update-motd.d/00-atlas
fi

echo "Installed /usr/local/bin/atlas-status and /etc/update-motd.d/00-atlas."
echo "  run now:  atlas-status"
echo "  json:     atlas-status --json"
echo "  config:   /etc/atlas/motd.env"
