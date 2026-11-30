"""Readiness score — DESIGN §7 made computable (and pre-registered).

The harness REPORTS readiness; thresholds are fixed here in code, never in
the model's hands (anti-reward-hacking: the agent cannot move its own
graduation bar). Evaluation candidate = best pooled walk-forward config.

Gates (v1, declared 2026-11-30):
  G1 pooled net > 0 AND weighted exp > 0   (survives costs, full history)
  G2 positive windows >= 9/12              (consistency)
  G3 >= 1 positive window in EACH half    (works in >= 2 regimes)
  G4 DSR >= 0.95                          (beats best-of-N null, honestly)
  G5 exp survives 2x assumed cost          (exp30 - 20bps > 0)
Overall READY = all gates pass.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib

from . import ledger

MIN_POS_WINDOWS = 9
TOTAL_WINDOWS = 12
DSR_BAR = 0.95
COST_DOUBLE_BPS = 20.0  # extra bps beyond the assumed 30 RTT


def _walkforward_configs(conn) -> dict[tuple, dict]:
    """(pair, producer, k, gate) → pooled stats, from walkforward ledger rows
    (latest row per config×window wins; validation rows share params).
    NOTE: pair lives inside the params JSON — the runs table has no pair column."""
    rows = conn.execute(
        "SELECT params, window, metrics FROM runs ORDER BY id DESC"
    ).fetchall()

    seen: dict[tuple, set] = {}
    groups: dict[tuple, list] = {}
    for params_s, window, metrics_s in rows:
        try:
            params = json.loads(params_s)
        except Exception:
            continue
        if not params.get("walkforward") or metrics_s is None:
            continue
        if params.get("pair") is None:
            continue  # legacy pre-fix rows (superseded; pair now recorded)
        try:
            met = json.loads(metrics_s)
        except Exception:
            continue
        if met.get("net_total_rtt30") is None:
            continue
        key = (
            params.get("pair"),
            params.get("producer"),
            params.get("k"),
            params.get("gate", "none"),
        )
        cfg_key = key + (window,)
        if cfg_key in seen.setdefault(key, set()):
            continue  # latest-first → first occurrence wins
        seen[key].add(cfg_key)
        groups.setdefault(key, []).append(met)
    return {k: _pooled(v) for k, v in groups.items() if v}


def _pooled(mets: list[dict]) -> dict:
    n = sum(int(m.get("trades") or 0) for m in mets)
    wexp = sum((m.get("exp_rtt30") or 0) * int(m.get("trades") or 0) for m in mets) / max(n, 1)
    net = 1.0
    for m in mets:
        net *= 1.0 + (m.get("net_total_rtt30") or 0)
    net -= 1.0
    pos = sum(1 for m in mets if (m.get("exp_rtt30") or 0) > 0)
    dsrs = [m.get("dsr") for m in mets if m.get("dsr") is not None]
    return {
        "windows": len(mets),
        "pos_windows": pos,
        "wexp": wexp,
        "net": net,
        "best_dsr": max(dsrs) if dsrs else None,
        "exp_rtt30": wexp,
        "per_window": mets,  # chronological? caller sorts — halves use order added
    }


def evaluate(pooled: dict) -> dict:
    exps = [m.get("exp_rtt30") or 0 for m in pooled.get("per_window", [])]
    half = max(len(exps) // 2, 1)
    first_half_pos = sum(1 for e in exps[:half] if e > 0)
    second_half_pos = sum(1 for e in exps[half:] if e > 0)
    g = {
        "G1_net_and_exp_positive": pooled["net"] > 0 and pooled["wexp"] > 0,
        "G2_pos_windows": pooled["pos_windows"] >= MIN_POS_WINDOWS,
        "G3_two_regimes": first_half_pos >= 1 and second_half_pos >= 1,
        "G4_dsr_bar": (pooled.get("best_dsr") or 0) >= DSR_BAR,
        "G5_survives_2x_cost": (pooled["wexp"] - COST_DOUBLE_BPS / 10_000.0) > 0,
    }
    g["_halves"] = (first_half_pos, second_half_pos, half)
    return g


def run(pairs: list[str] | None = None) -> int:
    data_dir = pathlib.Path(os.environ.get("ATHENA_DATA", "/app/data"))
    conn = ledger.connect(data_dir / "ledger.db")
    configs = _walkforward_configs(conn)
    conn.close()

    results = []
    for key, pooled in sorted(configs.items()):
        pair, prod, k, gate = key
        if pairs and pair not in pairs:
            continue
        g = evaluate(pooled)
        results.append({"pair": pair, "producer": prod, "k": k, "gate": gate,
                        "pooled": pooled, "gates": g})

    if not results:
        print("readiness: no walkforward rows in ledger — run `walkforward` first")
        return 1

    # candidate = best pooled net
    results.sort(key=lambda r: -r["pooled"]["net"])
    best = results[0]
    gates = {k: v for k, v in best["gates"].items() if not k.startswith("_")}
    all_pass = all(gates.values())
    halves = best["gates"].get("_halves", (0, 0, 1))

    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"readiness-{ts}.md"
    lines = [
        f"# Athena readiness score — {ts}",
        "",
        f"**CANDIDATE: {best['pair']} · {best['producer']} · k={best['k']} · gate={best['gate']}**",
        "",
        f"pooled net {best['pooled']['net']:+.4f} · weighted exp {best['pooled']['wexp']:.6f} · "
        f"positive windows {best['pooled']['pos_windows']}/{best['pooled']['windows']} · "
        f"best DSR {best['pooled'].get('best_dsr')}",
        "",
        "| gate | bar | verdict |",
        "|---|---|---|",
        f"| G1 pooled net & exp > 0 | >0 | {'PASS' if best['gates']['G1_net_and_exp_positive'] else 'FAIL'} |",
        f"| G2 positive windows | ≥{MIN_POS_WINDOWS}/{TOTAL_WINDOWS} | {'PASS' if best['gates']['G2_pos_windows'] else 'FAIL'} |",
        f"| G3 two-regime coverage | ≥1 positive window in each timeline half | "
        f"{'PASS' if best['gates']['G3_two_regimes'] else 'FAIL'} "
        f"(first half {halves[0]}/{halves[2]}, second {halves[1]}/{len(range(0,0)) or 12 - halves[2]}) |",
        f"| G4 Deflated Sharpe | ≥{DSR_BAR} | {'PASS' if best['gates']['G4_dsr_bar'] else 'FAIL'} |",
        f"| G5 survives 2× cost (+{COST_DOUBLE_BPS:.0f}bps) | exp > 0 | {'PASS' if best['gates']['G5_survives_2x_cost'] else 'FAIL'} |",
        "",
        f"## OVERALL: {'READY FOR PAPER' if all_pass else 'NOT READY'}",
        "",
        "All other candidates (top 10 by pooled net):",
        "",
        "| pair | model | k | gate | net | pos-win | best DSR |",
        "|---|---|---|---|---|---|---|",
    ]
    for r in results[:10]:
        p = r["pooled"]
        lines.append(
            f"| {r['pair']} | {r['producer']} | {r['k']} | {r['gate']} "
            f"| {p['net']:+.4f} | {p['pos_windows']}/{p['windows']} | {p.get('best_dsr')} |"
        )
    path.write_text("\n".join(lines) + "\n")

    print("\n".join(lines[:20]))
    print(f"\nreadiness report → {path}")
    print(f"verdict: {'READY FOR PAPER' if all_pass else 'NOT READY'}")
    return 0 if all_pass else 2
