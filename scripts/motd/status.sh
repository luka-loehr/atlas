#!/usr/bin/env bash
# atlas-status — compact four-line homelab summary for SSH login (MOTD) and CLI.
#
#   atlas-status            ANSI-styled four-line banner
#   atlas-status --plain    plain ASCII/UTF-8 without ANSI escapes
#   atlas-status --json     machine-readable snapshot
#
# Auto-detects OS, kernel, CPU model/threads, optional NVIDIA GPU, RAM, swap or
# zram, Linux memory PSI, root/bulk/backup mounts, backup snapshot & alert
# state, systemd units, optional TCP listeners, optional hypervisor VM count,
# and pending kernel reboots. Optional overrides live in /etc/atlas/motd.env.
set -uo pipefail
export LC_ALL=C

# shellcheck disable=SC1091
[ -r /etc/atlas/motd.env ] && . /etc/atlas/motd.env

MODE="ansi"
case "${1:-}" in
  --plain) MODE="plain" ;;
  --json)  MODE="json" ;;
  "")      [ -n "${NO_COLOR:-}" ] && MODE="plain" ;;
  *)       echo "usage: atlas-status [--plain|--json]" >&2; exit 2 ;;
esac

B=$'\033[1m'; D=$'\033[2m'; G=$'\033[32m'; Y=$'\033[33m'; R=$'\033[31m'; N=$'\033[0m'
if [ "$MODE" != "ansi" ]; then B=""; D=""; G=""; Y=""; R=""; N=""; fi
dot="${D}·${N}"

title=${ATLAS_MOTD_TITLE:-Atlas}
host=${ATLAS_MOTD_HOST:-$(hostname -s 2>/dev/null || hostname)}
os=$(. /etc/os-release 2>/dev/null && printf "%s" "${PRETTY_NAME:-Linux}")
kern=$(uname -r | sed 's/-generic$//')

up_s=$(cut -d. -f1 /proc/uptime 2>/dev/null || echo 0)
up_d=$((up_s / 86400)); up_h=$(( (up_s % 86400) / 3600 )); up_m=$(( (up_s % 3600) / 60 ))
if [ "$up_d" -gt 0 ]; then up="${up_d}d ${up_h}h"; else up="${up_h}h ${up_m}m"; fi

threads=$(nproc 2>/dev/null || echo 1)
cpu_model=$(awk -F': *' '/^model name/ {print $2; exit}' /proc/cpuinfo 2>/dev/null \
  | sed -E 's/\(R\)|\(TM\)//g; s/[0-9]+th Gen Intel Core //; s/Intel Core //; s/AMD //; s/ [0-9]+-Core Processor//; s/ CPU @.*//; s/ @.*//; s/  +/ /g; s/^ +| +$//g')
cpu_label="${cpu_model:-CPU} (${threads}T)"

load=$(awk '{print $1}' /proc/loadavg 2>/dev/null || echo "0.00")
cpu_c=""
for z in /sys/class/hwmon/hwmon*; do
  hname=$(cat "$z/name" 2>/dev/null || true)
  case "$hname" in
    coretemp|k10temp|zenpower|cpu_thermal)
      if [ -r "$z/temp1_input" ]; then
        cpu_c=$(( $(cat "$z/temp1_input") / 1000 ))
        break
      fi
      ;;
  esac
done

