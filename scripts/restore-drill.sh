#!/usr/bin/env sh
# Athena restore drill — a backup you've never restored is a guess.
# Restores a staged backup to a scratch dir, verifies EVERY db's integrity,
# counts the rows that matter (events, trials, positions), checks config.
# Usage: restore-drill.sh <backup_dir>   (the dir produced by backup.sh)
set -eu

BACKUP="${1:?usage: restore-drill.sh <backup_dir>}"
SCRATCH="$(mktemp -d /tmp/athena-restore-XXXXXX)"
trap 'rm -rf "$SCRATCH"' EXIT

echo "restoring $BACKUP -> $SCRATCH"

command -v sqlite3 >/dev/null 2>&1 || { echo "FATAL: sqlite3 required for drill" >&2; exit 1; }

# 1) every db snapshot back + integrity-checked
FOUND=0
for db in "$BACKUP"/*.db; do
    [ -f "$db" ] || continue
    cp "$db" "$SCRATCH/"
    name="$(basename "$db")"
    CHECK="$(sqlite3 "$SCRATCH/$name" 'PRAGMA integrity_check;')"
    [ "$CHECK" = "ok" ] || { echo "FAIL: $name integrity_check = $CHECK"; exit 1; }
    FOUND=$((FOUND + 1))
    echo "integrity: $name ok"
done

# 2) non-db state + config
[ -f "$BACKUP/data-rest.tar.gz" ] && tar xzf "$BACKUP/data-rest.tar.gz" -C "$SCRATCH"
[ -f "$BACKUP/config.tar.gz" ] && tar xzf "$BACKUP/config.tar.gz" -C "$SCRATCH"

# 3) the rows that actually matter
if [ -f "$SCRATCH/state.db" ]; then
    EVENTS="$(sqlite3 "$SCRATCH/state.db" 'SELECT COUNT(*) FROM events;')"
    echo "journal events: $EVENTS"
    [ "$EVENTS" -gt 0 ] || { echo "FAIL: journal is empty"; exit 1; }
fi
[ -f "$SCRATCH/ledger.db" ] && \
    echo "trials: $(sqlite3 "$SCRATCH/ledger.db" 'SELECT COUNT(*) FROM runs;')"
[ -f "$SCRATCH/paper.db" ] && \
    echo "paper positions: $(sqlite3 "$SCRATCH/paper.db" 'SELECT COUNT(*) FROM positions;')"
[ -d "$SCRATCH/config" ] && echo "config: restored ($(ls "$SCRATCH/config" | wc -l) files)"

[ -f "$SCRATCH/KILL" ] && echo "NOTE: kill switch was TRIPPED at backup time (survives restore)"
[ "$FOUND" -gt 0 ] || { echo "FAIL: no db snapshots in backup"; exit 1; }
echo "DRILL PASSED: $SCRATCH"
