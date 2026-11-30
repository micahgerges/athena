"""Probability of Backtest Overfitting — Bailey–López de Prado CSCV,
run over the walk-forward grid we already have.

Blocks = the 12 time windows; configs = (producer × k × gate). For every
C(12,6)=924 split: pick the config with best in-sample mean net, look at
its out-of-sample rank; PBO = fraction of splits where that IS-champion
lands at or below median OOS. PBO ≈ 0.5 → the "best" config is basically
chosen by noise; PBO < 0.2 → selection looks real.
"""
from __future__ import annotations

import datetime as dt
import itertools
import os
import pathlib

from . import ledger


def cscv_pbo(matrix: dict[str, dict[int, float]], windows: int) -> dict:
    """matrix: config → {window_idx: net_return}. Blocks = windows; IS size = windows/2."""
    half = windows // 2
    idx = list(range(windows))
    configs = [c for c, m in matrix.items() if len(m) == windows]
    if len(configs) < 2 or half < 1:
        return {"pbo": None, "note": "incomplete matrix or <2 configs"}

    below_median = 0
    splits = 0
    for is_set in itertools.combinations(idx, half):
        is_set = set(is_set)
        oos_set = set(idx) - is_set
        is_mean = {c: sum(matrix[c][i] for i in is_set) / half for c in configs}
        oos_mean = {c: sum(matrix[c][i] for i in oos_set) / half for c in configs}
        champ = max(is_mean, key=is_mean.get)
        oos_sorted = sorted(oos_mean.values())
        # normalized OOS rank of the IS champion (midrank for ties)
        rank = sum(v < oos_mean[champ] for v in oos_sorted) + 0.5 * sum(
            v == oos_mean[champ] for v in oos_sorted
        ) - 0.5
        pct = rank / (len(configs) - 1) if len(configs) > 1 else 1.0
        if pct <= 0.5:
            below_median += 1
        splits += 1
    return {"pbo": round(below_median / max(splits, 1), 4), "splits": splits,
            "configs": len(configs), "windows": windows}


def run(pairs: list[str] | None = None) -> int:
    import json as _json

    data_dir = pathlib.Path(os.environ.get("ATHENA_DATA", "/app/data"))
    conn = ledger.connect(data_dir / "ledger.db")
    # NOTE: pair lives inside params JSON — runs has no pair column
    rows = conn.execute("SELECT params, window, metrics FROM runs ORDER BY id DESC").fetchall()
    conn.close()

    # config → window_ordinal → net, per pair (latest row wins per cell)
    per_pair: dict[str, dict[str, dict[int, float]]] = {}
    cell_seen: set = set()
    window_order: dict[str, list[str]] = {}
    for params_s, window, metrics_s in rows:
        try:
            params = _json.loads(params_s or "{}")
            met = _json.loads(metrics_s or "null")
        except Exception:
            continue
        if not params.get("walkforward") or not isinstance(met, dict):
            continue
        if params.get("pair") is None:
            continue  # legacy pre-fix rows (superseded; pair now recorded)
        if met.get("net_total_rtt30") is None:
            continue
        pair = params.get("pair") or "?"
        cfg = f"{params.get('producer')}|k={params.get('k')}|gate={params.get('gate', 'none')}"
        cell = (pair, cfg, window)
        if cell in cell_seen:
            continue
        cell_seen.add(cell)
        if window not in window_order.setdefault(pair, []):
            window_order[pair].append(window)
        widx = window_order[pair].index(window)
        per_pair.setdefault(pair, {}).setdefault(cfg, {})[widx] = met["net_total_rtt30"]

    any_run = False
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    lines = [f"# Athena PBO (CSCV) — {ts}", ""]

    for pair, matrix in sorted(per_pair.items()):
        if pairs and pair not in pairs:
            continue
        windows = len(window_order[pair])
        res = cscv_pbo(matrix, windows)
        if res.get("pbo") is None:
            lines.append(f"- {pair}: skipped ({res.get('note')})")
            continue
        any_run = True
        verdict = (
            "selection looks real" if res["pbo"] < 0.2
            else "ambiguous — treat as noise-prone" if res["pbo"] < 0.5
            else "OVERFIT LIKELY — 'best' config ≈ noise"
        )
        lines.append(
            f"- **{pair}**: PBO = **{res['pbo']}** over {res['splits']} splits "
            f"({res['configs']} configs × {res['windows']} windows) → {verdict}"
        )

    if not any_run:
        print("pbo: insufficient walkforward rows — run `walkforward` first")
        return 1
    path = out_dir / f"pbo-{ts}.md"
    path.write_text("\n".join(lines) + "\n")
    print("\n".join(lines))
    print(f"pbo report → {path}")
    return 0
