#!/usr/bin/env bash
# Monitor root and independently mounted storage pools. Never sum their
# capacities. A loop device can share its physical storage with root.
#
#   ./disk-guard.sh                 check + alert if needed   (what the timer runs)
#   ./disk-guard.sh --status        print current state, never alerts
#   ./disk-guard.sh --require-free  exit 1 if below the build floor (pre-build gate)
#   ./disk-guard.sh --json          machine-readable state on stdout
#
# Alerts go to the journal at err priority.
# State lives in $STATE_DIR so the next run can measure the burn rate.
#
# This guard only measures and reports. It never deletes anything and never
# touches ~/photos, ~/drive/blobs, Postgres or /srv/backups.

set -uo pipefail
umask 077

MOUNT="${DISK_GUARD_MOUNT:-/}"
# HOME may be unset in a CI step or a systemd unit without User=. Prefer
# /var/lib/atlas/health when writable, else per-UID runtime dir (never shared /var/tmp).
if [[ -n "${DISK_GUARD_STATE_DIR:-}" ]]; then
    STATE_DIR="$DISK_GUARD_STATE_DIR"
elif [[ -n "${HOME:-}" ]]; then
    STATE_DIR="$HOME/atlas-health"
elif [[ -w /var/lib/atlas/health ]]; then
    STATE_DIR="/var/lib/atlas/health"
else
    STATE_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/atlas-health"
fi
STATE="$STATE_DIR/disk-guard.state"
JSON="$STATE_DIR/disk.json"

# Alert thresholds, percent used (df's Use%).
WARN_PCT="${DISK_GUARD_WARN_PCT:-85}"
CRIT_PCT="${DISK_GUARD_CRIT_PCT:-90}"
EMERG_PCT="${DISK_GUARD_EMERG_PCT:-95}"

# The floor. Builds refuse to start below this much free space. See README for
# how the number was chosen — it is a decision, not a guess, and changing it
# means redoing that arithmetic.
FLOOR_GIB="${DISK_GUARD_FLOOR_GIB:-80}"

# Trend trigger: alert while still green if the current burn rate would eat the
# way down to the floor within this many minutes. This is the part that would
# have caught 2026-07-27 — the box was at 75% and perfectly "fine" at the point
# where it was already 50 minutes from the floor.
PROJECT_MIN="${DISK_GUARD_PROJECT_MIN:-60}"

# Re-send an unchanged alert at most this often (seconds).
RENOTIFY_SEC="${DISK_GUARD_RENOTIFY_SEC:-21600}" # 6 h

# Free-text appended to every report. Used by the self-test so a deliberately
# provoked alert is distinguishable from a real one by whoever receives it.
NOTE="${DISK_GUARD_NOTE:-}"

GIB=$((1024 * 1024 * 1024))

mode=check
case "${1:-}" in
    --status) mode=status ;;
    --require-free) mode=require ;;
    --json) mode=json ;;
    "") ;;
    *) echo "usage: $0 [--status|--require-free|--json]" >&2; exit 2 ;;
esac

# --- measure ---------------------------------------------------------------

export LC_ALL=C
measure() {
    local row
    row=$(df -B1 --output=size,used,avail -- "$1" | tail -1) || return 1
    read -r total used avail <<< "$row"
    [[ $total =~ ^[0-9]+$ && $used =~ ^[0-9]+$ && $avail =~ ^-?[0-9]+$ ]] || return 1
    ((used + avail > 0))
}
measure "$MOUNT" || { echo "disk-guard: cannot read df for $MOUNT" >&2; exit 2; }

# df's Use% is used/(used+avail): it excludes the root-reserved blocks from the
# denominator, so it is the number a non-root writer actually runs out against.
pct=$(( (used * 100 + (used + avail) - 1) / (used + avail) ))
avail_gib=$((avail / GIB))
used_gib=$((used / GIB))
total_gib=$((total / GIB))
now=$(date +%s)

# --- burn rate since the previous sample ------------------------------------

prev_ts=0 prev_used=0 prev_proj_hot=0 last_alert_ts=0 last_alert_level=ok
if [[ -r "$STATE" && ! -L "$STATE" ]]; then
    while IFS='=' read -r k v; do
        case "$k" in
            prev_ts)         [[ "$v" =~ ^[0-9]+$ ]] && prev_ts="$v" ;;
            prev_used)       [[ "$v" =~ ^[0-9]+$ ]] && prev_used="$v" ;;
            prev_proj_hot)   [[ "$v" =~ ^[01]$ ]]   && prev_proj_hot="$v" ;;
            last_alert_ts)   [[ "$v" =~ ^[0-9]+$ ]] && last_alert_ts="$v" ;;
            last_alert_level)
                case "$v" in
                    ok|warn|critical|emergency) last_alert_level="$v" ;;
                esac
                ;;
        esac
    done < "$STATE"
