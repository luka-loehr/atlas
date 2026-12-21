#!/usr/bin/env bash
# agentbrain-backup — copy your agentbrain memories to this server, hourly.
#
# Runs every hour: on its own timer, or, when scripts/bulk-backup is installed,
# right before each bulk backup, so every hour's snapshot on the backup disk
# holds that hour's archive. The files in $DEST are the newest archive plus the
# last one of every day:
#
#   $DEST/latest.json.gz             the newest archive
#   $DEST/daily/<YYYY-MM-DD>.json.gz  the last archive of each day (UTC)
#
# The archive is gzipped JSON (format agentbrain-backup/1 or E2EE
# agentbrain-e2ee-backup/1) of the account's memories, relations, versions,
# tasks and activity rows (or encrypted envelopes) plus auth rows. When a large
# E2EE vault exceeds the single-shot /archive size cap (HTTP 413), pull.sh
# switches automatically to verified paginated pulls (?after_sync_seq=&limit=)
# and stream-assembles one standard agentbrain-e2ee-backup/1 .json.gz archive.
#
# Shrink brake: an archive with far fewer memories than the last one is kept
# under held/ instead, latest and daily stay as they were, and the run fails
# (mail). If the drop was intended: sudo touch $STATE_DIR/accept-shrink.
set -euo pipefail

DEST=${AGENTBRAIN_BACKUP_DEST:-/srv/bulk/agentbrain}
URL=${AGENTBRAIN_URL:?AGENTBRAIN_URL is not set (/etc/atlas/agentbrain-backup.env)}
URL=${URL%/}
KEY_FILE=${AGENTBRAIN_BACKUP_KEY_FILE:-${CREDENTIALS_DIRECTORY:-/nonexistent}/agentbrain-backup.key}
STATE_DIR=${STATE_DIRECTORY:-/var/lib/atlas-agentbrain-backup}
LOCK=${ATLAS_BACKUP_LOCK:-/run/lock/atlas-backup.lock}
# Keep latest/daily only when the new archive holds at least this share of the
# last one's memories (percent), once there are enough to compare.
MIN_KEEP_PCT=${AGENTBRAIN_BACKUP_MIN_KEEP_PCT:-75}
MIN_COMPARE=${AGENTBRAIN_BACKUP_MIN_COMPARE:-50}
PAGE_LIMIT=${AGENTBRAIN_BACKUP_PAGE_LIMIT:-2500}

die() { echo "<3>agentbrain-backup: $*" >&2; exit 1; }
log() { echo "agentbrain-backup: $*"; }

[ -r "$KEY_FILE" ] || die "backup key $KEY_FILE is not readable (LoadCredential)"
# A missing directory also catches a data disk that is not mounted (the unit
# has RequiresMountsFor= on $DEST as well): never write onto the root disk.
[ -d "$DEST" ] && [ -w "$DEST" ] || die "$DEST is missing or not writable (run install.sh)"
mkdir -p "$STATE_DIR" "$DEST/daily"

# The bulk backup must not snapshot a half-written archive. (Partial files and
# directories end in .part, which bulk-backup skips.)
exec 9<"$LOCK" || die "lock file $LOCK is missing (run install.sh)"
flock -w 3600 9 || die "another backup job held $LOCK for an hour"

stamp=$(date -u +%Y-%m-%dT%H-%M-%SZ)
tmp="$DEST/.pull-$stamp.json.gz.part"
work="$DEST/.pull-$stamp.work.part"
hdr=$(mktemp)
trap 'rm -rf "$tmp" "$work" "$hdr"' EXIT

header_from() {
  awk -F': ' -v k="$2" 'tolower($1) == k { gsub("\r", ""); v = $2 } END { print v }' "$1"
}

# The key reaches curl through a process substitution, never argv or the environment.
# Returns the 3-digit HTTP status code on stdout (000 on transport failure).
fetch_url() {
  local target=$1 hdr_out=$2 body_out=$3 code=""
  code=$(curl -sS --max-time 300 --connect-timeout 30 \
    --speed-limit 1024 --speed-time 60 \
    --retry 4 --retry-delay 10 --retry-max-time 60 \
    -w '%{http_code}' \
    -H @<(printf 'Authorization: Bearer %s\n' "$(<"$KEY_FILE")") \
    -H 'Accept: application/gzip' \
    -D "$hdr_out" -o "$body_out" "$target") || code="000"
  printf '%s' "$code"
}

error_snippet() {
  local body_file=$1
  [ -s "$body_file" ] || return 0
  tr -cd '[:print:]' <"$body_file" | head -c 240
}

prev=$(jq -r '.nodes // 0' "$STATE_DIR/status.json" 2>/dev/null || echo 0)

# Skip the guaranteed-413 single-shot probe once the vault already exceeds one page,
# so hourly pulls consume only 1 d1_archives quota unit instead of 2.
http_code="000"
if [ "$prev" -ge "$PAGE_LIMIT" ]; then
  http_code="413"
else
  for _ in 1 2 3; do
    http_code=$(fetch_url "$URL/archive" "$hdr" "$tmp")
    [ "$http_code" = "409" ] || break
    sleep 2
  done
