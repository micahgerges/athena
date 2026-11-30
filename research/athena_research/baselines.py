"""Baseline producers — the bar every model must beat.

All parameters are literature-fixed (no fitting on our data), so there is no
train window for them: they're evaluated purely out-of-sample by design.

Convention shared by every producer:
    at origin t (bar t closed), predict the FORWARD h-bar return
    close[t+h]/close[t] - 1  as a signed float.
"""
from __future__ import annotations

import pandas as pd

HORIZON = 12  # hours — set by the bench, overridden per run


def ewma_forecast(bars: pd.DataFrame, h: int, lam: float = 0.94) -> pd.Series:
    """RiskMetrics EWMA of per-bar returns (alpha = 1-lam), scaled to h bars."""
    r = bars["close"].pct_change()
    ewm = r.ewm(alpha=1.0 - lam, min_periods=10).mean()
    return ewm * h


def momentum_forecast(bars: pd.DataFrame, h: int, lookback: int = 20) -> pd.Series:
    """Past `lookback`-bar return reused as the next-h forecast (sign carrier)."""
    c = bars["close"]
    return c / c.shift(lookback) - 1.0


def reversal_forecast(bars: pd.DataFrame, h: int, lookback: int = 5) -> pd.Series:
    """Short-window mean reversion: negative of the past 5-bar move."""
    c = bars["close"]
    return -(c / c.shift(lookback) - 1.0)


def mom1_forecast(bars: pd.DataFrame, h: int) -> pd.Series:
    """Last-bar continuation: r_t as the forecast."""
    return bars["close"].pct_change()


def agreement_forecast(bars: pd.DataFrame, h: int) -> pd.Series:
    """Registered trial (declared 2026-11-30, pre-declared bar: ETH pooled
    > +74.1% AND >= 9/12 positive windows — i.e. beat the standing winner).

    Conviction filter: trade ONLY when 20-bar momentum and the RiskMetrics
    EWMA agree in sign. Disagreement → 0 (no trade). Thesis: agreement =
    higher-conviction subset of mom20's trades (the k=1.0 insight, applied
    across two different signal families instead of a magnitude threshold)."""
    m = momentum_forecast(bars, h)
    e = ewma_forecast(bars, h)
    agree = (m > 0) & (e > 0) | (m < 0) & (e < 0)
    return m.where(agree, 0.0)


BASELINES = {
    "ewma094": ewma_forecast,
    "mom20": momentum_forecast,
    "rev5": reversal_forecast,
    "mom1": mom1_forecast,
    "agreement": agreement_forecast,
}
