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


def underlying_of(symbol: str) -> str:
    """xStocks convention: underlying + x (NVDAx → NVDA). Non-x tickers
    pass through untouched."""
    s = str(symbol or "").strip()
    if len(s) > 2 and s.endswith(("x", "X")):
        return s[:-1]
    return s


def reliable(res: dict, max_band_pct: float = 5.0,
             min_aligned: int = 40) -> bool:
    """The reliability filter (scale-agnostic): a trustworthy tokenized
    stock hugs its underlying — total drift BAND tight and enough
    session-hours of evidence. Wide bands = depeg risk, not a deal."""
    if res.get("aligned", 0) < min_aligned:
        return False
    band = float(res.get("dev_max_pct") or 0) - float(res.get("dev_min_pct") or 0)
    return band <= max_band_pct


def top_universe(rows: list[dict], n: int) -> list[str]:
    """Pure: rank catalogue rows by lifetime activity (ticks) — the most
    traded underlyings first (data-driven, not a hardcoded list)."""
    def ticks(r: dict) -> float:
        try:
            return float(r.get("ticks") or 0)
        except (TypeError, ValueError):
            return 0.0

    out = []
    for r in sorted(rows, key=ticks, reverse=True):
        sym = str(r.get("symbol") or "").strip()
        if sym and sym not in out:
            out.append(sym)
        if len(out) >= n:
            break
    return out


# curated fallback when the LSE catalogue is unreachable (large caps +
# index ETFs — the scan still works, just less adaptive)
FALLBACK_UNDERLYINGS = [
    "AAPL", "NVDA", "MSFT", "TSLA", "AMZN", "GOOGL", "META", "AVGO",
    "AMD", "SPY", "QQQ", "COIN", "MSTR", "PLTR", "CRCL",
]


def _fetch_universe(limit: int) -> list[str]:
    from . import lse

    rows = lse._client().catalog("stocks")
    rows = rows if isinstance(rows, list) else []
    top = top_universe(rows, limit)
    # ETFs live in another catalogue on some plans — merge if reachable
    try:
        etfs = lse._client().catalog("etfs")
        top = top_universe(
            [{"symbol": r.get("symbol"), "ticks": r.get("ticks")}
             for r in (etfs if isinstance(etfs, list) else [])], 5) + top
    except Exception:  # noqa: BLE001 — optional
        pass
    seen: list[str] = []
    for s in top:
        if s not in seen:
            seen.append(s)
    return seen[:limit]


def _ds_best_pair(query: str) -> dict | None:
    """DexScreener search → deepest pool for the query (keyless)."""
    import requests

    r = requests.get(f"https://api.dexscreener.com/latest/dex/search?q={query}",
                     headers={"User-Agent": "Mozilla/5.0"}, timeout=20)
    r.raise_for_status()
    pairs = (r.json() or {}).get("pairs") or []
    if not pairs:
        return None
    return max(pairs, key=lambda p: float(
        (p.get("liquidity") or {}).get("usd") or 0))


def _cache(name: str, builder, ttl: float = 86400.0):
    from . import lse as lse_mod
    return lse_mod._cached(name, builder, ttl=ttl)


GECKO = "https://api.geckoterminal.com/api/v2"


def _gecko_get(url: str, retries: int = 1):
    """Gecko GET (30 req/min free) — one patient retry on429."""
    import time as _time

    import requests
    hdr = {"User-Agent": "Mozilla/5.0", "Accept": "application/json"}
    for attempt in range(retries + 1):
        r = requests.get(url, headers=hdr, timeout=25)
        if r.status_code == 429 and attempt < retries:
            _time.sleep(35)          # shared bucket (scout uses it too)
            continue
        r.raise_for_status()
        return r.json()
    raise RuntimeError("gecko rate-limited twice — retry shortly")


def gecko_pool(network: str, mint: str) -> str:
    """Deepest Gecko pool for a mint (per-token endpoint — their SEARCH
    index misses xStocks; this endpoint has them: NVDAx/SPYx =20 pools).
    Pool ids are stable → cached24h (halves the Gecko call budget)."""
    def fetch() -> str:
        d = _gecko_get(f"{GECKO}/networks/{network}/tokens/{mint}/pools")
        pools = d.get("data") or []
        if not pools:
            raise RuntimeError(
                f"no Gecko pools for {mint[:14]}… — token not covered (feed gap)")
        best = max(pools, key=lambda p: float(
            (p.get("attributes") or {}).get("reserve_in_usd") or 0))
        pid = str(best.get("id") or "")
        return pid.split("_", 1)[1] if "_" in pid else pid

    return _cache(f"rwa-pool-{network}-{mint[:24]}", fetch, ttl=86400.0)


