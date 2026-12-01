"""Social layer — what MY people are trading (fomoapi.io).

Owner (2026-12-01): "for the memecoins we also have to take into account
what others are trading… look at who I'm following on fomo."

Sources (FOMOAPI_KEY; free tier = 250k credits/month):
  GET /v2/users/{handle}/following     ~1000 cr / pull   (≤200 names, FOMO cap)
  GET /v2/users/{handle}/positions       250 cr / call    (open + 25 recent)
  GET /v2/leaderboard/tokens/trending    250 cr (ETag → 304 = free)

Budget discipline — everything TTL-cached, NEVER fetched per scout pass:
  follows        7 days
  positions      24 h, TOP-K only (ranked by recent pnl + lifetime volume)
  trending       6 h, ETag revalidation (unchanged pulls cost 0)

All fetches are schema-tolerant (their payload shape has shifted before).
Failures degrade to the last cache — a dead social source never blocks the
hunt.
"""
from __future__ import annotations

import datetime as dt
import json
import pathlib
import time

import requests

BASE = "https://api.fomoapi.io"
UA = {"User-Agent": "athena-scout/0.2", "Accept": "application/json"}

# FOMO/Gecko-style numeric chain ids → our network names (board rows send
# ints; 1399811149 = Solana, 4663 = Robinhood Chain, EIP-155 elsewhere)
CHAIN_NAMES = {1399811149: "solana", 4663: "robinhood", 1: "ethereum",
               8453: "base", 56: "bsc", 10: "optimism", 137: "polygon",
               42161: "arbitrum", 59144: "linea", 1399811150: "monad"}


def _net_name(v) -> str:
    if v is None:
        return "solana"
    if isinstance(v, int):
        return CHAIN_NAMES.get(v, str(v))
    s = str(v).lower()
    if s.isdigit():
        return CHAIN_NAMES.get(int(s), s)
    return s


def _key() -> str:
    import os
    v = os.environ.get("FOMOAPI_KEY", "")
    if v:
        return v
    p = pathlib.Path("/app/.env")
    if p.exists():
        for line in p.read_text().splitlines():
            if line.startswith("FOMOAPI_KEY="):
                v = line.split("=", 1)[1].strip()
                if v:
                    return v
    raise RuntimeError("FOMOAPI_KEY not configured")


def _now() -> float:
    return time.time()


def _load(path: pathlib.Path) -> dict:
    try:
        return json.loads(path.read_text())
    except (OSError, json.JSONDecodeError):
        return {}


def _save(path: pathlib.Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(obj, default=str))


def _fresh(cache: dict, ttl_s: float) -> bool:
    ts = cache.get("fetched_at", 0)
    return bool(ts) and (_now() - float(ts)) < ttl_s


def _get(path_q: str, etag: str | None = None, timeout: int = 40):
    """GET with Bearer + optional If-None-Match. Returns
    (status, headers, json|None). Never raises on HTTP status."""
    hdrs = dict(UA)
    hdrs["authorization"] = f"Bearer {_key()}"
    if etag:
        hdrs["If-None-Match"] = etag
    try:
        r = requests.get(BASE + path_q, headers=hdrs, timeout=timeout)
    except requests.RequestException:
        return 0, {}, None
    body = None
    if r.status_code == 200:
        try:
            body = r.json()
        except ValueError:
            body = None
    return r.status_code, dict(r.headers), body


def _find_list(body, want_key: str) -> list[dict]:
    """First list of dicts at/near the top whose rows carry `want_key`."""
    if isinstance(body, list):
        if body and isinstance(body[0], dict) and want_key in body[0]:
            return body
        return []
    if not isinstance(body, dict):
        return []
    for k in ("traders", "following", "users", "positions", "trades",
              "tokens", "items", "data"):
        v = body.get(k)
        if isinstance(v, list) and v and isinstance(v[0], dict) and want_key in v[0]:
            return v
    # last resort: any top-level list of dicts with the key
    for v in body.values():
        if isinstance(v, list) and v and isinstance(v[0], dict) and want_key in v[0]:
            return v
    return []


# ---------------------------------------------------------------- follows --

