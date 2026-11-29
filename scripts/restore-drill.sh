#!/usr/bin/env sh
# Athena restore drill — a backup you've never restored is a guess.
# Restores a staged backup to a scratch dir, verifies integrity, counts rows.
# Usage: restore-drill.sh <backup_dir>   (the dir produced by backup.sh)
set -eu

BACKUP="${1:?usage: restore-drill.sh <backup_dir>}"
SCRATCH="$(mktemp -d /tmp/athena-restore-XXXXXX)"
trap 'rm -rf "$SCRATCH"' EXIT

echo "restoring $BACKUP -> $SCRATCH"

[ -f "$BACKUP/state.db" ] && cp "$BACKUP/state.db" "$SCRATCH/"
[ -f "$BACKUP/state.json" ] && cp "$BACKUP/state.json" "$SCRATCH/"
[ -f "$BACKUP/config.tar.gz" ] && tar xzf "$BACKUP/config.tar.gz" -C "$SCRATCH"

if [ -f "$SCRATCH/state.db" ]; then
    command -v sqlite3 >/dev/null 2>&1 || { echo "FATAL: sqlite3 required for drill" >&2; exit 1; }
    CHECK="$(sqlite3 "$SCRATCH/state.db" 'PRAGMA integrity_check;')"
    [ "$CHECK" = "ok" ] || { echo "FAIL: integrity_check = $CHECK" >&2; exit 1; }
    EVENTS="$(sqlite3 "$SCRATCH/state.db" 'SELECT COUNT(*) FROM events;')"
    echo "integrity: ok · events: $EVENTS"
else
    echo "note: no state.db in backup (fresh install?)"
fi

[ -f "$SCRATCH/KILL" ] && echo "NOTE: kill switch was TRIPPED at backup time (survives restore)"
echo "DRILL PASSED: $SCRATCH"
