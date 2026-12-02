#!/usr/bin/env sh
# Athena backup: consistent SQLite snapshots + the whole brain tarball.
# Never `cp` a live WAL database — use sqlite3's online backup API.
# Covers EVERY db (journal, trials, paper, bars) + all state files.
# Usage: backup.sh [staging_dir]   (default /bulk/athena/backups)
set -eu

DATA_DIR="${DATA_DIR:-/bulk/athena/data}"
CONFIG_DIR="${CONFIG_DIR:-/bulk/athena/config}"
STAGING="${1:-/bulk/athena/backups}"
TS="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$STAGING/athena-$TS"

mkdir -p "$OUT"

command -v sqlite3 >/dev/null 2>&1 || {
    echo "FATAL: sqlite3 not found — refusing unsafe copy of live DBs" >&2
    exit 1
}

# 1) consistent snapshots of EVERY database (WAL-safe)
DBS=0
for db in "$DATA_DIR"/*.db; do
    [ -f "$db" ] || continue
    name="$(basename "$db")"
    sqlite3 "$db" ".backup '$OUT/$name'"
    DBS=$((DBS + 1))
done

# 2) everything else in the brain: reports, memory, chat, copy evidence,
#    universe, state flags (tar skips the live dbs + WAL, already snapshotted).
#    The daemon is RUNNING: volatile files (notify.log) may change mid-tar —
#    GNU tar exit 1 = "file changed" warning, still a valid snapshot; ≥2 = real.
set +e
tar czf "$OUT/data-rest.tar.gz" -C "$DATA_DIR" \
    --exclude='*.db' --exclude='*.db-wal' --exclude='*.db-shm' \
    --exclude='hf' --exclude='*.onnx' --exclude='*.onnx.data' .
TAR_RC=$?
set -e
[ "$TAR_RC" -le 1 ] || { echo "FATAL: tar failed (rc=$TAR_RC)" >&2; exit "$TAR_RC"; }

# 3) config (versioned limits; no secrets here)
tar czf "$OUT/config.tar.gz" -C "$(dirname "$CONFIG_DIR")" "$(basename "$CONFIG_DIR")"

echo "staged: $OUT ($DBS db snapshots + data-rest + config)"
echo "next:   restic backup $OUT   (or copy $STAGING to USB)"

# restic hook (enable when a repo exists):
# restic backup "$OUT" --tag athena && restic check --verbose || echo "BACKUP FAILED" >&2
