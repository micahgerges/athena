"""RWA lane foundation — tokenized-stock vs underlying analysis.

The missing half for tokenized equities: our memecoin machinery prices
the TOKEN (Gecko/DexScreener), LSE prices the UNDERLYING (US/UK/CA
equities). The signal between them = PEG DEVIATION: a tokenized stock
trades24/7 while its underlying trades sessions, so the ratio drifts
around its own mean — extreme, persistent drift is either opportunity
(mean-reversion) or depeg risk (exit/avoid).

Design notes (honest):
- SCALE-AGNOSTIC: tokens may be1:1 or1:100 with the share price, so we
  normalize by the window median ratio and measure deviation AROUND it
  (no assumption about denomination)
- SESSION-AWARE by construction: the join is an inner join on hourly
  timestamps — underlying gaps (nights/weekends) simply exclude those
  hours, so a wide weekend drift is not misread as depeg
- ANALYSIS ONLY (v1): reports deviation/z-score — no auto-trading; the
  paper lane for RWA is an M5 decision (venue + sizing), not this module
- pure math (peg_norm/zscore) is selftest'd; network paths are TTL-cached
"""
from __future__ import annotations

import datetime as dt
import json
import pathlib

import numpy as np


def peg_norm(token: list[float], underlying: list[float]) -> dict:
    """Scale-agnostic peg analysis on ALIGNED series (same timestamps).
    Returns window-median ratio (the assumed peg), per-point deviation
    percentages, current deviation and its z-score vs the window."""
    pairs = [(t, u) for t, u in zip(token, underlying)
             if t and u and t > 0 and u > 0]
    if len(pairs) < 12:
        return {"n": len(pairs)}
    ratios = np.array([t / u for t, u in pairs], dtype=float)
    peg = float(np.median(ratios))
    if peg <= 0:
        return {"n": len(pairs)}
    dev = (ratios / peg - 1.0) * 100.0          # % away from peg
    std = float(np.std(dev)) or 1e-9
    return {
        "n": len(pairs),
        "peg_ratio": round(peg, 6),
        "dev_now_pct": round(float(dev[-1]), 3),
        "dev_mean_pct": round(float(np.mean(dev)), 3),
        "dev_min_pct": round(float(np.min(dev)), 3),
        "dev_max_pct": round(float(np.max(dev)), 3),
        "z": round((float(dev[-1]) - float(np.mean(dev))) / std, 2),
        "z_extreme": round(max(abs(float(np.min(dev))),
                               abs(float(np.max(dev)))) / std, 2),
    }


def verdict_from_z(z: float | None) -> str:
    """Code-side reading of the deviation z-score (analysis v1 — the
    same fences philosophy: fixed thresholds, registered, no model)."""
    if z is None:
        return "insufficient-data"
    if z >= 2.0:
        return "token-rich (premium): late entry / depeg-risk watch"
    if z <= -2.0:
        return "token-cheap (discount): accumulation zone / depeg risk"
    return "at peg (normal)"


def _cache(name: str, builder, ttl: float = 86400.0):
    from . import lse as lse_mod
    return lse_mod._cached(name, builder, ttl=ttl)


def _underlying_hourly(symbol: str, hours: int) -> list[tuple[int, float]]:
    """LSE hourly closes → [(unix_ts, price)] (session gaps kept: the
    peg join treats absence as 'market closed', not 'price died')."""
    from . import lse

    start = (dt.datetime.now(dt.timezone.utc)
             - dt.timedelta(hours=hours)).strftime("%Y-%m-%d")

    def fetch() -> list:
        rows = lse._client().candles(symbol, "1h", start=start,
                                     limit=hours + 24)
        return rows if isinstance(rows, list) else []

    rows = _cache(f"rwa-{symbol}-1h", fetch)
    out = []
    for r in rows:
        ts, px = None, None
        for k in ("timestamp", "time", "date", "datetime"):
            if r.get(k):
                try:
                    ts = int(dt.datetime.fromisoformat(
                        str(r[k]).replace("Z", "+00:00")).timestamp())
                except ValueError:
                    try:
                        ts = int(float(r[k]))
                    except (TypeError, ValueError):
                        ts = None
                break
        for k in ("close", "price", "value"):
            try:
                if r.get(k) is not None:
                    px = float(r[k])
                    break
            except (TypeError, ValueError):
                continue
        if ts and px:
            out.append((ts, px))
    return sorted(out)


def _token_hourly(mint: str, network: str, hours: int) -> list[tuple[int, float]]:
    """Gecko hourly closes for the token via our bars helpers."""
    from . import bars as bars_mod

    pool = bars_mod.gecko_pool_for(network, mint)
    gecko = bars_mod.fetch_gecko(network, pool, 60, min(hours + 48, 1000))
    cutoff = int((dt.datetime.now(dt.timezone.utc)
                  - dt.timedelta(hours=hours)).timestamp())
    return sorted((b.time, b.close) for b in gecko if b.time >= cutoff)


def analyze(mint: str, underlying: str, network: str = "solana",
            hours: int = 168) -> dict:
    """One RWA report: token vs underlying peg over `hours`."""
    token = _token_hourly(mint, network, hours)
    under = _underlying_hourly(underlying, hours)
    u_map = dict(under)
    ts = [t for t, _ in token if t in u_map]           # session-hours join
    tok = [p for t, p in token if t in u_map]
    und = [u_map[t] for t in ts]
    res = peg_norm(tok, und)
    res.update({
        "mint": mint, "underlying": underlying,
        "network": network, "hours": hours,
        "token_bars": len(token), "underlying_bars": len(under),
        "aligned": len(ts),
        "verdict": verdict_from_z(res.get("z")),
        "as_of": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "session_hint": ("US session hours dominate; overnight/weekend "
                         "gaps in the underlying are EXPECTED (inner join)"),
    })
    return res


def run(mint: str, underlying: str, network: str = "solana",
        hours: int = 168) -> int:
    print(json.dumps(analyze(mint, underlying, network, hours),
                     indent=2, default=str))
    return 0