def fetch_follows(handle: str, ttl_days: float = 7.0,
                  cache_path: pathlib.Path | None = None,
                  force: bool = False) -> list[dict]:
    """Who `handle` follows, annotated by FOMO (pnl24h, volume, …).
    Cached `ttl_days`; schema-tolerant pagination via limit=300 (their bound;
    FOMO serves ≤200 names regardless)."""
    if cache_path is None:
        raise ValueError("cache_path required")
    cache = _load(cache_path)
    if not force and _fresh(cache, ttl_days * 86400.0) and cache.get("followers"):
        return cache["followers"]
    status, _, body = _get(f"/v2/users/{handle}/following?limit=300")
    if status != 200 or body is None:
        # transient (503 fleet-busy) → keep last known list
        return cache.get("followers", [])
    rows = _find_list(body, "handle")
    if not rows:
        return cache.get("followers", [])
    out = []
    for r in rows:
        out.append({
            "handle": r.get("handle"),
            "display_name": r.get("displayName"),
            "followers": r.get("followers"),
            "trades": r.get("trades"),
            "volume_usd": r.get("volumeUsd"),
            "pnl24h": r.get("pnl24h"),
            "verified": r.get("verified"),
            "private": r.get("private"),
            "account_age_days": r.get("accountAgeDays"),
        })
    _save(cache_path, {"fetched_at": _now(), "handle": handle,
                       "complete": body.get("complete"),
                       "count": len(out), "followers": out})
    return out


def rank_follows(follows: list[dict], top_k: int) -> list[str]:
    """Top-K handles worth position-pulls: currently profitable first, then
    lifetime volume (engagement). Skips private/restricted profiles."""

    def key(f: dict):
        pnl = f.get("pnl24h")
        pnl = float(pnl) if isinstance(pnl, (int, float)) else -1e9
        vol = f.get("volume_usd")
        vol = float(vol) if isinstance(vol, (int, float)) else 0.0
        return (pnl, vol)

    active = [f for f in follows if f.get("handle") and not f.get("private")]
    active.sort(key=key, reverse=True)
    return [f["handle"] for f in active[:top_k]]


# --------------------------------------------------------------- positions --

def fetch_positions(handles: list[str], ttl_hours: float = 24.0,
                     cache_path: pathlib.Path | None = None,
                     force: bool = False) -> dict[str, list[dict]]:
    """{handle: [position rows]} for the trusted circle — their OPEN coins
    and their 25 most recent closed trades (= what they are trading)."""
    if cache_path is None:
        raise ValueError("cache_path required")
    cache = _load(cache_path)
    if (not force and _fresh(cache, ttl_hours * 3600.0)
            and cache.get("wanted") == handles):
        return cache.get("by_trader", {})

    by_trader: dict[str, list[dict]] = {}
    ok_count = 0
    for h in handles:
        prev = (cache.get("by_trader") or {}).get(h)
        status, _, body = _get(f"/v2/users/{h}/positions?limit=30")
        if status != 200 or body is None:
            by_trader[h] = prev or []  # transient → last known
            continue
        ok_count += 1
        rows = _find_list(body, "token")
        norm = []
        for r in rows:
            tok = r.get("token") or {}
            amount = r.get("amount")
            price = r.get("priceUsd")
            value = None
            try:
                if amount is not None and price is not None:
                    value = float(amount) * float(price)
            except (TypeError, ValueError):
                value = None
            if value is None:
                value = r.get("costBasisUsd")
            norm.append({
                "token": tok.get("address") or tok.get("mint"),
                "symbol": tok.get("symbol"),
                "status": r.get("status"),
                "entry": r.get("avgEntryPrice"),
                "exit": r.get("avgExitPrice"),
                "value_usd": value,
                "unrealized_pnl_usd": r.get("unrealizedPnlUsd"),
                "realized_pnl_usd": r.get("realizedPnlUsd"),
                "cost_usd": r.get("costBasisUsd"),
                "price_usd": r.get("priceUsd"),
                "created_at": r.get("createdAt"),
                "closed_at": r.get("closedAt"),
            })
        by_trader[h] = norm
        time.sleep(0.4)  # free tier: 20 req/min per key

    if ok_count == 0 and handles:
        # every upstream call failed — keep the previous cache intact (its
        # freshness must not be extended by an all-failure run)
        return cache.get("by_trader", {})
    _save(cache_path, {"fetched_at": _now(), "wanted": handles,
                       "by_trader": by_trader})
    return by_trader


# ------------------------------------------------------- platform trending --

