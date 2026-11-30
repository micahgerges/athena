"""Trade-level simulation with honest costs — where "accurate" becomes "money".

Signal accuracy/IC (bench.py) ≠ profitability. This module turns each
producer's signed forecasts into sequential, long-only spot trades with
fees + slippage, and reports expectancy net of costs, equity drawdown, and a
cost curve. Shorts/perps arrive with the M4 venue work.

Honesty rules:
  * entry fills at the signal bar's CLOSE (the producer saw that bar) —
    no lookahead; exit at close[t+h].
  * costs are charged round-trip on every trade (fee_bps + slip_bps per side).
  * pred <= 0 → cash (spot can't short); zeros are non-trades, not losses.
  * buy & hold over the same first→last origin window is the benchmark.
"""
from __future__ import annotations

import numpy as np
import pandas as pd

FEE_BPS = 10.0        # spot taker, majors-class (verify per venue in M3)
SLIP_BPS = 5.0        # modeled slippage per side
COST_POINTS_RTT = [0.0, 10.0, 30.0, 50.0]  # round-trip bps points to report


def _max_dd(equity: np.ndarray) -> float:
    peak = np.maximum.accumulate(equity)
    dd = equity / peak - 1.0
    return float(dd.min()) if len(dd) else 0.0


def simulate(
    pred: pd.Series,
    close: pd.Series,
    h: int,
    periods_per_year: float,
    fee_bps: float = FEE_BPS,
    slip_bps: float = SLIP_BPS,
) -> tuple[dict, np.ndarray]:
    """→ (metrics dict, net trade returns at default cost for DSR)."""
    p = pred.dropna()
    if p.empty:
        return {"trades": 0}, np.array([])

    entry = close.reindex(p.index)
    exit_ = close.shift(-h).reindex(p.index)  # exit price h bars later
    ok = entry.notna() & exit_.notna()
    p, entry, exit_ = p[ok], entry[ok], exit_[ok]
    if len(p) < 5:
        return {"trades": 0}, np.array([])

    long = p > 0  # spot: only longs; <=0 → cash
    gross = (exit_[long] / entry[long] - 1.0).to_numpy(dtype=float)
    n = int(len(gross))

    window_bnh = float(entry.iloc[-1] / entry.iloc[0] - 1.0)

    if n == 0:
        return {
            "trades": 0, "win_rate": None, "exp_rtt30": None,
            "net_total_rtt30": 0.0, "max_dd": 0.0, "sharpe_ann": None,
            "profit_factor": None, "bnh_window": window_bnh,
            "cost_curve": {},
        }, np.array([])

    def at_cost(rtt_bps: float) -> tuple[np.ndarray, float, float]:
        r = gross - rtt_bps / 10_000.0
        eq = np.cumprod(1.0 + r)
        return r, float(r.mean()), float(eq[-1] - 1.0)

    r_def, exp_def, total_def = at_cost((fee_bps + slip_bps) * 2.0)
    curve = {}
    for pt in COST_POINTS_RTT:
        _, e, t = at_cost(pt)
        curve[f"{int(pt)}"] = {"exp": round(e, 6), "total": round(t, 5)}

    wins = r_def[r_def > 0]
    losses = r_def[r_def <= 0]
    win_rate = float(len(wins) / n)
    pf = (
        float(wins.sum() / abs(losses.sum()))
        if len(losses) and losses.sum() != 0
        else None
    )
    sd = float(r_def.std(ddof=1)) if n > 1 else 0.0
    sharpe = (
        float(r_def.mean() / sd * np.sqrt(periods_per_year))
        if sd > 0 and n > 1
        else None
    )

    metrics = {
        "trades": n,
        "win_rate": round(win_rate, 4),
        "exp_rtt30": round(float(exp_def), 6),
        "net_total_rtt30": round(total_def, 5),
        "max_dd": round(_max_dd(np.cumprod(1.0 + r_def)), 5),
        "sharpe_ann": round(sharpe, 3) if sharpe is not None else None,
        "profit_factor": round(pf, 3) if pf is not None else None,
        "bnh_window": round(window_bnh, 5),
        "cost_curve": curve,
    }
    return metrics, r_def
