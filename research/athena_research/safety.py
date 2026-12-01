"""Token safety checklist — pre-trade due-diligence, research-backed.

Adapters (all KEYLESS):
  * DexScreener  — liquidity, volume, age, market cap, socials presence
  * RugCheck     — mint/freeze authority, risk score, holder concentration
                   (rate-limited: 1 req/s)
  * pump.fun     — graduation (`complete`), only for pump-origin tokens

Rules live in config/memecoin_rules.yaml (owner-owned). Statuses:
  pass | fail | skip (data absent — never treated as pass; a CRITICAL rule
  that can't be verified = no trade, mirroring the research warning to
  distinguish absent from low).

evaluate_token() takes injectable fetchers so tests never hit the network.
"""
from __future__ import annotations

import datetime as dt
import os
import pathlib
import time

import requests
import yaml

DEXSCREENER = "https://api.dexscreener.com/latest/dex/tokens/{mint}"
RUGCHECK = "https://api.rugcheck.xyz/v1/tokens/{mint}/report"
PUMPFUN = "https://frontend-api-v3.pump.fun/coins-v2/{mint}"
UA = {"User-Agent": "Mozilla/5.0 (athena-research)", "Accept": "application/json"}

# Unverified critical rule = no trade (conservative by design).
CRITICAL = {
    "min_liquidity_usd",
    "max_24h_usd",
    "min_24h_usd",
    "max_vol_over_liq",
    "graduation",
    "require_mint_revoked",
    "require_freeze_revoked",
    "max_rugcheck_score",
    "max_top10_pct",
    "max_single_pct",
}


def load_rules(config_dir: pathlib.Path) -> dict:
    p = config_dir / "memecoin_rules.yaml"
    if not p.exists():
        return {"enabled": False}
    try:
        return yaml.safe_load(p.read_text()) or {"enabled": False}
    except Exception:
        return {"enabled": False}


def _get_json(url: str, timeout: int = 20):
    r = requests.get(url, headers=UA, timeout=timeout)
    if r.status_code == 404:
        return None
    r.raise_for_status()
    return r.json()


def fetch_dexscreener(mint: str):
    d = _get_json(DEXSCREENER.format(mint=mint))
    pairs = (d or {}).get("pairs") or []
    if not pairs:
        return None
    return max(pairs, key=lambda p: ((p.get("liquidity") or {}).get("usd") or 0))


def fetch_rugcheck(mint: str):
    time.sleep(1.1)  # keyless tier: 1 req/s
    try:
        return _get_json(RUGCHECK.format(mint=mint))
    except Exception:
        # EVM mints / transient 4xx → None: critical rules become
        # UNVERIFIED, which fails the checklist (never a silent pass)
        return None


def fetch_pump(mint: str):
    try:
        return _get_json(PUMPFUN.format(mint=mint))
    except Exception:
        return None


DEFAULT_FETCHERS = {
    "dexscreener": fetch_dexscreener,
    "rugcheck": fetch_rugcheck,
    "pump": fetch_pump,
}