fi

burn_gib_min="0.00" burn_bytes_min=0 proj_min=-1
if ((prev_ts > 0 && now > prev_ts)); then
    dt=$((now - prev_ts))
    # Only trust a window that is neither a double-fire nor a reboot-sized gap.
    if ((dt >= 30 && dt <= 3600)); then
        burn_bytes_min=$(((used - prev_used) * 60 / dt))
        burn_gib_min=$(awk -v b="$burn_bytes_min" -v g="$GIB" 'BEGIN{printf "%.2f", b/g}')
        if ((burn_bytes_min > 0)); then
            headroom=$((avail - FLOOR_GIB * GIB))
            ((headroom < 0)) && headroom=0
            proj_min=$((headroom / burn_bytes_min))
        fi
    fi
fi

# --- classify ---------------------------------------------------------------

level=ok reason="${pct}% used, ${avail_gib} G free"
if ((pct >= EMERG_PCT)); then
    level=emergency reason="${pct}% used — only ${avail_gib} G free"
elif ((pct >= CRIT_PCT)); then
    level=critical reason="${pct}% used — ${avail_gib} G free"
elif ((pct >= WARN_PCT)); then
    level=warn reason="${pct}% used — ${avail_gib} G free"
fi
# The floor outranks a mere warning: 85-89% used with less than the floor free
# is critical, not warn.
if ((avail_gib < FLOOR_GIB)) && [[ $level == ok || $level == warn ]]; then
    level=critical reason="${avail_gib} G free is below the ${FLOOR_GIB} G build floor"
fi
# Trend: green now, but arriving at the floor soon. Requires TWO consecutive
# hot samples. A single one is not evidence: a finishing build releases its
# intermediates, so one interval can read 1.9 G/min while the next reads
# negative. Observed on 2026-07-27 — 179 G free, then 173 G, then 180 G within
# three minutes. Two samples means ~10 minutes of sustained burn, which at the
# worst rate seen costs ~18 G of the 80 G floor headroom. That is the price of
# not crying wolf.
proj_hot=0
((proj_min >= 0 && proj_min <= PROJECT_MIN)) && proj_hot=1
if [[ $level == ok ]] && ((proj_hot && prev_proj_hot)); then
    level=warn
    reason="${pct}% used, ${avail_gib} G free, but burning ${burn_gib_min} G/min for two intervals running — ${proj_min} min from the ${FLOOR_GIB} G floor"
fi

rank() { case "$1" in ok) echo 0 ;; warn) echo 1 ;; critical) echo 2 ;; emergency) echo 3 ;; esac; }

# Only the primary mount has a build floor and trend. Explicitly configured
# pools must be mounted. Auto-detected pools are optional on smaller hosts.
primary_level=$level
primary_used=$used
pools=()
details=""
if [[ $mode != require ]]; then
    IFS=: read -r -a paths <<< "${DISK_GUARD_POOLS-/var/lib/kiste:/var/lib/atlas-render:/srv/bulk:/srv/bulk-backup}"
    for path in ${paths[@]+"${paths[@]}"}; do
        [[ -n "$path" && "$path" != "$MOUNT" ]] || continue
        if ! mountpoint -q -- "$path"; then
            [[ -n "${DISK_GUARD_POOLS+x}" ]] || continue
            severity=critical summary="not mounted"
            used=0 avail=0 total=0 percent=-1
        elif measure "$path"; then
            percent=$(((used * 100 + used + avail - 1) / (used + avail)))
            severity=ok
            if ((percent >= EMERG_PCT)); then severity=emergency
            elif ((percent >= CRIT_PCT)); then severity=critical
            elif ((percent >= WARN_PCT)); then severity=warn
            fi
            summary="$percent% used, $((avail/GIB)) G free"
        else
            severity=critical summary="unreadable"
            used=0 avail=0 total=0 percent=-1
        fi
        pools+=("$path" "$severity" "$percent" "$used" "$avail" "$total")
        details+="  $path $severity — $summary"$'\n'
        if [[ $severity != ok ]]; then
            reason+=" | $path $severity — $summary"
            if (($(rank "$severity") > $(rank "$level"))); then level=$severity; fi
        fi
    done
fi
line="disk-guard: $level — $MOUNT $reason (primary burn ${burn_gib_min} G/min)"

# --- write state + json (check mode owns the sample; the others must not
#     disturb the burn-rate window) ---------------------------------------