fi

if [ "$http_code" = "200" ]; then
  want=$(header_from "$hdr" x-agentbrain-sha256)
  nodes=$(header_from "$hdr" x-agentbrain-nodes)
  edges=$(header_from "$hdr" x-agentbrain-edges)
  versions=$(header_from "$hdr" x-agentbrain-versions)
  exported=$(header_from "$hdr" x-agentbrain-exported-at)
  got=$(sha256sum "$tmp" | cut -d' ' -f1)
  [ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch (server ${want:-none}, file $got)"
  gzip -t "$tmp" || die "archive is not valid gzip"
  check=$(python3 - "$tmp" <<'PY'
import gzip, json, sys
with gzip.open(sys.argv[1], "rt", encoding="utf-8") as f:
    doc = json.load(f)
fmt = doc.get("format", "")
if fmt == "agentbrain-e2ee-backup/1":
    envs = doc.get("e2ee_envelopes")
    if envs is None:
        envs = doc.get("envelopes", [])
    print(f"{fmt}\t{len(envs)}\t0\t0")
else:
    print(f"{fmt}\t{len(doc.get('nodes', []))}\t{len(doc.get('edges', []))}\t{len(doc.get('node_versions', []))}")
PY
  ) || die "archive is not valid JSON"
  case "$check" in
    "agentbrain-backup/1	$nodes	$edges	$versions"|"agentbrain-e2ee-backup/1	$nodes	$edges	$versions") ;;
    *) die "archive content ($check) does not match its headers ($nodes/$edges/$versions)" ;;
  esac
elif [ "$http_code" = "413" ]; then
  rm -f "$tmp"
  install -d -m 0700 "$work"
  cursor=0
  limit=$PAGE_LIMIT
  page_num=0
  restarts=0
  while :; do
    page_num=$((page_num + 1))
    [ "$page_num" -le 10000 ] || die "pagination exceeded 10000 pages"
    page_tag=$(printf '%06d' "$page_num")
    page_file="$work/page-$page_tag.gz.part"
    page_hdr="$work/page-$page_tag.hdr.part"
    restart_needed=0
    while :; do
      pcode=$(fetch_url "$URL/archive?after_sync_seq=$cursor&limit=$limit" "$page_hdr" "$page_file")
      if [ "$pcode" = "200" ]; then
        break
      elif [ "$pcode" = "413" ] && [ "$limit" -gt 100 ]; then
        limit=$((limit / 2))
        [ "$limit" -ge 100 ] || limit=100
        continue
      elif [ "$pcode" = "409" ] && [ "$restarts" -lt 3 ]; then
        restarts=$((restarts + 1))
        echo "agentbrain-backup: archive changed at after_sync_seq=$cursor (HTTP 409), restarting from sequence 0 (attempt $restarts/3)" >&2
        rm -f "$work"/page-*.part
        cursor=0
        page_num=0
        restart_needed=1
        sleep 2
        break
      else
        msg=$(error_snippet "$page_file")
        die "paginated download failed at after_sync_seq=$cursor limit=$limit (HTTP $pcode${msg:+: $msg})"
      fi
    done
    [ "$restart_needed" -eq 0 ] || continue

    pwant=$(header_from "$page_hdr" x-agentbrain-sha256)
    pgot=$(sha256sum "$page_file" | cut -d' ' -f1)
    [ -n "$pwant" ] && [ "$pwant" = "$pgot" ] || die "page $page_num checksum mismatch (server ${pwant:-none}, file $pgot)"
    gzip -t "$page_file" || die "page $page_num is not valid gzip"

    has_more=$(header_from "$page_hdr" x-agentbrain-has-more)
    next_seq=$(header_from "$page_hdr" x-agentbrain-next-sync-seq)
    rm -f "$page_hdr"

    if [ "$has_more" = "true" ]; then
      [[ "$next_seq" =~ ^[0-9]+$ ]] && [ "$next_seq" -gt "$cursor" ] \
        || die "invalid pagination cursor progression ($cursor -> ${next_seq:-none})"
      cursor=$next_seq
    elif [ "$has_more" = "false" ]; then
      break
    else
      die "missing x-agentbrain-has-more header on page $page_num"
    fi
  done

  assembled=$(python3 - "$work" "$tmp" <<'PY'
import glob, gzip, hashlib, json, os, sys

work_dir, out_gz = sys.argv[1], sys.argv[2]
pages = sorted(glob.glob(os.path.join(work_dir, "page-*.gz.part")))
if not pages:
    raise SystemExit("no paginated archive pages found")

last_seen = {}
expected_total = None
meta = None

for p_idx, path in enumerate(pages):
    with gzip.open(path, "rt", encoding="utf-8") as f:
        doc = json.load(f)
    if doc.get("format") != "agentbrain-e2ee-backup/1":
        raise SystemExit(f"unexpected paginated format: {doc.get('format')!r}")
    envs = doc.get("e2ee_envelopes")
    if not isinstance(envs, list):
        raise SystemExit("missing e2ee_envelopes array")
    pag = doc.get("pagination") or {}
    prev_seq = -1
    for e_idx, env in enumerate(envs):
        seq = int(env["sync_seq"])
        if seq <= prev_seq:
            raise SystemExit(f"non-monotonic sync_seq {seq} <= {prev_seq}")
        prev_seq = seq
        key = (env["scope_id"], env["id"])
        last_seen[key] = (p_idx, e_idx)
    if p_idx == len(pages) - 1:
        if pag.get("has_more") is not False:
            raise SystemExit("final page still reports has_more != false")
        expected_total = pag.get("total_envelopes")
        meta = {k: v for k, v in doc.items() if k not in ("e2ee_envelopes", "pagination")}

if meta is None:
    raise SystemExit("missing final page metadata")
if isinstance(expected_total, int) and len(last_seen) != expected_total:
    # A concurrent insert between page 1 and the final page raises total_envelopes
    # while appearing on a later page; only fail if assembled envelopes fell short.
    if len(last_seen) < expected_total:
        raise SystemExit(f"assembled {len(last_seen)} envelopes < server total_envelopes {expected_total}")

ordered_prefix = [
    "format",
    "exported_at",
    "user",
    "e2ee_vaults",
    "e2ee_wrappers",
    "e2ee_scope_keys",
    "e2ee_checkpoints",
    "e2ee_agents",
]

def dump_compact(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False)

with open(out_gz, "wb") as raw_out:
    with gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, compresslevel=6, mtime=0) as gz:
        def w(s):
            gz.write(s.encode("utf-8"))

        w("{")
        first_key = True
        emitted_keys = set()
        for k in ordered_prefix:
            if k in meta:
                if not first_key:
                    w(",")
                w(f"{dump_compact(k)}:{dump_compact(meta[k])}")
                first_key = False
                emitted_keys.add(k)

        if not first_key:
            w(",")
        w('"e2ee_envelopes":[')
        written = 0
        for p_idx, path in enumerate(pages):
            with gzip.open(path, "rt", encoding="utf-8") as f:
                envs = json.load(f)["e2ee_envelopes"]
            for e_idx, env in enumerate(envs):
                if last_seen.get((env["scope_id"], env["id"])) == (p_idx, e_idx):
                    if written:
                        w(",")
                    w(dump_compact(env))
                    written += 1
        w("]")

        for k, v in meta.items():
            if k not in emitted_keys:
                w(f",{dump_compact(k)}:{dump_compact(v)}")
        w("}")

