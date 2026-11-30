"""Market data → Parquet (the canonical research data plane).

Two sources, both keyless:
  * **binance** (default): official immutable monthly kline zips from
    data.binance.vision — deep history, reproducible, point-in-time files.
    Kraken's OHLC API is hard-clamped to 720 bars (verified 2026-11-30),
    so Binance dumps are the research store.
  * **kraken**: rolling window (what the live chart daemon feeds from).

Parquet layout: data/market/<source>/<PAIR>_<interval>m.parquet
"""
from __future__ import annotations

import pathlib
import time

import pandas as pd
import requests

KRAKEN_URL = "https://api.kraken.com/0/public/OHLC"
KRAKEN_INTERVALS = {1, 5, 15, 30, 60, 240, 1440, 10080, 21600}
_COLS = ["time", "open", "high", "low", "close", "vwap", "volume", "count"]

# Binance official monthly kline dumps (static CDN, keyless).
BINANCE_ZIP = (
    "https://data.binance.vision/data/spot/monthly/klines/{sym}/{iv}/{sym}-{iv}-{ym}.zip"
)
_KLINE_COLS = [
    "time", "open", "high", "low", "close", "volume", "close_time",
    "qvolume", "trades", "taker_buy_base", "taker_buy_quote", "ignore",
]


def pair_code(pair: str) -> str:
    """`BTC/USD` → Kraken's `XBTUSD` (BTC is XBT there); slash removed."""
    return pair.replace("BTC/", "XBT/").replace("/", "")


def binance_symbol(pair: str) -> str:
    """`BTC/USDT` → `BTCUSDT`."""
    return pair.replace("/", "").upper()


def norm_time(v: int) -> int:
    """Binance kline col0 is ms, but monthly files from 2025 onward ship µs
    (verified at the 2025-01 boundary, 2026-11-30). Normalize to ms."""
    return v // 1000 if v > 10**14 else v


def month_range(since: str, until: str | None = None) -> list[str]:
    """Closed months from `since` through `until` (default: last closed
    month — the current month's zip doesn't exist yet)."""
    start = pd.Timestamp(since, tz="UTC").tz_localize(None)
    now = pd.Timestamp.now(tz="UTC").tz_localize(None)
    last_closed = (now.replace(day=1) - pd.Timedelta(days=1)).to_period("M")
    end = (
        pd.Timestamp(until, tz="UTC").tz_localize(None).to_period("M")
        if until
        else last_closed
    )
    if end > last_closed:
        end = last_closed
    return [str(p) for p in pd.period_range(start=start.to_period("M"), end=end, freq="M")]


def norm_cursor(x: int) -> int:
    """Kraken's `last` cursor has shipped in both s and ms — normalize to s."""
    return x // 1000 if x > 10**11 else x


def market_path(
    data_dir: pathlib.Path, pair: str, interval_min: int, source: str = "binance"
) -> pathlib.Path:
    return (
        data_dir / "market" / source
        / f"{pair.replace('/', '_')}_{interval_min}m.parquet"
    )


def load(
    data_dir: pathlib.Path, pair: str, interval_min: int = 60, source: str = "binance"
) -> pd.DataFrame:
    path = market_path(data_dir, pair, interval_min, source)
    if not path.exists():
        raise FileNotFoundError(
            f"{path} missing — run: python -m athena_research download "
            f"--source {source} --pair {pair}"
        )
    df = pd.read_parquet(path)
    return df.set_index("ts").sort_index()


def save(
    df: pd.DataFrame, data_dir: pathlib.Path, pair: str, interval_min: int,
    source: str = "binance",
) -> pathlib.Path:
    path = market_path(data_dir, pair, interval_min, source)
    path.parent.mkdir(parents=True, exist_ok=True)
    df.to_parquet(path, index=False)
    return path


