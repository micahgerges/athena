"""Trial ledger — every run recorded, FAILURES included.

Counts feed Deflated-Sharpe / PBO math in M2: an unlogged trial doesn't
exist, a failed trial still counts against multiplicity. Append-only by
convention (the harness never UPDATEs or DELETEs a run row).
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import sqlite3

SCHEMA = """
CREATE TABLE IF NOT EXISTS runs (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    ts        TEXT NOT NULL,
    producer  TEXT NOT NULL,
    params    TEXT NOT NULL,
    window    TEXT NOT NULL,
    n         INTEGER,
    metrics   TEXT,
    status    TEXT NOT NULL,   -- ok | failed
    error     TEXT
);
CREATE INDEX IF NOT EXISTS idx_runs_producer ON runs(producer, ts);
"""


def data_dir() -> pathlib.Path:
    return pathlib.Path(os.environ.get("ATHENA_DATA", "/app/data"))


def connect(path: pathlib.Path | None = None) -> sqlite3.Connection:
    db = path or (data_dir() / "ledger.db")
    db.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(db)
    conn.execute(SCHEMA.split(";")[0])
    conn.execute(SCHEMA.split(";")[1])
    conn.commit()
    return conn


def add(
    producer: str,
    params: dict,
    window: tuple[str, str],
    n: int | None = None,
    metrics: dict | None = None,
    status: str = "ok",
    error: str | None = None,
    conn: sqlite3.Connection | None = None,
) -> int:
    own = conn is None
    conn = conn or connect()
    try:
        cur = conn.execute(
            "INSERT INTO runs (ts, producer, params, window, n, metrics, status, error)"
            " VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
                producer,
                json.dumps(params, sort_keys=True),
                json.dumps(window),
                n,
                json.dumps(metrics, sort_keys=True) if metrics is not None else None,
                status,
                error,
            ),
        )
        conn.commit()
        return int(cur.lastrowid)
    finally:
        if own:
            conn.close()


def tail(limit: int = 20, conn: sqlite3.Connection | None = None) -> list[sqlite3.Row]:
    own = conn is None
    conn = conn or connect()
    conn.row_factory = sqlite3.Row
    try:
        rows = conn.execute(
            "SELECT * FROM runs ORDER BY id DESC LIMIT ?", (limit,)
        ).fetchall()
        return [dict(r) for r in rows]
    finally:
        if own:
            conn.close()