write_json() {
    mkdir -p -m 700 "$STATE_DIR" || return 1
    local tmp
    tmp=$(mktemp "$STATE_DIR/.disk.json.XXXXXX") || return 1
    if ! python3 - "$now" "$MOUNT" "$level" "$primary_level" "$pct" "$used_gib" \
        "$avail_gib" "$total_gib" "$FLOOR_GIB" "$burn_gib_min" "$proj_min" "$reason" \
        ${pools[@]+"${pools[@]}"} > "$tmp" <<'PYJSON'
import datetime, json, sys

(ts, mount, level, primary, pct, used, free, size, floor, rate, eta, reason, *rows) = sys.argv[1:]
pools = []
for i in range(0, len(rows), 6):
    path, severity, percent, u, f, s = rows[i:i+6]
    pools.append(dict(mount=path, level=severity,
                      percent_used=None if percent == "-1" else int(percent),
                      used_bytes=int(u), free_bytes=int(f), total_bytes=int(s)))
stamp = datetime.datetime.fromtimestamp(int(ts), datetime.timezone.utc)
print(json.dumps(dict(checked_at=stamp.strftime("%FT%TZ"), mount=mount,
                      level=level, primary_level=primary, percent_used=int(pct),
                      used_gib=int(used), free_gib=int(free), total_gib=int(size),
                      floor_gib=int(floor), burn_gib_per_min=float(rate),
                      minutes_to_floor=int(eta), reason=reason, pools=pools), indent=2))
PYJSON
    then
        rm -f "$tmp"
        return 1
    fi
    mv -fT "$tmp" "$JSON" || { rm -f "$tmp"; return 1; }
}

case "$mode" in
    status)
        echo "$line"
        printf '%s' "$details"
        echo "floor ${FLOOR_GIB} G; thresholds ${WARN_PCT}/${CRIT_PCT}/${EMERG_PCT}%"
        ((proj_min >= 0)) && echo "projected ${proj_min} min to the floor at the current rate"
        exit 0
        ;;
    json)
        write_json || exit 2
        cat "$JSON" || exit 2
        exit 0
        ;;
    require)
        if ((avail_gib < FLOOR_GIB)); then
            echo "disk-guard: REFUSING — ${avail_gib} G free on $MOUNT is below the ${FLOOR_GIB} G floor." >&2
            exit 1
        fi
        echo "disk-guard: ok — ${avail_gib} G free (floor ${FLOOR_GIB} G)"
        exit 0
        ;;
esac

# --- check mode: decide whether to alert ------------------------------------

echo "$line"
printf '%s' "$details"
write_json || exit 2

send=0 kind=""
if [[ $level != ok ]]; then
    if (($(rank "$level") > $(rank "$last_alert_level"))); then
        send=1 kind=escalation
    elif ((now - last_alert_ts >= RENOTIFY_SEC)); then
        send=1 kind=reminder
    fi
elif [[ $last_alert_level != ok ]]; then
    send=1 kind=recovery
fi

if ((send)); then
    if [[ $kind == recovery ]]; then
        report="atlas storage recovered. $MOUNT is at ${pct}% used, ${avail_gib} G free of ${total_gib} G. Previous alert level was ${last_alert_level}."
    else
        report="atlas storage ${level}${kind:+ (${kind})}: ${reason}. Primary $MOUNT has ${used_gib} G used of ${total_gib} G, ${avail_gib} G free, burning ${burn_gib_min} G/min."
        ((proj_min >= 0)) && report+=" At that rate the ${FLOOR_GIB} G build floor is ${proj_min} min away."
    fi
    [[ -n $NOTE ]] && report="$NOTE $report"
    # "<3>" is journald's err priority prefix (SyslogLevelPrefix defaults to yes),
    # so the alert shows up in `journalctl -p err -b`. Run by hand it prints
    # literally; that is the only cost.
    echo "<3>$report" >&2
    last_alert_ts=$now last_alert_level=$level
fi

state_tmp=$(mktemp "$STATE_DIR/.disk-guard.state.XXXXXX") || exit 2
if ! cat > "$state_tmp" <<EOF
prev_ts=$now
prev_used=$primary_used
prev_proj_hot=$proj_hot
last_alert_ts=$last_alert_ts
last_alert_level=$last_alert_level
EOF
then
    rm -f "$state_tmp"
    exit 2
fi
mv -fT "$state_tmp" "$STATE" || exit 2

# The timer accepts a reported critical level (1). Measurement errors exit 2.
case "$level" in emergency | critical) exit 1 ;; *) exit 0 ;; esac