def fetch_all(
    pair: str,
    interval_min: int = 60,
    since: str = "2021-01-01",
    pause: float = 1.15,
    max_calls: int = 600,
    log=print,
) -> pd.DataFrame:
    if interval_min not in KRAKEN_INTERVALS:
        raise ValueError(f"interval {interval_min} not supported by Kraken")
    cursor = int(pd.Timestamp(since, tz="UTC").timestamp())
    now = time.time()
    rows: list[list] = []
    calls = 0
    while calls < max_calls:
        calls += 1
        resp = requests.get(
            KRAKEN_URL,
            params={"pair": pair_code(pair), "interval": interval_min, "since": cursor},
            timeout=30,
        )
        resp.raise_for_status()
        payload = resp.json()
        errs = payload.get("error") or []
        if errs:
            raise RuntimeError(f"kraken error: {errs}")
        result = payload["result"]
        key = next((k for k in result if k != "last"), None)
        bars = result.get(key) if key else None
        if not bars:
            break
        rows.extend(bars)
        newest = max(b[0] for b in bars)
        if calls % 10 == 0:
            log(f"  {pair}: {calls} calls, {len(rows)} rows, newest={pd.Timestamp(newest, unit='s', tz='UTC')}")
        if newest >= now - interval_min * 60 - 1:
            log(f"  {pair}: caught up to now after {calls} calls")
            break
        nxt = norm_cursor(int(result["last"]))
        if nxt <= cursor:  # hard progress guarantee
            nxt = newest + interval_min * 60
        cursor = nxt
        time.sleep(pause)
    if not rows:
        raise RuntimeError(f"kraken returned zero rows for {pair} since {since}")
    df = pd.DataFrame(rows)
    df = df.iloc[:, : len(_COLS)]
    df.columns = _COLS
    df = df.drop_duplicates(subset="time").sort_values("time").reset_index(drop=True)
    for col in _COLS:
        df[col] = pd.to_numeric(df[col], errors="coerce")
    df["ts"] = pd.to_datetime(df["time"], unit="s", utc=True)
    df = df[["ts", "time", "open", "high", "low", "close", "vwap", "volume"]]
    # sanity: hourly bars must be hourly
    deltas = df["time"].diff().dropna()
    if not deltas.empty and (deltas != interval_min * 60).mean() > 0.02:
        log(f"  WARNING {pair}: >2% of bar gaps are not {interval_min}m")
    return df


def fetch_binance(
    pair: str,
    since: str = "2021-01-01",
    until: str | None = None,
    interval_min: int = 60,
    pause: float = 0.4,
    log=print,
) -> pd.DataFrame:
    """Official monthly kline zips → one DataFrame (same schema as Kraken).

    Immutable, reproducible, point-in-time source files. Months that don't
    exist (pre-listing) are skipped and logged — the failure is recorded in
    the run output, never silently dropped.
    """
    import io
    import time
    import zipfile

    import requests

    sym = binance_symbol(pair)
    iv = f"{interval_min}m" if interval_min != 60 else "1h"
    frames = []
    months = month_range(since, until)
    log(f"  {pair}: {len(months)} months {months[0]}..{months[-1]}")
    for ym in months:
        url = BINANCE_ZIP.format(sym=sym, iv=iv, ym=ym)
        r = requests.get(url, timeout=60)
        if r.status_code == 404:
            log(f"  {pair}: {ym} not available (pre-listing?) — skipped")
            time.sleep(pause)
            continue
        r.raise_for_status()
        with zipfile.ZipFile(io.BytesIO(r.content)) as z:
            with z.open(z.namelist()[0]) as fh:
                dfm = pd.read_csv(fh, header=None, names=_KLINE_COLS)
        frames.append(dfm)
        time.sleep(pause)
    if not frames:
        raise RuntimeError(f"binance: zero months downloaded for {pair} since {since}")
    df = pd.concat(frames, ignore_index=True)
    for col in ("time", "open", "high", "low", "close", "volume", "qvolume"):
        df[col] = pd.to_numeric(df[col], errors="coerce")
    # ms → µs drift across file eras (norm_time), THEN dedup/sort
    df["time"] = df["time"].map(norm_time).astype("int64")
    df = df.drop_duplicates(subset="time").sort_values("time").reset_index(drop=True)
    vol = df["volume"].mask(df["volume"] == 0)  # float NaN — pd.NA breaks astype(float)
    df["vwap"] = df["qvolume"] / vol
    df["ts"] = pd.to_datetime(df["time"], unit="ms", utc=True)
    df = df[["ts", "time", "open", "high", "low", "close", "vwap", "volume"]]
    log(f"  {pair}: {len(df)} bars {df['ts'].iloc[0]} → {df['ts'].iloc[-1]}")
    return df