def evaluate_token(
    mint: str,
    rules: dict,
    fetchers: dict | None = None,
    now: dt.datetime | None = None,
) -> dict:
    if not rules.get("enabled", False):
        return {"verdict": "disabled", "results": [], "failures": []}
    f = fetchers or DEFAULT_FETCHERS
    now = now or dt.datetime.now(dt.timezone.utc)
    results: list[dict] = []

    def add(rule: str, source: str, ok: bool | None, value, need) -> None:
        status = "pass" if ok is True else ("fail" if ok is False else "skip")
        results.append(
            {"rule": rule, "source": source, "status": status,
             "value": value, "need": need}
        )

    # ---------------- DexScreener block ----------------
    dex = f["dexscreener"](mint) if "dexscreener" in f else None
    pool_addr = str(dex.get("pairAddress")) if dex and dex.get("pairAddress") else None
    if dex:
        liq = (dex.get("liquidity") or {}).get("usd")
        vol = (dex.get("volume") or {}).get("h24")
        mcap = dex.get("marketCap") or dex.get("fdv")
        created = dex.get("pairCreatedAt")
        socials = ((dex.get("info") or {}).get("socials")) or []

        age_cfg = rules.get("age", {})
        if created:
            try:
                created_at = dt.datetime.fromisoformat(str(created).replace("Z", "+00:00"))
                age_min = (now - created_at).total_seconds() / 60.0
                add("age_min", "dexscreener", age_min >= age_cfg.get("min_minutes", 0),
                    round(age_min), age_cfg.get("min_minutes"))
                add("age_max", "dexscreener", age_min <= age_cfg.get("max_hours", 48) * 60,
                    round(age_min), f"<={age_cfg.get('max_hours', 48)}h")
            except Exception:
                add("age_min", "dexscreener", None, None, age_cfg.get("min_minutes"))
        else:
            add("age_min", "dexscreener", None, None, age_cfg.get("min_minutes"))

        liq_cfg = rules.get("liquidity", {})
        if liq is None:
            add("min_liquidity_usd", "dexscreener", None, None, liq_cfg.get("min_usd"))
        else:
            add("min_liquidity_usd", "dexscreener",
                float(liq) >= float(liq_cfg.get("min_usd", 0)), liq, liq_cfg.get("min_usd"))
            if mcap:
                ratio = float(liq) / float(mcap)
                add("min_liq_over_mcap", "dexscreener",
                    ratio >= float(liq_cfg.get("min_liq_over_mcap", 0)),
                    round(ratio, 4), liq_cfg.get("min_liq_over_mcap"))
            else:
                add("min_liq_over_mcap", "dexscreener", None, None,
                    liq_cfg.get("min_liq_over_mcap"))

        vol_cfg = rules.get("volume", {})
        if vol is None:
            add("min_24h_usd", "dexscreener", None, None, vol_cfg.get("min_24h_usd"))
            add("max_24h_usd", "dexscreener", None, None, vol_cfg.get("max_24h_usd"))
            add("max_vol_over_liq", "dexscreener", None, None, vol_cfg.get("max_vol_over_liq"))
        else:
            add("min_24h_usd", "dexscreener",
                float(vol) >= float(vol_cfg.get("min_24h_usd", 0)), vol, vol_cfg.get("min_24h_usd"))
            add("max_24h_usd", "dexscreener",
                float(vol) <= float(vol_cfg.get("max_24h_usd", 1e18)), vol, vol_cfg.get("max_24h_usd"))
            if liq:
                vlr = float(vol) / float(liq)
                add("max_vol_over_liq", "dexscreener",
                    vlr <= float(vol_cfg.get("max_vol_over_liq", 1e9)),
                    round(vlr, 2), f"<={vol_cfg.get('max_vol_over_liq')}")
            else:
                add("max_vol_over_liq", "dexscreener", None, None, vol_cfg.get("max_vol_over_liq"))

        if rules.get("social", {}).get("require_any", False):
            add("social_presence", "dexscreener", len(socials) > 0, len(socials), ">=1")
    else:
        for r in ("min_liquidity_usd", "min_24h_usd", "max_24h_usd", "max_vol_over_liq"):
            add(r, "dexscreener", None, None, rules.get("volume" if "volume" in r else "liquidity", {}).get("min_usd" if "liquidity" in r else "min_24h_usd"))
        add("social_presence", "dexscreener", None, None, ">=1")

    # ---------------- graduation (pump.fun) ----------------
    grad_mode = rules.get("graduation", {}).get("mode", "if_pump")
    if grad_mode != "off":
        pump = f["pump"](mint) if "pump" in f else None
        if pump is None:
            if grad_mode == "if_pump":
                # not a pump-origin token → rule not applicable (status "na"
                # is NEITHER pass nor a critical-unverified fail)
                results.append({"rule": "graduation", "source": "pumpfun",
                                "status": "na", "value": "non-pump",
                                "need": grad_mode})
            else:  # require mode: must be a graduated pump token
                add("graduation", "pumpfun", False, "not-a-graduated-pump", grad_mode)
        else:
            complete = bool(pump.get("complete"))
            add("graduation", "pumpfun", complete, complete, True)

    # ---------------- RugCheck block ----------------
    rc = f["rugcheck"](mint) if "rugcheck" in f else None
    mech = rules.get("mechanics", {})
    hold = rules.get("holders", {})
    if rc:
        if mech.get("require_mint_revoked", True):
            auth = rc.get("mintAuthority")
            add("require_mint_revoked", "rugcheck", not auth, auth, "null")
        if mech.get("require_freeze_revoked", True):
            auth = rc.get("freezeAuthority")
            add("require_freeze_revoked", "rugcheck", not auth, auth, "null")
        score = rc.get("score")
        if score is None:
            add("max_rugcheck_score", "rugcheck", None, None, mech.get("max_rugcheck_score"))
        else:
            add("max_rugcheck_score", "rugcheck",
                float(score) <= float(mech.get("max_rugcheck_score", 1000)),
                score, mech.get("max_rugcheck_score"))
        # Concentration computed from the raw topHolders list (the API has no
        # aggregate topHoldersPct), EXCLUDING the live pool (else every token
        # "veto"s on its own AMM pool). List covers top 20 — top10 is a
        # lower-bound sum when the pool eats slots.
        tops = rc.get("topHolders") or []
        usable = [
            h for h in tops
            if isinstance(h, dict) and str(h.get("address")) != pool_addr
        ]
        if usable:
            pcts = sorted((float(h.get("pct") or 0) for h in usable), reverse=True)
            if 0.0 < max(pcts) <= 1.0:  # fraction-form guard
                pcts = [p * 100.0 for p in pcts]
            top10 = sum(pcts[:10])
            single = pcts[0]
            add("max_top10_pct", "rugcheck",
                top10 <= float(hold.get("max_top10_pct", 30)),
                round(top10, 2), hold.get("max_top10_pct"))
            add("max_single_pct", "rugcheck",
                single <= float(hold.get("max_single_pct", 10)),
                round(single, 2), hold.get("max_single_pct"))
        else:
            add("max_top10_pct", "rugcheck", None, None, hold.get("max_top10_pct"))
            add("max_single_pct", "rugcheck", None, None, hold.get("max_single_pct"))
        count = rc.get("totalHolders") or rc.get("holders")
        if isinstance(count, (int, float)):
            add("min_holder_count", "rugcheck",
                int(count) >= int(hold.get("min_count", 0)), int(count),
                hold.get("min_count"))
        else:
            add("min_holder_count", "rugcheck", None, None, hold.get("min_count"))
    else:
        for r in ("require_mint_revoked", "require_freeze_revoked",
                  "max_rugcheck_score", "max_top10_pct", "max_single_pct"):
            add(r, "rugcheck", None, None, None)

    # ---------------- verdict ----------------
    failures = [r for r in results if r["status"] == "fail"]
    unverified_critical = [
        r for r in results if r["status"] == "skip" and r["rule"] in CRITICAL
    ]
    if failures or unverified_critical:
        verdict = "fail"
    else:
        verdict = "pass"
    return {
        "verdict": verdict,
        "results": results,
        "failures": [f"{r['rule']} ({r['value']} vs {r['need']})" for r in failures],
        "unverified_critical": [r["rule"] for r in unverified_critical],
        "n_checks": len(results),
        "n_pass": sum(1 for r in results if r["status"] == "pass"),
        "n_skip": sum(1 for r in results if r["status"] == "skip"),
    }