def fetch_trending_tokens(ttl_hours: float = 6.0,
                          cache_path: pathlib.Path | None = None,
                          force: bool = False) -> list[dict]:
    """FOMO's trending-tokens board — what FOMO users are ACTUALLY trading
    right now. ETag: an unchanged board answers 304 at 0 credits."""
    if cache_path is None:
        raise ValueError("cache_path required")
    cache = _load(cache_path)
    if not force and _fresh(cache, ttl_hours * 3600.0) and cache.get("tokens"):
        return cache["tokens"]
    status, hdrs, body = _get("/v2/leaderboard/tokens/trending?limit=25",
                              etag=cache.get("etag"))
    if status == 304:  # free — bump freshness so we don't re-hit for TTL
        cache["fetched_at"] = _now()
        _save(cache_path, cache)
        return cache.get("tokens", [])
    if status != 200 or body is None:
        return cache.get("tokens", [])
    # rows are {rank, token:{address,...}} — match on the nested key
    rows = _find_list(body, "token")
    if not rows and body.get("available") is False:
        return cache.get("tokens", [])
    tokens = []
    for r in rows:
        tok = r.get("token") or {}
        addr = tok.get("address") or r.get("address")
        if not addr:
            continue
        tokens.append({
            "rank": r.get("rank"),
            "mint": addr,
            "symbol": str(tok.get("symbol") or "?")[:20],
            "name": str(tok.get("name") or "")[:60],
            "network": _net_name(r.get("network")),
            "price_usd": r.get("priceUsd"),
            "change24h": r.get("change24h"),
            "market_cap_usd": r.get("marketCapUsd"),
            "holders": r.get("holders"),
        })
    _save(cache_path, {"fetched_at": _now(), "etag": hdrs.get("etag"),
                       "tokens": tokens})
    return tokens


# ------------------------------------------------------- scout integration --

def refresh_context(config_dir: pathlib.Path, data_dir: pathlib.Path,
                    agent_cfg: dict) -> dict:
    """TTL-gated refresh of ALL social sources, then the per-mint context
    the scout attaches to dossiers. Never raises: a dead social layer
    returns whatever cache exists (possibly empty)."""
    out: dict = {"enabled": False, "followed": {}, "trending_rank": {},
                 "follows_count": 0, "errors": []}
    fomo = agent_cfg.get("fomo") or {}
    if not fomo.get("enabled", True):
        return out
    copy_dir = data_dir / "copy"
    handle = fomo.get("handle") or ""
    follows: list[dict] = []
    if handle:
        try:
            follows = fetch_follows(
                handle,
                ttl_days=float(fomo.get("follows_ttl_days", 7)),
                cache_path=copy_dir / "follows.json")
        except Exception as e:  # noqa: BLE001
            out["errors"].append(f"follows: {str(e)[:80]}")
    out["follows_count"] = len(follows)
    out["followed_stats"] = follows  # the scout may show them on the feed
    if handle and not follows:
        out["errors"].append(
            "follows: no data yet (fomoapi live lookup busy — keeps retrying "
            "on its 7-day TTL; no credits burned on failures)")

    top_k = int(fomo.get("positions_top_k", 5))
    if follows and top_k > 0:
        try:
            wanted = rank_follows(follows, top_k)
            by_trader = fetch_positions(
                wanted,
                ttl_hours=float(fomo.get("positions_ttl_hours", 24)),
                cache_path=copy_dir / "follow_positions.json")
            for h, rows in by_trader.items():
                for r in rows:
                    mint = r.get("token")
                    if not mint:
                        continue
                    entry = {"handle": h, "status": r.get("status"),
                             "value_usd": r.get("value_usd"),
                             "entry": r.get("entry"),
                             "created_at": r.get("created_at"),
                             "closed_at": r.get("closed_at")}
                    out["followed"].setdefault(mint, []).append(entry)
        except Exception as e:  # noqa: BLE001
            out["errors"].append(f"positions: {str(e)[:80]}")

    try:
        tokens = fetch_trending_tokens(
            ttl_hours=float(fomo.get("trending_ttl_hours", 6)),
            cache_path=copy_dir / "fomo_trending.json")
        for t in tokens:
            if t.get("mint"):
                out["trending_rank"][t["mint"]] = t.get("rank")
        out["trending_tokens"] = tokens
    except Exception as e:  # noqa: BLE001
        out["errors"].append(f"trending: {str(e)[:80]}")

    out["enabled"] = True
    return out


def social_fields(mint: str, ctx: dict) -> dict:
    """The dossier fragment for one candidate."""
    followed = ctx.get("followed", {}).get(mint, [])
    open_h = [f["handle"] for f in followed if f.get("status") == "open"]
    closed_recent = [
        f["handle"] for f in followed
        if f.get("status") == "closed" and f.get("closed_at")
        and _within_hours(f.get("closed_at"), 24)
    ]
    return {
        "followed_open_by": open_h,
        "followed_exited_24h_by": closed_recent,
        "fomo_trending_rank": ctx.get("trending_rank", {}).get(mint),
    }


def _within_hours(iso_ts: str, hours: float) -> bool:
    try:
        t = dt.datetime.fromisoformat(str(iso_ts).replace("Z", "+00:00"))
        if t.tzinfo is None:
            t = t.replace(tzinfo=dt.timezone.utc)
        return (dt.datetime.now(dt.timezone.utc) - t).total_seconds() < hours * 3600
    except ValueError:
        return False
