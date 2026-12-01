#!/bin/sh
# Athena overnight hypothesis battery — REUSABLE PATTERN (owner request
# 2026-11-30; edit the phase commands per battery, keep the shape).
# Phase 1 (now):  whatever registered trials the night's hypothesis needs
#                 (the first run: corrected 200-DAY regime-filter trial
#                 sma4800 + H3 analysis + fresh PBO + readiness).
# Phase 2 (08:00 America/New_York): fresh reflection so the morning digest
#                 includes overnight paper activity; the 09:00 daily summary
#                 text follows automatically from the daemon.
# CPU-only (baselines + LLM) — no GPU window, no DI conflict.
set -u
cd /bulk/athena || exit 1
LOG=/bulk/athena/data/bench/overnight.log
R="docker compose exec -T athena python -m athena_research"

log() { echo "$(date -u +%FT%TZ) $*" >> "$LOG"; }

log "=== overnight battery start ==="
log "phase1: walkforward gates=none,sma4800,sma100,sma200 (sma4800 = declared corrected trial)"
$R walkforward --gates none,sma4800,sma100,sma200 >> "$LOG" 2>&1 || log "walkforward FAILED"
log "phase1: analyze (H3: sweep DSR vs walkforward)"
$R analyze >> "$LOG" 2>&1 || log "analyze FAILED"
log "phase1: pbo"
$R pbo >> "$LOG" 2>&1 || log "pbo FAILED"
log "phase1: readiness"
$R readiness >> "$LOG" 2>&1 || true
log "phase1 complete — sleeping until 08:00 America/New_York"

NOW=$(date +%s)
TARGET=$(TZ=America/New_York date -d "08:00" +%s 2>/dev/null || echo 0)
if [ "$TARGET" -le "$NOW" ]; then TARGET=$((NOW + 86400)); fi
SLEEP=$((TARGET - NOW))
log "sleeping ${SLEEP}s"
sleep "$SLEEP"

log "phase2: reflection (LLM over the overnight digest)"
$R reflect >> "$LOG" 2>&1 || log "reflect FAILED"
log "=== overnight battery complete ==="
