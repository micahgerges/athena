"""The Scout → Research → Assess agent — the autonomous hunter.

Owner (2026-12-01): "the point is that it picks things to trade
autonomously … searching for coins to trade, researching them, assessing
whether or not to risk anything on a trade and how much."

One pass (`python -m athena_research scout`), scheduled by the daemon:
  1. SCOUT    — GeckoTerminal trending pools (keyless) → candidate mints
  2. RESEARCH — TokenSafety checklist per candidate (DexScreener + RugCheck + pump)
  3. ASSESS   — mimo scores SAFE dossiers → take|watch|reject + conviction
                + size multiplier (the "whether and how much" judgment)

Fences (DESIGN §7/§11):
  - only SAFE candidates reach the LLM — safety can never be bypassed
  - the LLM picks verdict / conviction / size_mult only; absolute size stays
    with the risk gate (its cap always wins)
  - everything is append-only journaled to data/copy/candidates.jsonl
  - "take" = graduated candidate for the execution phase. Auto paper entry
    of takes is the NEXT build (dynamic universe + Gecko bars); today the
    hunter finds and judges, the wallet follows.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import time

from . import reflect

DEFAULT_CFG = {
    "enabled": True,
    "networks": ["solana"],
    "max_scout": 10,        # tokens taken through safety per pass
    "max_assess": 3,        # LLM calls per pass (cost + rate control)
    "assess_cooldown_mins": 360,   # don't re-assess the same mint sooner
    "assess_posture": "selective",  # owner risk appetite: selective | balanced
    "safety_fail_cooldown_mins": 360,  # don't re-veto the same mint this long
    "trend_url": "https://api.geckoterminal.com/api/v2/networks/{net}/trending_pools?include=base_token,quote_token",
    # early side: brand-new pools — trending skews late (coins that already
    # ran); this is where "we only judge already-pumped coins" gets fixed.
    # Empty string disables the source.
    "new_pools_url": "https://api.geckoterminal.com/api/v2/networks/{net}/new_pools?include=base_token,quote_token",
}

INTRO = (
    "You are Athena's memecoin trade assessor. You receive a dossier for a "
    "Solana memecoin that ALREADY passed the mechanical safety checklist "
    "(liquidity, volume, age, holder concentration, mint/freeze authority, "
    "social presence). Decide whether Athena should take a paper position.\n\n"
)

# Owner risk-appetite knob (config/agent.yaml → assess_posture). The gate's
# absolute cap is untouched by ANY posture — posture only moves the bar for
# how often the judge says yes.
POSTURES = {
    "selective": (
        "Be skeptical: most trending coins are noise or already pumped. "
        "REJECT unless the dossier shows genuine edge (sustainable volume "
        "relative to liquidity, healthy buyer/seller distribution, sensible "
        "age and momentum structure, real social presence). WATCH when "
        "plausible but unproven. TAKE only when genuinely compelling."
    ),
    "balanced": (
        "Most coins that pass safety are tradable: the default for a CLEAN "
        "dossier is WATCH, not rejection. REJECT only on genuine red flags "
        "(wash-trade signs — volume inconsistent with trade counts; dead or "
        "decaying flow; a vertical run with no structure left; an old coin "
        "with no socials). TAKE when the structure is solid — healthy "
        "vol/liq and trader distribution, sensible age, momentum that is "
        "building or consolidating rather than collapsing. Social "
        "corroboration raises conviction but is NOT required for a take."
    ),
}

SHARED_TAIL = (
    "Social evidence in the dossier (the owner's own network): "
    "`followed_open_by` = traders he follows who HOLD this token right now "
    "= the strongest corroboration available; `followed_exited_24h_by` = "
    "they just SOLD it = a serious warning; `fomo_trending_rank` = position "
    "on FOMO's trending board (low rank = what the crowd trades now). "
    "Absence of social evidence is neutral, not negative.\n\n"
    "`data_gaps` lists metrics this dossier genuinely LACKS (board-sourced "
    "rows have no short-window volume, trade counts, or age) — missing data "
    "is NOT evidence of wash trading or dead markets; judge only what "
    "exists.\n\n"
    "size_mult (0.0-1.0) scales the position size the risk gate would grant "
    "— express conviction there; the gate's absolute cap always wins.\n\n"
    'Respond with JSON ONLY: {"verdict": "take|watch|reject", "conviction": '
    '0-100, "size_mult": 0.0-1.0, "reasons": ["...", "..."]} (2-4 short '
    "reason strings)."
)


def assess_system(posture: str = "selective") -> str:
    return INTRO + POSTURES.get(posture, POSTURES["selective"]) + SHARED_TAIL


# back-compat alias (read by tests/docs)
ASSESS_SYSTEM = assess_system("selective")


def load_cfg(config_dir: pathlib.Path) -> dict:
    p = config_dir / "agent.yaml"
    cfg = dict(DEFAULT_CFG)
    if p.exists():
        try:
            import yaml
            cfg.update(yaml.safe_load(p.read_text()) or {})
        except Exception as e:  # noqa: BLE001 — bad config must not kill the loop
            print(f"SCOUT agent.yaml unreadable ({e}) — defaults in effect")
    return cfg


def _f(x, default=0.0) -> float:
    try:
        return float(x)
    except (TypeError, ValueError):
        return default


def fetch_trending(network: str, url_tpl: str, timeout: int = 30) -> list[dict]:
    """GeckoTerminal trending pools → parsed rows (mint, symbol, metrics)."""
    import requests

    url = url_tpl.format(net=network)
    resp = requests.get(url, headers={"Accept": "application/json",
                                      "User-Agent": "athena-scout/0.2"},
                        timeout=timeout)
    resp.raise_for_status()
    doc = resp.json()
    included = {i.get("id"): i for i in doc.get("included", [])}
    rows: list[dict] = []
    seen_mints: set[str] = set()
    for pool in doc.get("data", []):
        a = pool.get("attributes", {}) or {}
        rel = ((pool.get("relationships") or {}).get("base_token")
               or {}).get("data") or {}
        token = included.get(rel.get("id"), {}).get("attributes", {}) or {}
        mint = token.get("address")
        if not mint or mint in seen_mints:
            continue
        seen_mints.add(mint)
        vol = a.get("volume_usd") or {}
        chg = a.get("price_change_percentage") or {}
        tx = (a.get("transactions") or {}).get("h24") or {}
        rows.append({
            "network": network,
            "mint": mint,
            "symbol": str(token.get("symbol") or "?")[:20],
            "name": str(token.get("name") or "")[:60],
            "pool": a.get("address"),
            "pool_created_at": a.get("pool_created_at"),
            "price_usd": _f(a.get("base_token_price_usd")),
            "liquidity_usd": _f(a.get("reserve_in_usd")),
            "fdv_usd": _f(a.get("fdv_usd")) or None,
            "market_cap_usd": _f(a.get("market_cap_usd")) or None,
            "vol24_usd": _f(vol.get("h24")),
            "vol6_usd": _f(vol.get("h6")),
            "vol1_usd": _f(vol.get("h1")),
            "chg_h24_pct": _f(chg.get("h24")),
            "chg_h1_pct": _f(chg.get("h1")),
            "buys24": int(_f(tx.get("buys"))),
            "sells24": int(_f(tx.get("sells"))),
            "traders24": int(_f(tx.get("unique_traders"))),
        })
    return rows


def _safety_summary(rep: dict) -> dict:
    """Compact safety facts for the dossier (the checklist rows that matter)."""
    interesting = {"graduation", "max_top10_pct", "max_single_pct",
                   "min_count", "mint_revoked", "freeze_revoked",
                   "max_rugcheck_score"}
    rows = {r["rule"]: {"status": r["status"], "value": r.get("value")}
            for r in rep.get("results", []) if r.get("rule") in interesting}
    socials = [r.get("value") for r in rep.get("results", [])
               if r.get("rule", "").startswith("social") and r.get("value")]
    return {"verdict": rep.get("verdict"), "failures": rep.get("failures", []),
            "unverified_critical": rep.get("unverified_critical", []),
            "checks": rows, "socials": socials[:5]}


def build_dossier(row: dict, safety_rep: dict, rules: dict) -> dict:
    # FOMO-board rows carry no liquidity/volume — the safety checklist just
    # fetched REAL numbers from DexScreener, so reuse them instead of
    # handing the assessor zeros.
    if not row.get("liquidity_usd") or not row.get("vol24_usd"):
        patch = {}
        for r in safety_rep.get("results", []):
            if not isinstance(r.get("value"), (int, float)):
                continue
            if r["rule"] == "min_liquidity_usd":
                patch["liquidity_usd"] = float(r["value"])
            elif r["rule"] == "min_24h_usd":
                patch["vol24_usd"] = float(r["value"])
        row = {**row, **patch}
    liq = row["liquidity_usd"] or 0.0
    age_h = None
    if row.get("pool_created_at"):
        try:
            created = dt.datetime.fromisoformat(
                str(row["pool_created_at"]).replace("Z", "+00:00"))
            age_h = round((dt.datetime.now(dt.timezone.utc)
                           - created).total_seconds() / 3600.0, 1)
        except ValueError:
            pass
    if age_h is None:
        # board rows have no creation timestamp — safety measured minutes
        for r in safety_rep.get("results", []):
            if r["rule"] == "age_min" and isinstance(r.get("value"), (int, float)):
                age_h = round(float(r["value"]) / 60.0, 1)
                break
    # board-only rows lack live activity data — say so EXPLICITLY so the
    # assessor never reads "our missing feed" as "the market is dead"
    gaps: list[str] = []
    if row.get("fomo_board_rank") is not None:
        if not row.get("buys24"):
            gaps.append("buys_sells_traders")
        if not row.get("vol1_usd"):
            gaps.append("short_window_volume")
        if not row.get("chg_h1_pct"):
            gaps.append("short_window_price_change")
        if age_h is None:
            gaps.append("age")
    return {
        "symbol": row["symbol"],
        "name": row["name"],
        "mint": row["mint"],
        "network": row["network"],
        "age_hours": age_h,
        "price_usd": row["price_usd"],
        "liquidity_usd": row["liquidity_usd"],
        "fdv_usd": row.get("fdv_usd"),
        "vol24_usd": row["vol24_usd"],
        "vol6_usd": row["vol6_usd"],
        "vol1_usd": row["vol1_usd"],
        "vol_over_liq": round(row["vol24_usd"] / liq, 2) if liq else None,
        "chg_h24_pct": row["chg_h24_pct"],
        "chg_h1_pct": row["chg_h1_pct"],
        "buys24": row["buys24"],
        "sells24": row["sells24"],
        "traders24": row["traders24"],
        "buy_sell_ratio": (round(row["buys24"] / row["sells24"], 2)
                           if row["sells24"] else None),
        "data_gaps": gaps or None,
        "safety": _safety_summary(safety_rep),
        "rules_in_effect": {k: rules.get(k) for k in
                            ("liquidity", "volume", "holders", "graduation")},
    }


def extract_json(text: str) -> dict:
    """First balanced {...} object in an LLM reply (fences tolerated)."""
    start = text.find("{")
    if start < 0:
        raise ValueError("no JSON object in reply")
    depth = 0
    in_str = False
    esc = False
    for i in range(start, len(text)):
        c = text[i]
        if in_str:
            if esc:
                esc = False
            elif c == "\\":
                esc = True
            elif c == '"':
                in_str = False
            continue
        if c == '"':
            in_str = True
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return json.loads(text[start:i + 1])
    raise ValueError("unbalanced JSON object")


def assess(dossier: dict, posture: str = "selective",
           temperature: float = 0.3) -> dict:
    """LLM judgment: {verdict, conviction, size_mult, reasons} — validated."""
    user = ("Dossier for this candidate:\n"
            + json.dumps(dossier, indent=2, default=str))
    reply = reflect.chat_completion(assess_system(posture), user, temperature)
    obj = extract_json(reply)
    verdict = str(obj.get("verdict", "")).lower()
    if verdict not in ("take", "watch", "reject"):
        raise ValueError(f"bad verdict {verdict!r}")
    return {
        "verdict": verdict,
        "conviction": max(0, min(100, int(_f(obj.get("conviction"), 0)))),
        "size_mult": max(0.0, min(1.0, _f(obj.get("size_mult"), 0.0))),
        "reasons": [str(r)[:200] for r in (obj.get("reasons") or [])][:5],
    }


def _read_candidate_state(cand_path: pathlib.Path) -> tuple[dict[str, dict], dict[str, float]]:
    """One pass over the append-only ledger →
    (mint → latest ASSESSED row, mint → latest safety-fail epoch).
    The first drives cooldowns + promotion priority; the second keeps the
    checklist from re-vetoing the same coin every 10 minutes."""
    latest: dict[str, dict] = {}
    fails: dict[str, float] = {}
    if not cand_path.exists():
        return latest, fails
    for line in cand_path.read_text().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        mint = row.get("mint") or ""
        if not mint:
            continue
        status = str(row.get("status") or "")
        ts = float(row.get("ts_unix") or 0)
        if status.startswith("assessed_"):
            if ts >= float((latest.get(mint) or {}).get("ts_unix") or 0):
                latest[mint] = row
        elif status == "safety_fail":
            if ts >= fails.get(mint, 0.0):
                fails[mint] = ts
    return latest, fails


def _tier(prev: dict | None) -> tuple[int, float]:
    """Assessment priority: 0 = watch promoting to take (most likely to
    turn into a trade), 1 = never judged, 2 = re-judging a past reject.
    Returns (tier, sort_key) — higher conviction sorts first in tier."""
    if prev is None:
        return 1, 0.0
    status = str(prev.get("status") or "")
    conviction = float((prev.get("assessment") or {}).get("conviction") or 0)
    if status.endswith("_watch"):
        return 0, -conviction  # highest conviction promotes first
    return 2, 0.0


def run_once(config_dir: pathlib.Path,
             data_dir: pathlib.Path) -> tuple[list[str], dict]:
    """One hunt pass. Returns (SCOUT events, stats). Never raises on
    per-candidate failures — one bad token must not end the hunt."""
    cfg = load_cfg(config_dir)
    if not cfg.get("enabled", True):
        return [], {"enabled": False}

    events: list[str] = []
    stats = {"trending": 0, "safe": 0, "vetoed": 0, "assessed": 0,
             "cooldown": 0, "fail_cooldown": 0, "takes": 0, "watches": 0,
             "rejects": 0, "shadow_n": 0, "shadow_agree": 0, "ens_take": 0}

    from . import safety, social

    rules = safety.load_rules(config_dir)
    cand_path = data_dir / "copy" / "candidates.jsonl"
    cand_path.parent.mkdir(parents=True, exist_ok=True)
    latest, recent_fails = _read_candidate_state(cand_path)
    cooldown_s = float(cfg.get("assess_cooldown_mins", 360)) * 60.0
    fail_cooldown_s = float(cfg.get("safety_fail_cooldown_mins", 360)) * 60.0
    posture = str(cfg.get("assess_posture", "selective"))
    now = time.time()

    # ---- social layer (TTL-cached; his follows + FOMO trending board) ----
    sctx = social.refresh_context(config_dir, data_dir, cfg)
    for err in sctx.get("errors", []):
        events.append(f"SCOUT social degraded: {err}")

    candidates: list[dict] = []
    nets = {n.lower() for n in cfg.get("networks", ["solana"])}
    # FOMO board FIRST — "what others are trading" is the owner's explicit
    # ask; their rank is the crowd order. Gecko fills the rest.
    for t in sctx.get("trending_tokens", []):
        if not t.get("mint"):
            continue
        t_net = social._net_name(t.get("network"))
        if t_net not in nets:
            continue  # board spans chains; we trade what we can price
        candidates.append({
            "network": t_net,
            "mint": t["mint"], "symbol": t["symbol"], "name": t["name"],
            "pool": None, "pool_created_at": None,
            "price_usd": _f(t.get("price_usd")),
            "liquidity_usd": 0.0, "fdv_usd": None,
            "market_cap_usd": _f(t.get("market_cap_usd")) or None,
            "vol24_usd": 0.0, "vol6_usd": 0.0, "vol1_usd": 0.0,
            "chg_h24_pct": _f(t.get("change24h")),
            "chg_h1_pct": 0.0, "buys24": 0, "sells24": 0, "traders24": 0,
            "fomo_board_rank": t.get("rank"),
        })
    seen = {c["mint"] for c in candidates}

    def add_gecko_rows(rows: list[dict]) -> None:
        for row in rows:
            if row["mint"] not in seen:
                seen.add(row["mint"])
                candidates.append(row)
            else:
                # board row queued — merge Gecko's live activity metrics
                # so the assessor never reads zeros as "wash trading"
                for c in candidates:
                    if c["mint"] != row["mint"]:
                        continue
                    for k in ("pool", "pool_created_at", "liquidity_usd",
                              "vol24_usd", "vol6_usd", "vol1_usd",
                              "chg_h24_pct", "chg_h1_pct", "buys24",
                              "sells24", "traders24", "price_usd"):
                        if not c.get(k) and row.get(k):
                            c[k] = row[k]
                    break

    for net in cfg.get("networks", ["solana"]):
        try:
            add_gecko_rows(fetch_trending(net, cfg["trend_url"]))
        except Exception as e:  # noqa: BLE001
            events.append(f"SCOUT {net} trending fetch failed: {str(e)[:120]}")
    # early side: brand-new pools — trending only shows coins that ALREADY
    # ran (the judge kept rejecting exactly that); fresh listings arrive here
    if cfg.get("new_pools_url"):
        for net in cfg.get("networks", ["solana"]):
            try:
                add_gecko_rows(fetch_trending(net, cfg["new_pools_url"]))
            except Exception as e:  # noqa: BLE001
                events.append(f"SCOUT {net} new-pools fetch failed: {str(e)[:120]}")
    stats["trending"] = len(candidates)
    if not candidates:
        events.append("SCOUT no trending candidates (network?) — nothing to hunt")
        return events, stats

    def write_row(row: dict, dossier: dict | None, assessment: dict | None,
                  status: str, shadow: dict | None = None,
                  ensemble: dict | None = None) -> None:
        with cand_path.open("a") as f:
            f.write(json.dumps({
                "ts": dt.datetime.now(dt.timezone.utc).isoformat(
                    timespec="seconds"),
                "ts_unix": int(now),
                "status": status,
                **row,
                "dossier": dossier,
                "assessment": assessment,
                "shadow_assessment": shadow,
                "ensemble_verdict": ensemble,
            }, default=str) + "\n")

    # fail-cooldown first: don't re-vet the same coin every pass (faster
    # runs AND the scout slots go to FRESH candidates)
    eval_list: list[dict] = []
    for c in candidates:
        if now - recent_fails.get(c["mint"], 0.0) < fail_cooldown_s:
            stats["fail_cooldown"] += 1
            continue
        eval_list.append(c)
        if len(eval_list) >= int(cfg.get("max_scout", 10)):
            break

    safe_dossiers: list[tuple[int, float, dict, dict]] = []
    for row in eval_list:
        try:
            rep = safety.evaluate_token(row["mint"], rules)
        except Exception as e:  # noqa: BLE001
            events.append(f"SCOUT {row['symbol']} safety error: {str(e)[:100]}")
            continue
        if rep.get("verdict") != "pass":
            stats["vetoed"] += 1
            write_row(row, _safety_summary(rep), None,
                      f"safety_{rep.get('verdict')}")
            continue
        stats["safe"] += 1
        dossier = build_dossier(row, rep, rules)
        dossier["social"] = social.social_fields(row["mint"], sctx)
        prev = latest.get(row["mint"])
        if prev is not None and now - float(prev.get("ts_unix") or 0) < cooldown_s:
            stats["cooldown"] += 1
            continue
        tier, key = _tier(prev)
        safe_dossiers.append((tier, key, row, dossier))

    # promotion (past WATCH) first, then never-judged, then re-judged
    # rejects — bounded by max_assess
    safe_dossiers.sort(key=lambda t: (t[0], t[1]))
    for _, _, row, dossier in safe_dossiers[:int(cfg.get("max_assess", 3))]:
        try:
            verdict = assess(dossier, posture=posture)
        except Exception as e:  # noqa: BLE001
            events.append(f"SCOUT {row['symbol']} assess failed: {str(e)[:120]}")
            write_row(row, dossier, None, "assess_error")
            continue
        # SHADOW: Laya votes in parallel on the same dossier — journaled
        # next to mimo's verdict, NEVER used for behavior (shadow mode).
        # ENSEMBLE: the registered combination policy (pure, free) runs
        # on both votes and is recorded as what WOULD decide when the
        # paired data earns the live flip.
        from . import decision_layer as dl
        shadow = dl.assess_shadow(dossier)
        ensemble = dl.combine(shadow, verdict)
        stats["shadow_n"] += 1
        if shadow.get("verdict") == verdict["verdict"]:
            stats["shadow_agree"] += 1
        if ensemble.get("verdict") == "take":
            stats["ens_take"] += 1
        stats["assessed"] += 1
        stats["takes" if verdict["verdict"] == "take"
              else "watches" if verdict["verdict"] == "watch"
              else "rejects"] += 1
        write_row(row, dossier, verdict,
                  f"assessed_{verdict['verdict']}",
                  shadow=shadow, ensemble=ensemble)
        shadow_note = (f" · shadow={shadow.get('verdict')}"
                       f"({shadow.get('conviction', '?')})"
                       if shadow.get("verdict") else " · shadow=err")
        events.append(
            f"SCOUT {row['symbol']} → {verdict['verdict'].upper()} "
            f"(conviction {verdict['conviction']}, size ×"
            f"{verdict['size_mult']:.2f}){shadow_note} · ens="
            f"{ensemble.get('verdict')} — "
            f"{'; '.join(verdict['reasons'][:2]) or 'no reasons given'}")

    shadow_bit = (f" · shadow agree {stats['shadow_agree']}/{stats['shadow_n']}"
                  f" · ens-take {stats.get('ens_take', 0)}"
                  if stats.get("shadow_n") else "")
    events.append(
        f"SCOUT pass: {stats['trending']} trending · {stats['safe']} safe · "
        f"{stats['vetoed']} safety-vetoed ({stats['fail_cooldown']} in "
        f"fail-cooldown) · {stats['assessed']} assessed "
        f"(take {stats['takes']} / watch {stats['watches']} / reject "
        f"{stats['rejects']}){shadow_bit} · posture {posture} · "
        f"{sctx.get('follows_count', 0)} follows · "
        f"{stats['cooldown']} in cooldown")
    return events, stats


def _acquire_lock(cand_dir: pathlib.Path, stale_s: float = 1000.0) -> pathlib.Path | None:
    """One hunt pass at a time — scheduled AND manual runs must not double
    -spend LLM calls (cold-start race 2026-12-01: daemon pass + manual pass
    both assessed the same mint). O_EXCL settles the create race; a lock
    older than the daemon's hard timeout is stale and taken over."""
    lock = cand_dir / ".scout.lock"
    try:
        if lock.exists():
            age = time.time() - lock.stat().st_mtime
            if age < stale_s:
                return None
            lock.unlink()
        fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        os.write(fd, str(int(time.time())).encode())
        os.close(fd)
        return lock
    except (FileExistsError, OSError):
        return None


def run(config_dir: pathlib.Path, data_dir: pathlib.Path) -> int:
    cand_dir = data_dir / "copy"
    cand_dir.mkdir(parents=True, exist_ok=True)
    lock = _acquire_lock(cand_dir)
    if lock is None:
        print("SCOUT pass skipped — another hunt is in flight (lock held)")
        return 0
    try:
        events, stats = run_once(config_dir, data_dir)
        for e in events:
            print(e, flush=True)
        if not stats.get("enabled", True):
            print("SCOUT disabled in config/agent.yaml")
        # exit-shadow votes: SAME process = the agent is already loaded
        # (one model load covers entry shadow + exit shadow)
        try:
            from . import shadow as shadow_mod
            for e in shadow_mod.run_pass(data_dir):
                print(e, flush=True)
        except Exception as e:  # noqa: BLE001 — shadow never kills the hunt
            print(f"SCOUT shadow: pass failed ({str(e)[:120]})", flush=True)
        return 0
    finally:
        try:
            lock.unlink()
        except OSError:
            pass
