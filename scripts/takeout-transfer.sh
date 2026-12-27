#!/usr/bin/env bash
# Move completed Google Takeout ZIPs from a Mac to a Linux Atlas host.
# Matching SHA-256 means the remote already has these bytes. A different
# archive with the same name is a conflict. Keep both copies for the owner.
set -u
DL="$HOME/Downloads"
HOST="${ATLAS_SSH_HOST:-atlas}"
REMOTE_DIR="${REMOTE_DIR:-takeout/photos}"
PHOTOS_GLOB="${TAKEOUT_GLOB:-takeout-*.zip}"

canonical() {
  basename "$1" | sed -E 's/ \(([0-9]+)\)\.zip$/.zip/'
}

# Include the inode and change times so a replaced or growing file is kept.
identity() {
  [ -f "$1" ] && [ ! -L "$1" ] && [ ! -e "$1.crdownload" ] && stat -f '%z:%d:%i:%m:%c' "$1"
}

remote() {
  ssh -o ConnectTimeout=15 -- "$HOST" "$1"
}

# Modern rsync protects argument boundaries over SSH. Apple's openrsync
# lacks -s and needs the remote path quoted for the remote shell instead.
send_stage() {
  if rsync -s --version >/dev/null 2>&1; then
    rsync -a -s --timeout=120 -- "$1" "$HOST:$2"
  else
    rsync -a --timeout=120 -- "$1" "$HOST:$(printf '%q' "$2")"
  fi
}

transfer() (
  local zip=$1 stamp size name dest dir result staged="" temp digest event
  stamp=$(identity "$zip") || return 0
  size=${stamp%%:*}
  [ "$size" -ge 1000000 ] || return 0
  sleep 3
  [ "$(identity "$zip")" = "$stamp" ] || return 0
  name=$(canonical "$zip") || return 1
  dest=$(printf '%q' "$REMOTE_DIR/$name")
  dir=$(printf '%q' "$REMOTE_DIR")

  # The destination directory must exist. Write new data only to a unique
  # staging file, excluded from the bulk backup until it is complete.
  if ! result=$(remote "if [ -L $dest ]; then exit 1
    elif [ -f $dest ]; then echo existing
    elif [ -e $dest ]; then exit 1
    else mktemp -- $dir/.atlas-takeout.XXXXXXXXXXXX.part
    fi"); then
    echo "REMOTE-CHECK-FAIL $name — local copy kept"
    return 1
  fi
  if [[ $result == "$REMOTE_DIR"/.atlas-takeout.????????????.part ]]; then
    staged=$result
    temp=$(printf '%q' "$staged")
    trap 'remote "rm -f -- $temp" || echo "STAGING-CLEANUP-FAIL $name"' EXIT
    echo "TRANSFER-START $name → $HOST"
    if ! send_stage "$zip" "$staged"; then
      echo "TRANSFER-FAIL $name — local copy kept"
      return 1
    fi
  elif [ "$result" != existing ]; then
    echo "REMOTE-CHECK-FAIL $name — local copy kept"
    return 1
  fi

  if ! digest=$(shasum -a 256 < "$zip") || [ "$(identity "$zip")" != "$stamp" ]; then
    echo "LOCAL-CHECK-FAIL $name — local copy kept"
    return 1
  fi
  digest=${digest%% *}
  [[ $digest =~ ^[0-9a-f]{64}$ ]] || return 1
  if [ -n "$staged" ]; then
    # Link only the verified bytes. ln -T fails atomically if another
    # transfer created the destination after the initial check.
    if ! remote "sum=\$(sha256sum < $temp) && [ \"\${sum%% *}\" = $digest ] && ln -T -- $temp $dest"; then
      echo "TRANSFER-VERIFY-FAIL $name — failed checksum or publish, local copy kept"
      return 1
    fi
    event=TRANSFERRED
  else
    if ! result=$(remote "[ -f $dest ] && [ ! -L $dest ] && sha256sum < $dest") ||
       ! [[ ${result%% *} =~ ^[0-9a-f]{64}$ ]]; then
      echo "REMOTE-CHECK-FAIL $name — local copy kept"
      return 1
    fi
    if [ "${result%% *}" != "$digest" ]; then
      echo "COLLISION $zip → $HOST:$REMOTE_DIR/$name — different contents, both kept. Rename or restart to retry."
      return 3
    fi
    event=DUPLICATE-SKIP
  fi

  if [ "$(identity "$zip")" != "$stamp" ] || ! rm -- "$zip"; then
    echo "LOCAL-CLEANUP-SKIPPED $name — source changed or could not be removed"
    return 1
  fi
  echo "$event $name — matched SHA-256 on $HOST, removed local copy"
)

case "${1:-}" in
  ""|--once) ;;
  *) echo "usage: takeout-transfer.sh [--once]" >&2; exit 2 ;;
esac
# Do not rehash a conflicting multi-gigabyte ZIP on every poll.
collisions=("")
shopt -s nullglob
while true; do
  rc=0
  for zip in "$DL"/$PHOTOS_GLOB; do
    for blocked in "${collisions[@]}"; do
      [ "$blocked" != "$zip" ] || continue 2
    done
    transfer "$zip" || {
      [ "$?" != 3 ] || collisions+=("$zip")
      rc=1
    }
  done
  [ "${1:-}" != --once ] || exit "$rc"
  sleep 30
done
