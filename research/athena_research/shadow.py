"""Shadow exit votes — Laya judges every open position, journal-only.

The deterministic exit stack (stop → tp → trail → flip → backstop) and
the mimo exit review keep ALL the authority in shadow mode: this pass
records what the decision model WOULD say about each open position so
the outcomes tool can compare Laya-vs-mimo-vs-rules on real results.

Runs inside the scout process (the entry-assessment agent is already
loaded — zero extra model load). Cadence = scout cadence (10 min).
Never acts. Never raises.
"""
from __future__ import annotations

import json
import pathlib
import sqlite3
import time

from . import decision_layer as dl


def build_exit_state(pos: dict, now_px: float, now_ms: int) -> dict:
    """Compact position state for the exit question (pure, testable)."""
    entry = float(pos.get("entry_px") or 0.0)
    age_h = round((now_ms - int(pos.get("entry_bar_ms") or 0)) / 3_600_000.0, 2)
    unreal = ((now_px / entry) - 1.0) * 100.0 if entry > 0 and now_px > 0 else 0.0
    return {
        "pair": pos.get("pair"),
        "entry_px": entry,
        "now_px": now_px,
        "unreal_pct": round(unreal, 3),
        "age_hours": age_h,
        "notional_usd": round(float(pos.get("notional") or 0.0), 2),
    }


def _latest_close(bars_db: pathlib.Path, pair: str) -> float | None:
    try:
        conn = sqlite3.connect(f"file:{bars_db}?mode=ro", uri=True)
        row = conn.execute(
            "SELECT close FROM bars WHERE pair=? AND interval=60 "
            "ORDER BY time DESC LIMIT 1", (pair,)).fetchone()
        conn.close()
        return float(row[0]) if row else None
    except Exception:  # noqa: BLE001 — a missing feed just skips the vote
        return None


def run_pass(data_dir: pathlib.Path) -> list[str]:
    """One shadow pass over all open positions. Returns SCOUT-prefixed
    events (the daemon journals those) and appends shadow_exits.jsonl."""
    events: list[str] = []
    try:
        conn = sqlite3.connect(f"file:{data_dir / 'paper.db'}?mode=ro", uri=True)
        rows = conn.execute(
            "SELECT cfg_id, pair, entry_px, entry_bar_ms, notional FROM positions"
        ).fetchall()
        conn.close()
    except Exception as e:  # noqa: BLE001
        return [f"SCOUT shadow: positions read failed ({str(e)[:80]})"]
    if not rows:
        return events

    out = data_dir / "copy" / "shadow_exits.jsonl"
    out.parent.mkdir(parents=True, exist_ok=True)
    now_ms = int(time.time() * 1000)
    for cfg_id, pair, entry_px, entry_bar, notional in rows:
        now_px = _latest_close(data_dir / "bars.db", pair)
        if not now_px:
            continue
        state = build_exit_state(
            {"pair": pair, "entry_px": entry_px,
             "entry_bar_ms": entry_bar, "notional": notional},
            now_px, now_ms)
        vote = dl.exit_shadow(state)
        if vote is None:
            continue
        rec = {"ts_unix": int(time.time()), "cfg_id": cfg_id, **state, **vote}
        with out.open("a") as f:
            f.write(json.dumps(rec, default=str) + "\n")
        if "error" in vote:
            events.append(f"SCOUT shadow {cfg_id}: error ({vote['error'][:60]})")
        else:
            events.append(
                f"SCOUT shadow {cfg_id}: {vote['call'].upper()} "
                f"(p={vote['confidence']:.0%}, unreal {state['unreal_pct']:+.2f}%, "
                f"age {state['age_hours']}h)")
    return events
