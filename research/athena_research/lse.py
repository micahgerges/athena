"""LSE Data (London Strategic Edge) — the missing half for the
tokenized-stock lane and the decision model's regime features.

Why this resource (owner pick,2026-12-02): the free plan (50 GB/month,
10 exports/hr, 2.5M rows each, one key) covers what we lack:
  - US/UK/CA equities with tick+candles at14 resolutions → the
    UNDERLYING market data for tokenized stocks (token price vs
    underlying = peg/arbitrage analysis for the RWA lane)
  -41.8k macro series (to1900),587 bond yields, economic calendar,
    insider trades, COT → REGIME FEATURES for the decision model
    (currently it only sees price/volume)
  - commodities/indices/FX/ETFs → cross-asset correlation features
  -56 cryptos → second-source cross-check of our Binance/Kraken plane

Key: LSE_API_KEY (free signup → root .env, same pattern as HELIUS/
FOMOAPI). License: research/trading/ML training OK, NO redistribution —
data/ is gitignored, so we're compliant by construction.

Everything TTL-cached under data/lse_cache/ (the free plan counts rows
and downloads; caching keeps us far under the limits). API shapes are
read defensively (their docs drift) — `lse --check` validates a fresh
key end-to-end.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import time

CACHE_TTL = {
    "regime": 86400.0,       # daily features: rebuild once a day
    "calendar": 86400.0,
    "assets": 86400.0,
    "crosscheck": 604800.0,  # data-quality check: weekly
    "equity": 86400.0,
}


def _key() -> str:
    v = os.environ.get("LSE_API_KEY", "")
    if v:
        return v
    p = pathlib.Path("/app/.env")
    if p.exists():
        for line in p.read_text().splitlines():
            if line.startswith("LSE_API_KEY="):
                v = line.split("=", 1)[1].strip()
                if v:
                    return v
    raise RuntimeError(
        "LSE_API_KEY not configured — free key from "
        "londonstrategicedge.com → root .env (same pattern as HELIUS/FOMOAPI)")


def _client():
    from lse import LSE
    return LSE(api_key=_key())


def _cache_root() -> pathlib.Path:
    return pathlib.Path("/app/data/lse_cache")


def _cached(name: str, builder, root: pathlib.Path | None = None,
            ttl: float | None = None):
    """TTL cache (free-plan row budgets depend on us not re-fetching)."""
    root = root or _cache_root()
    ttl = CACHE_TTL.get(name, 86400.0) if ttl is None else ttl
    path = root / f"{name}.json"
    if path.exists():
        try:
            blob = json.loads(path.read_text())
            if time.time() - float(blob.get("ts", 0)) < ttl:
                return blob["data"]
        except Exception:  # noqa: BLE001 — corrupt cache → refetch
            pass
    data = builder()
    root.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"ts": time.time(), "data": data},
                               default=str))
    return data


# ------------------------------------------------------------ features
def _row_date(r: dict) -> str | None:
    """First date-like value in a row (their row keys drift)."""
    for k in ("date", "timestamp", "time", "start", "obs_date", "period"):
        v = r.get(k)
        if v:
            return str(v)[:10]
    return None


def _row_value(r: dict) -> float | None:
    for k in ("value", "close", "price", "level", "val"):
        v = r.get(k)
        try:
            if v is not None:
                return float(v)
        except (TypeError, ValueError):
            continue
    return None


def build_regime_features(series_map: dict[str, list[dict]],
                          events: list[dict],
                          dates: list[str]) -> list[dict]:
    """Pure: daily features from macro series + calendar events.
    series_map: {name: [{date, value}...]}; events: [{date, ...}].
    days_to_event = calendar days until the next US event (regime hint:
    pre/post-CPI and FOMC days behave differently)."""
    out = []
    series_norm: dict[str, dict[str, float]] = {}
    for name, rows in series_map.items():
        m: dict[str, float] = {}
        for r in rows or []:
            d, v = _row_date(r), _row_value(r)
            if d and v is not None:
                m[d] = v
        series_norm[name] = m
    ev_dates = sorted({d for d in (_row_date(e) for e in events) if d})
    today = dt.date.today()
    for d in dates:
        row: dict = {"date": d}
        for name, m in series_norm.items():
            # last known value at or before d (their series are sparse)
            known = [v for k, v in m.items() if k <= d]
            row[name] = known[-1] if known else None
        future = [ed for ed in ev_dates if ed >= d]
        row["days_to_event"] = (
            (dt.date.fromisoformat(future[:1][0]) - dt.date.fromisoformat(d)).days
            if future else None)
        row["event_today"] = 1 if d in ev_dates else 0
        out.append(row)
    return out


def crosscheck_diff(a: list[float], b: list[float]) -> dict:
    """Pure: aligned-series deviation (data-quality gate for our plane)."""
    pairs = [(x, y) for x, y in zip(a, b)
             if x is not None and y is not None and x > 0 and y > 0]
    if not pairs:
        return {"n": 0}
    diffs = [abs(x / y - 1.0) * 100.0 for x, y in pairs]
    diffs.sort()
    n = len(diffs)
    return {"n": n,
            "mean_pct": round(sum(diffs) / n, 4),
            "median_pct": round(diffs[n // 2], 4),
            "max_pct": round(diffs[-1], 4)}


# ------------------------------------------------------------- fetchers
def check() -> int:
    """Key + plan + coverage sanity (first thing to run after signup)."""
    c = _client()
    print(f"key: …{_key()[-6:]}")
    try:
        u = c.usage()
        print(f"usage: {json.dumps(u, default=str)[:300]}")
    except Exception as e:  # noqa: BLE001
        print(f"usage: unavailable ({str(e)[:100]})")
    try:
        mk = c.markets()
        names = [m.get("name") or m.get("market") or str(m)
                 for m in (mk if isinstance(mk, list) else [mk])]
        print(f"markets: {', '.join(str(n) for n in names[:14])}")
    except Exception as e:  # noqa: BLE001
        print(f"markets: unavailable ({str(e)[:100]})")
    try:
        rows = c.candles("BTC/USD", "1d", limit=3)
        print(f"sample BTC/USD daily: {len(rows)} rows, "
              f"latest {json.dumps(rows[:1], default=str)[:160]}")
    except Exception as e:  # noqa: BLE001
        print(f"sample candles failed: {str(e)[:160]}")
    return 0


def regime(since: str = "2024-01-01") -> int:
    """Regime features (macro + calendar) → print + save parquet."""
    import pandas as pd

    c = _client()
    today = dt.date.today().isoformat()
    dates = pd.date_range(since, today, freq="D").strftime("%Y-%m-%d").tolist()

    def fetch_series() -> dict:
        out = {}
        for code in ("US.interest_rate", "US.core_inflation_rate", "US10Y"):
            try:
                out[code] = c.series(code, start=since) or []
            except Exception as e:  # noqa: BLE001
                print(f"  series {code}: {str(e)[:80]}")
        return out

    def fetch_calendar() -> list:
        try:
            ev = c.economic_calendar(region="US", start=since)
            return ev if isinstance(ev, list) else []
        except Exception as e:  # noqa: BLE001
            print(f"  calendar: {str(e)[:80]}")
            return []

    series_map = _cached("regime", fetch_series)
    events = _cached("calendar", fetch_calendar)
    feats = build_regime_features(series_map, events, dates)
    df = pd.DataFrame(feats)
    out = pathlib.Path("/app/data/market/lse_regime.parquet")
    out.parent.mkdir(parents=True, exist_ok=True)
    df.to_parquet(out, index=False)
    filled = {k: int(df[k].notna().sum()) for k in df.columns if k != "date"}
    print(f"regime features → {out} ({len(df)} days) coverage: {filled}")
    return 0


def crosscheck(pair: str = "BTC/USDT") -> int:
    """Second-source bar check: LSE vs our Binance plane (weekly cache).
    Default BTC/USDT = our plane's actual pair name (Binance quotes Tether;
    LSE resolves BTC/USDT → their crypto catalogue too)."""
    from . import data, ledger

    c = _client()
    ours = data.load(ledger.data_dir(), pair, 60)
    ours_daily = ours["close"].resample("1D").last().dropna()
    # ask only for OUR overlap window (also keeps us inside the free
    # plan's 10-year history wall: from 2016-12-02)
    start = ours_daily.index[0].strftime("%Y-%m-%d")

    def fetch_lse() -> list:
        rows = c.candles(pair, "1d", start=start,
                         limit=len(ours_daily) + 50)
        return rows if isinstance(rows, list) else []

    rows = _cached(f"crosscheck-{pair.replace('/', '_')}", fetch_lse)
    theirs = {}
    for r in rows:
        d, v = _row_date(r), _row_value(r)
        if d and v:
            theirs[d] = v
    both = [(float(v), theirs[d.strftime("%Y-%m-%d")])
            for d, v in ours_daily.items()
            if d.strftime("%Y-%m-%d") in theirs]
    res = crosscheck_diff([x for x, _ in both], [y for _, y in both])
    print(f"crosscheck {pair}: our Binance vs LSE daily closes → {res}")
    if res.get("n", 0) and res.get("mean_pct", 99) > 1.0:
        print("  WARN: mean deviation >1% — investigate before trusting "
              "either source for this pair")
    return 0


def equity(symbol: str, timeframe: str = "1h", since: str = "2026-01-01",
           until: str | None = None) -> int:
    """RWA-lane foundation: underlying equity candles → the research
    data plane (data/market/lse/, same schema as Binance/Kraken)."""
    from . import data, ledger

    c = _client()
    rows = c.candles(symbol, timeframe, start=since, end=until)
    if not rows:
        print(f"{symbol}: no rows")
        return 1
    import pandas as pd

    df = pd.DataFrame(rows)
    ts_col = next((k for k in ("timestamp", "time", "date", "datetime")
                   if k in df.columns), None)
    if ts_col is None:
        print(f"{symbol}: no timestamp column in {list(df.columns)}")
        return 1
    df["ts"] = pd.to_datetime(df[ts_col], utc=True, errors="coerce")
    df = df.dropna(subset=["ts"]).sort_values("ts")
    for col in ("open", "high", "low", "close", "volume"):
        if col not in df.columns:
            df[col] = 0.0 if col == "volume" else df["close"]
    path = data.save(df[["ts", "open", "high", "low", "close", "volume"]],
                     ledger.data_dir(), symbol, _tf_minutes(timeframe),
                     source="lse")
    print(f"{symbol} {timeframe}: {len(df)} rows → {path}")
    return 0


def _tf_minutes(tf: str) -> int:
    return {"1s": 1, "5s": 5, "1m": 1, "5m": 5, "15m": 15, "30m": 30,
            "1h": 60, "4h": 240, "1d": 1440}.get(tf, 60)
