"""Anti-overfitting math: trial counting + Deflated Sharpe (Bailey & LdP).

The DSR answers: "given HOW MANY variants we tried, is this Sharpe still
distinguishable from the best of N random tries?" — unlogged trials don't
exist, failed trials still count (multiplicity is the point).
"""
from __future__ import annotations

import json
import math
import sqlite3

import numpy as np
from scipy.stats import norm

EULER = 0.5772156649015329


def distinct_trials(conn: sqlite3.Connection, producer: str) -> int:
    """N = distinct parameterizations of a producer across ALL its runs
    (ok + failed). Re-runs with identical params are one variant."""
    rows = conn.execute(
        "SELECT params FROM runs WHERE producer = ?", (producer,)
    ).fetchall()
    seen = set()
    for (params,) in rows:
        try:
            seen.add(json.dumps(json.loads(params), sort_keys=True))
        except Exception:
            seen.add(str(params))
    return max(1, len(seen))


def deflated_sharpe(
    returns: np.ndarray, n_trials: int, periods_per_year: float | None = None
) -> dict:
    """DSR ∈ [0,1]: P(true SR > expected best-of-N under the null).

    Operates on per-period returns (scale-free: uses the per-period SR
    estimator; ann. SR is reported alongside for readability)."""
    r = np.asarray(returns, dtype=float)
    r = r[np.isfinite(r)]
    t = len(r)
    if t < 10:
        return {"sr": None, "dsr": None, "n_trials": n_trials, "note": "too few returns"}
    sd = r.std(ddof=1)
    if sd == 0:
        return {"sr": None, "dsr": None, "n_trials": n_trials, "note": "zero variance"}
    sr = float(r.mean() / sd)
    skew = float(pd_skew(r))
    kurt = float(pd_kurt(r))  # Pearson (normal → 3)

    # Lo (2002) variance of the SR estimator under non-normality
    var_sr = (1.0 + 0.5 * sr**2 - skew * sr + (kurt - 3.0) / 4.0 * sr**2) / (t - 1)
    var_sr = max(var_sr, 1e-12)

    n = max(1, int(n_trials))
    if n == 1:
        expected_best = 0.0
    else:
        z1 = norm.ppf(1.0 - 1.0 / n)
        z2 = norm.ppf(1.0 - 1.0 / (n * math.e))
        expected_best = math.sqrt(var_sr) * ((1.0 - EULER) * z1 + EULER * z2)

    # E[max SR̂ over N trials] already carries the √var factor inside
    # expected_best — DSR = Φ((SR̂ − E[max]) / SE).
    dsr = float(norm.cdf((sr - expected_best) / math.sqrt(var_sr)))
    out = {
        "sr": round(sr, 4),
        "dsr": round(min(max(dsr, 0.0), 1.0), 4),
        "n_trials": n,
        "skew": round(skew, 3),
        "kurt": round(kurt, 3),
        "n_returns": t,
    }
    if periods_per_year:
        out["sr_ann"] = round(sr * math.sqrt(periods_per_year), 3)
    return out


def pd_skew(r: np.ndarray) -> float:
    m = r.mean()
    s = r.std(ddof=0)
    return 0.0 if s == 0 else float(((r - m) ** 3).mean() / s**3)


def pd_kurt(r: np.ndarray) -> float:
    m = r.mean()
    s = r.std(ddof=0)
    return 3.0 if s == 0 else float(((r - m) ** 4).mean() / s**4)
