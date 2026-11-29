#!/usr/bin/env sh
# Athena backup: consistent SQLite snapshot + brain tarball.
# Never `cp` a live WAL database — use sqlite3's online backup API.
# Usage: backup.sh [staging_dir]   (default /bulk/athena/backups)
set -eu

DATA_DIR="${ATHENA_DATA_DIR:-/bulk/athena/data}"
CONFIG_DIR="${ATHENA_CONFIG_DIR:-/bulk/athena/config}"
STAGING="${1:-/bulk/athena/backups}"
TS="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="$STAGING/athena-$TS"

mkdir -p "$OUT"

# 1) consistent DB snapshot (WAL-safe)
if [ -f "$DATA_DIR/state.db" ]; then
    if command -v sqlite3 >/dev/null 2>&1; then
        sqlite3 "$DATA_DIR/state.db" ".backup '$OUT/state.db'"
    else
        echo "FATAL: sqlite3 not found — refusing unsafe copy of live DB" >&2
        exit 1
    fi
fi

# 2) state flags + config (versioned limits; no secrets here)
cp "$DATA_DIR/state.json" "$OUT/" 2>/dev/null || true
cp "$DATA_DIR/KILL" "$OUT/" 2>/dev/null || true
tar czf "$OUT/config.tar.gz" -C "$(dirname "$CONFIG_DIR")" "$(basename "$CONFIG_DIR")"

echo "staged: $OUT"
echo "next:   restic backup $OUT   (or copy $STAGING to USB)"

# restic hook (enable when a repo exists):
# restic backup "$OUT" --tag athena && restic check --verbose || echo "BACKUP FAILED" >&2
