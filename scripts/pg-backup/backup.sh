#!/usr/bin/env bash
# Nightly logical backup of the atlas Postgres (Docker container atlas-postgres).
#
# Writes a custom-format pg_dump (zstd-compressed), exact counts and a
# globals-only dump to $BACKUP_DIR. Verifies the archive with `pg_restore -l`,
# then applies retention: daily dumps kept KEEP_DAILY_DAYS days, first-of-month
# dumps kept KEEP_MONTHLY_DAYS days.
#
# No host Postgres tools required — everything runs inside the container.
set -euo pipefail
umask 077

BACKUP_DIR=${BACKUP_DIR:-/srv/backups/atlas-postgres}
CONTAINER=${CONTAINER:-atlas-postgres}
DB=${DB:-atlas}
DB_USER=${DB_USER:-atlas}
KEEP_DAILY_DAYS=${KEEP_DAILY_DAYS:-14}
KEEP_MONTHLY_DAYS=${KEEP_MONTHLY_DAYS:-183}

stamp=$(date +%F)
dump="$BACKUP_DIR/atlas_${stamp}.dump"
counts="$dump.counts"
count_sql="$(dirname "$0")/counts.sql"
globals="$BACKUP_DIR/globals_${stamp}.sql"

mkdir -p -m 700 "$BACKUP_DIR"
chmod 700 "$BACKUP_DIR"

# Dump to a .part file first so a failed run never leaves a truncated file
# that looks like a valid backup. The hourly bulk backup, which copies
# $BACKUP_DIR to the USB disk, skips *.part, and the renames below are atomic,
# so it never snapshots a half-written dump and needs no lock with this job.

# Hold one read-only transaction open until pg_dump imports its snapshot.
# Closing the input pipe on an error also ends the exporting transaction.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkfifo "$work/in" "$work/out"
docker exec -i "$CONTAINER" psql -XqAt -v ON_ERROR_STOP=1 -U "$DB_USER" -d "$DB" \
  < "$work/in" > "$work/out" &
exporter=$!
exec 3>"$work/in" 4<"$work/out"
printf '%s\n' 'BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;' 'SELECT pg_export_snapshot();' >&3
IFS= read -r snapshot <&4
[[ "$snapshot" =~ ^[0-9A-Fa-f]+-[0-9A-Fa-f]+-[0-9]+$ ]] || { echo "invalid snapshot" >&2; exit 1; }
docker exec "$CONTAINER" pg_dump -U "$DB_USER" -Fc --compress=zstd --snapshot="$snapshot" "$DB" > "$dump.part"
cat "$count_sql" >&3
echo 'COMMIT;' >&3
exec 3>&-
cat <&4 > "$work/counts"
exec 4<&-
wait "$exporter"
[ -s "$work/counts" ] || { echo "missing snapshot counts" >&2; exit 1; }
sha256sum < "$dump.part" > "$counts.part"
cat "$work/counts" >> "$counts.part"

# Roles/grants (tiny, but needed for a from-scratch rebuild).
docker exec "$CONTAINER" pg_dumpall -U "$DB_USER" --globals-only > "$globals.part"

# Verify the archive TOC is readable before declaring success.
docker exec -i "$CONTAINER" pg_restore -l < "$dump.part" > /dev/null

# Publish counts first so a new dump can never be mistaken for a legacy
# backup. The digest detects a mixed pair during a same-day replacement.
mv "$counts.part" "$counts"
mv "$dump.part" "$dump"
mv "$globals.part" "$globals"

# Retention. First-of-month dumps are the monthly tier; everything else is daily.
find "$BACKUP_DIR" -name 'atlas_????-??-01.dump'   -mtime +"$KEEP_MONTHLY_DAYS" -delete
find "$BACKUP_DIR" -name 'globals_????-??-01.sql'  -mtime +"$KEEP_MONTHLY_DAYS" -delete
find "$BACKUP_DIR" -name 'atlas_*.dump'  ! -name 'atlas_????-??-01.dump'  -mtime +"$KEEP_DAILY_DAYS" -delete
find "$BACKUP_DIR" -name 'globals_*.sql' ! -name 'globals_????-??-01.sql' -mtime +"$KEEP_DAILY_DAYS" -delete
find "$BACKUP_DIR" -name 'atlas_????-??-01.dump.counts' -mtime +"$KEEP_MONTHLY_DAYS" -delete
find "$BACKUP_DIR" -name 'atlas_*.dump.counts' ! -name 'atlas_????-??-01.dump.counts' -mtime +"$KEEP_DAILY_DAYS" -delete
find "$BACKUP_DIR" -name '*.part' -mtime +1 -delete

echo "backup ok: $dump ($(du -h "$dump" | cut -f1)), $(ls "$BACKUP_DIR"/atlas_*.dump | wc -l) dumps retained"