gpu_header=""
gpu_stat=""
gpu_name=""; gpu_temp=""; gpu_used=""; gpu_tot=""
if command -v nvidia-smi >/dev/null 2>&1; then
  gname="" gt="" gu="" gm=""
  IFS=, read -r gname gt gu gm < <(timeout 0.4 nvidia-smi --query-gpu=name,temperature.gpu,memory.used,memory.total --format=csv,noheader,nounits 2>/dev/null | head -n1) || true
  gname=$(printf "%s" "${gname:-}" | sed -E 's/^NVIDIA GeForce //; s/^NVIDIA //; s/^ +| +$//g')
  gt=${gt// /}; gu=${gu// /}; gm=${gm// /}
  if [[ -n "$gname" && "$gm" =~ ^[0-9]+$ && "$gu" =~ ^[0-9]+$ && "$gt" =~ ^[0-9]+$ ]]; then
    gpu_gib=$(( (gm + 512) / 1024 ))
    gpu_name="$gname"; gpu_temp="$gt"; gpu_used="$gu"; gpu_tot="$gm"
    gpu_header=" ${dot} ${gname} (${gpu_gib} GiB)"
    gpu_stat=" ${dot} gpu ${gt}°C (${gu}/${gm} MiB)"
  fi
fi

read -r mem_tot mem_used mem_avail sw_tot sw_used < <(awk '
  /^MemTotal:/     {mt=$2}
  /^MemAvailable:/ {ma=$2}
  /^SwapTotal:/    {st=$2}
  /^SwapFree:/     {sf=$2}
  END {
    printf "%.1f %.1f %.1f %.1f %.1f\n", mt/1048576, (mt-ma)/1048576, ma/1048576, st/1048576, (st-sf)/1048576
  }' /proc/meminfo)

sw_kind="swap"
grep -q '^/dev/zram' /proc/swaps 2>/dev/null && sw_kind="zram"
psi=$(awk '/^full /{sub(/avg10=/,"",$2); print $2}' /proc/pressure/memory 2>/dev/null || echo "0.00")

disk_info() {
  df -h --output=pcent,avail "$1" 2>/dev/null \
    | awk -v extra="${2:-}" 'NR==2 {gsub(/ /,"",$1); gsub(/ /,"",$2); printf "%s (%s free%s)", $1, $2, extra}'
}

root_label="root"
if [ -b /dev/nvme0n1 ] || [ -d /sys/block/nvme0n1 ]; then root_label="nvme"; fi
storage_parts=("${root_label} $(disk_info /)")

for pool in /var/lib/kiste /var/lib/atlas-render; do
  if mountpoint -q "$pool" 2>/dev/null; then
    storage_parts+=("${pool##*/} $(disk_info "$pool")")
  fi
done

bulk_dir=${ATLAS_MOTD_BULK:-/srv/bulk}
if [ -n "$bulk_dir" ] && mountpoint -q "$bulk_dir" 2>/dev/null; then
  storage_parts+=("bulk $(disk_info "$bulk_dir")")
fi

backup_dir=${ATLAS_MOTD_BACKUP:-/srv/bulk-backup}
snaps=""
if [ -n "$backup_dir" ] && mountpoint -q "$backup_dir" 2>/dev/null; then
  if command -v jq >/dev/null 2>&1 && [ -r /var/lib/atlas-bulk-backup/status.json ]; then
    snaps=$(jq -r '.snapshots // empty' /var/lib/atlas-bulk-backup/status.json 2>/dev/null || true)
  fi
  storage_parts+=("backup $(disk_info "$backup_dir" "${snaps:+, ${snaps} snaps}")")
fi

storage_str=${storage_parts[0]}
for ((i = 1; i < ${#storage_parts[@]}; i++)); do
  storage_str+=" ${dot} ${storage_parts[$i]}"
done

default_units="atlas-server.service:atlas atlas-ml.service:ml atlas-renderd.service:render atlas-phoned.service:phone atlas-postgres.service:pg tailscaled.service:tailscale"
read -r -a unit_specs <<< "${ATLAS_MOTD_UNITS:-$default_units} ${ATLAS_MOTD_EXTRA_UNITS:-}"
units=(); names=()
for spec in "${unit_specs[@]}"; do
  [ -n "$spec" ] || continue
  u=${spec%%:*}; n=${spec#*:}
  # Skip optional default units (like tailscaled) if not installed at all.
  # Check filesystem unit paths first to avoid spawning `systemctl list-unit-files` per unit.
  [ -f "/etc/systemd/system/$u" ] \
    || [ -f "/usr/lib/systemd/system/$u" ] \
    || [ -f "/lib/systemd/system/$u" ] \
    || [ -f "/run/systemd/system/$u" ] \
    || systemctl list-unit-files "$u" --no-legend 2>/dev/null | grep -q . \
    || continue
  units+=("$u"); names+=("$n")
done

svcs_ok=(); svcs_bad=()
if [ "${#units[@]}" -gt 0 ]; then
  mapfile -t states < <(systemctl is-active "${units[@]}" 2>/dev/null || true)
  for i in "${!names[@]}"; do
    if [ "${states[$i]:-}" = "active" ]; then svcs_ok+=("${names[$i]}"); else svcs_bad+=("${names[$i]}"); fi
  done
fi

if [ -n "${ATLAS_MOTD_EXTRA_PORTS:-}" ]; then
   listeners=$(ss -tln 2>/dev/null || true)
  read -r -a port_specs <<< "$ATLAS_MOTD_EXTRA_PORTS"
  for pspec in "${port_specs[@]}"; do
    [ -n "$pspec" ] || continue
    port=${pspec%%:*}; pname=${pspec#*:}
    if grep -qE ":${port}[[:space:]]" <<<"$listeners"; then svcs_ok+=("$pname"); else svcs_bad+=("$pname"); fi
  done
fi

svc_str=""
if [ "${#svcs_ok[@]}" -gt 0 ]; then
  svc_str="${G}${svcs_ok[*]}${N}"; svc_str=${svc_str// /, }
fi
if [ "${#svcs_bad[@]}" -gt 0 ]; then
  bad_str="${R}down: ${svcs_bad[*]}${N}"
  svc_str="${svc_str:+${svc_str} ${dot} }${bad_str}"
fi

vm_proc=${ATLAS_MOTD_VM_PROC:-firecracker}
vm_prefix=${ATLAS_MOTD_VM_PREFIX:-}
vms=0
[ -n "$vm_proc" ] && vms=$(pgrep -c -- "$vm_proc" 2>/dev/null) || vms=0
vm_part=""
if [ "$vms" -gt 0 ] || [ "${ATLAS_MOTD_SHOW_VMS:-0}" = "1" ]; then
  vm_part=" ${dot} ${vm_prefix:+${vm_prefix} }${vms} VMs"
fi

bkp_part=""
if [ -d /var/lib/atlas-alerts ] || [ -r /var/lib/atlas-bulk-backup/status.json ]; then
  alerts=0
  [ -d /var/lib/atlas-alerts ] && alerts=$(find /var/lib/atlas-alerts -maxdepth 1 -type f 2>/dev/null | wc -l)
  if [ "$alerts" -eq 0 ]; then bkp_part=" ${dot} ${G}backups ok${N}"; else bkp_part=" ${dot} ${Y}alerts ${alerts}${N}"; fi
fi

failed_u=$(systemctl --failed --no-legend --plain 2>/dev/null | wc -l)
extra=""
[ "$failed_u" -gt 0 ] && extra+=" ${dot} ${R}${failed_u} failed unit(s)${N}"

next_k=""
reboot_req=false
if [ -f /var/run/reboot-required ]; then
  reboot_req=true
  next_k=$(sed -n 's/^linux-image-//p' /var/run/reboot-required.pkgs 2>/dev/null | sed 's/-generic$//' | tail -n1)
  extra+=" ${dot} ${Y}reboot pending${next_k:+ ($next_k)}${N}"
fi

if [ "$MODE" = "json" ]; then
  jq -en --arg storage "$storage_str" \
    --arg host "$host" --arg os "$os" --arg kernel "$kern" --arg uptime "$up" \
    --arg cpu "$cpu_label" --arg load "$load" --arg cpu_c "${cpu_c:-}" \
    --arg gpu "$gpu_name" --arg gpu_c "$gpu_temp" --arg gpu_used_mib "$gpu_used" --arg gpu_total_mib "$gpu_tot" \
    --arg ram_used_gib "$mem_used" --arg ram_total_gib "$mem_tot" --arg ram_avail_gib "$mem_avail" \
    --arg swap_kind "$sw_kind" --arg swap_used_gib "$sw_used" --arg swap_total_gib "$sw_tot" \
    --arg psi_full_avg10 "$psi" --argjson vms "$vms" --argjson failed_units "$failed_u" \
    --argjson reboot_required "$reboot_req" --arg next_kernel "$next_k" \
    '{storage:$storage,host:$host,os:$os,kernel:$kernel,uptime:$uptime,cpu:$cpu,load:$load,
      cpu_temp_c:($cpu_c|tonumber? // null),gpu:($gpu|select(length>0) // null),
      gpu_temp_c:($gpu_c|tonumber? // null),gpu_used_mib:($gpu_used_mib|tonumber? // null),gpu_total_mib:($gpu_total_mib|tonumber? // null),
      ram_used_gib:($ram_used_gib|tonumber),ram_total_gib:($ram_total_gib|tonumber),ram_avail_gib:($ram_avail_gib|tonumber),
      swap_kind:$swap_kind,swap_used_gib:($swap_used_gib|tonumber),swap_total_gib:($swap_total_gib|tonumber),
      psi_full_avg10:($psi_full_avg10|tonumber? // null),vms:$vms,failed_units:$failed_units,
      reboot_required:$reboot_required,next_kernel:($next_kernel|select(length>0) // null)}'
  exit $?
fi

printf "%s%s%s %s %s %s %s (%s) %s %s%s %s up %s\n" \
  "$B" "$title" "$N" "$dot" "$host" "$dot" "$os" "$kern" "$dot" "$cpu_label" "$gpu_header" "$dot" "$up"
printf "%sCompute%s  load %s%s%s %s ram %s/%s GiB (%s GiB avail) %s %s %s/%s GiB %s psi %s%%\n" \
  "$B" "$N" "$load" "${cpu_c:+ $dot cpu ${cpu_c}°C}" "$gpu_stat" "$dot" "$mem_used" "$mem_tot" "$mem_avail" "$dot" "$sw_kind" "$sw_used" "$sw_tot" "$dot" "$psi"
printf "%sStorage%s  %s\n" "$B" "$N" "$storage_str"
printf "%sServices%s %s%s%s%s\n" "$B" "$N" "$svc_str" "$vm_part" "$bkp_part" "$extra"