def gecko_hourly(network: str, pool: str, hours: int) -> list[tuple[int, float]]:
    """Hourly closes [(unix_s, price)], last `hours` (session gaps for
    the underlying are normal; token trades24/7)."""
    limit = min(hours + 48, 1000)
    d = _gecko_get(
        f"{GECKO}/networks/{network}/pools/{pool}/ohlcv/hour"
        f"?aggregate=1&limit={limit}")
    rows = ((d.get("data") or {}).get("attributes") or {}).get("ohlcv_list") or []
    cutoff = int((dt.datetime.now(dt.timezone.utc)
                  - dt.timedelta(hours=hours)).timestamp())
    out = []
    for r in rows:
        if len(r) >= 5:
            try:
                ts = int(r[0])
                if ts >= cutoff:
                    out.append((ts, float(r[4])))
            except (TypeError, ValueError):
                continue
    return sorted(out)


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
    """Token hourly closes via Gecko's per-token pools endpoint (works
    for xStocks even though their SEARCH index misses them)."""
    cache_key = f"rwa-tok-{mint[:20]}-{hours}"

    def fetch() -> list:
        pool = gecko_pool(network, mint)
        return gecko_hourly(network, pool, hours)

    return [(int(t), float(p)) for t, p in _cache(cache_key, fetch, ttl=1800.0)]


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


def scan(limit: int = 40, min_liq: float = 50_000.0, k: int = 8,
         hours: int = 168) -> int:
    """INTELLIGENT DISCOVERY — whatever tokenized stocks exist, found
    (not hardcoded): LSE top-traded underlyings → DexScreener
    "{sym}x" discovery → peg reliability filter → ranked watchlist
    (saved to data/rwa_watch.json — the M5 lane trades from THIS)."""
    import time as _time

    # 1) universe of underlyings (data-driven; curated fallback)
    try:
        universe = _cache("rwa_universe", lambda: _fetch_universe(limit))
    except Exception as e:  # noqa: BLE001
        print(f"rwa scan: catalogue unavailable ({str(e)[:80]}) — curated fallback")
        universe = FALLBACK_UNDERLYINGS[:limit]
    print(f"universe: {len(universe)} underlyings (top by lifetime activity)")

    # 2) discover: DexScreener per underlying (proven suffix-x convention)
    found: dict = {}
    noise = 0
    for sym in universe:
        expect = f"{sym}x".upper()
        try:
            best = _ds_best_pair(expect)
        except Exception:  # noqa: BLE001 — one search failing ≠ scan fails
            continue
        if not best:
            continue
        tok = best.get("baseToken") or {}
        if str(tok.get("symbol") or "").upper() != expect:
            noise += 1          # wrong token surfaced → reliability gate
            continue
        liq = float((best.get("liquidity") or {}).get("usd") or 0)
        if liq < min_liq or not tok.get("address"):
            continue
        found[tok["address"]] = {
            "mint": tok["address"], "underlying": sym,
            "symbol": tok.get("symbol"),
            "chain": best.get("chainId") or "solana",
            "dex": best.get("dexId"), "liq": liq,
        }
        _time.sleep(0.35)
    print(f"discovered: {len(found)} tokenized candidates "
          f">= ${min_liq:,.0f} liquidity ({noise} rejected as noise)")

    if not found:
        print("nothing discovered — issuer coverage or query issue")
        return 0

    # 3) analyze the DEEPEST candidates (throttled — Gecko 30 req/min)
    ranked = sorted(found.values(), key=lambda r: -r["liq"])[:k]
    reports = []
    for r in ranked:
        try:
            res = analyze(r["mint"], r["underlying"],
                          network=r["chain"], hours=hours)
            res["liquidity_usd"] = r["liq"]
            res["dex"] = r["dex"]
            res["reliable"] = reliable(res)
            reports.append(res)
            band = ((res.get("dev_max_pct") or 0)
                    - (res.get("dev_min_pct") or 0))
            if (res.get("aligned") or 0) < 40:
                mark = "insufficient-evidence"   # same rule as reliable()
            elif not res["reliable"]:
                mark = "wide-peg"                # depeg risk — avoid
            else:
                mark = "RELIABLE"
            print(f"  {r['symbol']} vs {r['underlying']} "
                  f"liq ${r['liq']:,.0f} · band {band:.2f}% · "
                  f"z {res.get('z')} · {mark}")
        except Exception as e:  # noqa: BLE001 — one bad token ≠ scan fails
            print(f"  {r['symbol']}: {str(e)[:90]}")
        _time.sleep(3.0)

    # 4) save the watchlist (the M5 lane trades from THIS file)
    out = pathlib.Path("/app/data/rwa_watch.json")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({
        "ts": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "universe": len(universe),
        "discovered": len(found),
        "reports": reports,
    }, default=str, indent=1))
    rel = [r for r in reports if r.get("reliable")]
    actionable = [r for r in rel if abs(r.get("z") or 0) >= 2.0]
    print(f"scan -> {out} · reliable {len(rel)}/{len(reports)} · "
          f"|z|>=2 actionable {len(actionable)}")
    return 0
