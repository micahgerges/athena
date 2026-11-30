"""Registered-hypothesis analysis (owner, 2026-11-30).

H3 (from the reflection loop): "Sweep DSR >= 0.3 for mom20 h=48 k=1.0
fails to predict majority-positive walk-forward windows."

Test: across every config that has BOTH a sweep-time DSR (h=48, no gate)
and walk-forward results (gate=none), does sweep DSR rank-predict
walk-forward pooled net and positive-window count? Spearman correlation.
corr < 0.5 → hypothesis CONFIRMED (sweep DSR is a weak predictor);
corr >= 0.5 → REFUTED.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib

import pandas as pd

from . import ledger

PREDICT_BAR = 0.5


def run() -> int:
    data_dir = pathlib.Path(os.environ.get("ATHENA_DATA", "/app/data"))
    conn = ledger.connect(data_dir / "ledger.db")
    rows = conn.execute(
        "SELECT producer, params, window, metrics FROM runs ORDER BY id DESC"
    ).fetchall()
    conn.close()

    sweep: dict[tuple, float] = {}      # (pair, prod, k) -> sweep DSR (h=48)
    wf_cells: dict[tuple, dict] = {}    # (pair, prod, k) -> {window: metrics}
    for prod, params_s, window, metrics_s in rows:
        try:
            params = json.loads(params_s)
            met = json.loads(metrics_s) if metrics_s else None
        except Exception:
            continue
        if not isinstance(met, dict):
            continue
        key = (params.get("pair"), prod, params.get("k"))
        if params.get("sweep") and params.get("h") == 48 and met.get("dsr") is not None:
            sweep.setdefault(key, met["dsr"])  # latest-first → first seen wins
        if (
            params.get("walkforward")
            and params.get("gate", "none") == "none"
            and met.get("net_total_rtt30") is not None
        ):
            wf_cells.setdefault(key, {}).setdefault(window, met)

    # pool each walkforward config
    wf: dict[tuple, dict] = {}
    for key, cells in wf_cells.items():
        mets = list(cells.values())
        net = 1.0
        for m in mets:
            net *= 1.0 + (m.get("net_total_rtt30") or 0)
        net -= 1.0
        pos = sum(1 for m in mets if (m.get("exp_rtt30") or 0) > 0)
        wf[key] = {"net": net, "pos": pos, "windows": len(mets)}

    shared = sorted(set(sweep) & set(wf))
    if len(shared) < 4:
        print("analyze: not enough configs with both sweep DSR and walkforward rows")
        return 1

    frame = pd.DataFrame(
        [
            {
                "pair": k[0],
                "producer": k[1],
                "k": k[2],
                "sweep_dsr": sweep[k],
                "wf_net": wf[k]["net"],
                "wf_pos": wf[k]["pos"],
                "wf_windows": wf[k]["windows"],
            }
            for k in shared
        ]
    )

    lines = [f"# Athena hypothesis analysis — {dt.datetime.now(dt.timezone.utc):%Y%m%dT%H%M%SZ}", "",
             "H3: sweep DSR fails to predict walk-forward outcomes.", "",
             "| pair | producer | k | sweep DSR | WF net | WF pos |",
             "|---|---|---|---|---|---|"]
    for r in frame.itertuples(index=False):
        lines.append(f"| {r.pair} | {r.producer} | {r.k} | {r.sweep_dsr:.4f} "
                     f"| {r.wf_net:+.4f} | {r.wf_pos}/{r.wf_windows} |")
    lines.append("")

    verdicts = []
    for pair, grp in list(frame.groupby("pair")) + [("ALL (pooled)", frame)]:
        if len(grp) < 4:
            continue
        c_net = grp["sweep_dsr"].corr(grp["wf_net"], method="spearman")
        c_pos = grp["sweep_dsr"].corr(grp["wf_pos"], method="spearman")
        verdicts.append((pair, c_net, c_pos))
        lines.append(f"- **{pair}**: spearman(sweep DSR, WF net) = **{c_net:.3f}** · "
                     f"spearman(sweep DSR, WF positive windows) = **{c_pos:.3f}**")

    if not verdicts:
        print("analyze: no group with >=4 configs")
        return 1
    pooled = [v for v in verdicts if v[0].startswith("ALL")]
    c = pooled[0][1] if pooled else verdicts[-1][1]
    ok = c >= PREDICT_BAR
    lines += ["",
              f"**VERDICT: H3 {'REFUTED' if ok else 'CONFIRMED'}** — pooled spearman "
              f"{c:.3f} vs bar {PREDICT_BAR} → sweep DSR "
              f"{'does' if ok else 'does NOT'} reliably predict walk-forward outcomes."]

    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"analyze-{dt.datetime.now(dt.timezone.utc):%Y%m%dT%H%M%SZ}.md"
    path.write_text("\n".join(lines) + "\n")
    for pair, c_net, c_pos in verdicts:
        print(f"{pair}: spearman DSR~WFnet={c_net:.3f} · DSR~WFpos={c_pos:.3f}")
    print(f"VERDICT: H3 {'REFUTED' if ok else 'CONFIRMED'} — pooled spearman {c:.3f} "
          f"vs bar {PREDICT_BAR}")
    print(f"analyze report → {path}")
    return 0