if written != len(last_seen):
    raise SystemExit(f"wrote {written} envelopes, expected {len(last_seen)}")

h = hashlib.sha256()
with open(out_gz, "rb") as f:
    while True:
        chunk = f.read(1024 * 1024)
        if not chunk:
            break
        h.update(chunk)

exported = meta.get("exported_at", "")
print(f"agentbrain-e2ee-backup/1\t{written}\t0\t0\t{exported}\t{h.hexdigest()}")
PY
  ) || die "failed to assemble paginated archive"
  rm -rf "$work"
  gzip -t "$tmp" || die "assembled archive is not valid gzip"
  IFS=$'\t' read -r _fmt nodes edges versions exported got <<<"$assembled"
  [ -n "$got" ] && [ -n "$nodes" ] || die "incomplete paginated assembly metadata"
else
  msg=$(error_snippet "$tmp")
  die "download failed (HTTP $http_code${msg:+: $msg})"
fi

bytes=$(stat -c %s "$tmp")
chmod 0640 "$tmp"

if [ "$prev" -ge "$MIN_COMPARE" ] && [ $((nodes * 100)) -lt $((prev * MIN_KEEP_PCT)) ]; then
  if [ -e "$STATE_DIR/accept-shrink" ]; then
    log "memories dropped from $prev to $nodes; accepted (accept-shrink)"
    rm -f "$STATE_DIR/accept-shrink"
  else
    mkdir -p "$DEST/held"
    mv "$tmp" "$DEST/held/$stamp.json.gz"
    die "memories dropped from $prev to $nodes: kept as held/$stamp.json.gz, latest and daily unchanged. If intended: sudo touch $STATE_DIR/accept-shrink"
  fi
fi

day=${exported:0:10}
[[ $day =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || day=$(date -u +%F)
# Hard link first, then rename both into place: each path always holds a
# complete archive.
ln -f "$tmp" "$DEST/daily/.$day.json.gz.part"
mv -f "$DEST/daily/.$day.json.gz.part" "$DEST/daily/$day.json.gz"
mv -f "$tmp" "$DEST/latest.json.gz"

jq -n --arg t "$(date -u +%FT%TZ)" --arg e "$exported" --arg s "$got" \
  --argjson n "$nodes" --argjson r "$edges" --argjson v "$versions" --argjson b "$bytes" \
  '{last_ok: $t, exported_at: $e, sha256: $s, nodes: $n, edges: $r, versions: $v, bytes: $b}' \
  >"$STATE_DIR/status.json.tmp"
mv -f "$STATE_DIR/status.json.tmp" "$STATE_DIR/status.json"
log "archive of $exported: $nodes memories, $edges relations, $versions versions, $bytes bytes"
