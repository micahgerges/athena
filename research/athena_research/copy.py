"""Copy-signal data plane — memecoin equivalent (M-stage 1, keyless).

Sources (no keys, no wallets required):
  * FomoTop leaderboard (fomotop.money): trader quality stats for the
    fomo.family ecosystem — win rate, median peak, copy-ROI (with and
    without 60s-late entry), pick counts, truncated wallet.
  * FomoTop's own warning rides along: copy-ROI assumes exit rules; a
    straight mirror tests far worse — so these numbers are a TRUST PRIOR,
    never an execution instruction (DESIGN §11: leaders influence weights,
    they never bypass sizing).

Output: data/copy/traders.json — the scorecard store. On-chain-verified
per-trader scorecards (Helius wallet watcher) replace the heuristic trust
when a key lands; the schema stays.
"""
from __future__ import annotations

import datetime as dt
import json
import os
import pathlib
import re

import requests

LEADERBOARD = "https://fomotop.money/"
UA = {"User-Agent": "Mozilla/5.0 (athena-research)"}
PROFILE_RE = re.compile(r"fomo\.family/profile/([A-Za-z0-9_]+)\?")
TRUST_MIN_PICKS = 30.0  # picks needed for full trust credit


def _cells(row_html: str) -> list[str]:
    parts = re.findall(r"<td[^>]*>(.*?)</td>", row_html, flags=re.S)
    out = []
    for p in parts:
        text = re.sub(r"<[^>]+>", " ", p)
        text = text.replace("&#x27;", "'").replace("&amp;", "&")
        out.append(re.sub(r"\s+", " ", text).strip())
    return out


def _num(s: str) -> float | None:
    m = re.search(r"(-?\d+(?:\.\d+)?)", s.replace(",", ""))
    if not m:
        return None
    try:
        return float(m.group(1))
    except ValueError:
        return None


def trust_score(win_rate: float | None, picks_total: int) -> float:
    """Heuristic PRIOR in [0,1]: quality × sample sufficiency.
    Replaced later by on-chain-verified scorecards (DESIGN §11)."""
    if win_rate is None:
        return 0.0
    return round((win_rate / 100.0) * min(1.0, picks_total / TRUST_MIN_PICKS), 4)


def fetch_traders() -> list[dict]:
    resp = requests.get(LEADERBOARD, headers=UA, timeout=30)
    resp.raise_for_status()
    html = resp.text
    traders: list[dict] = []
    for row in re.split(r"<tr[^>]*>", html)[1:]:
        row = row.split("</tr>")[0]
        if "fomo.family/profile/" not in row:
            continue
        handle_m = PROFILE_RE.search(row)
        if not handle_m:
            continue
        handle = handle_m.group(1)
        cells = _cells(row)
        if len(cells) < 9:
            continue
        # cells: rank | trader(+wallet) | win% | median peak | copy-roi-bot |
        #        copy-roi-60s-late | best pick | trend | picks "done/total"
        wallet_m = re.search(r"([1-9A-HJ-NP-Za-km-z]{4})…([1-9A-HJ-NP-Za-km-z]{4})", cells[1])
        picks_m = re.search(r"(\d+)\s*/\s*(\d+)", cells[8])
        win = _num(cells[2])
        picks_total = int(picks_m.group(2)) if picks_m else 0
        picks_done = int(picks_m.group(1)) if picks_m else 0
        entry = {
            "handle": handle,
            "rank": int(_num(cells[0]) or 0),
            "win_rate": win,
            "median_peak_pct": _num(cells[3]),
            "copy_roi_bot_pct": _num(cells[4]),
            "copy_roi_60s_late_pct": _num(cells[5]),
            "best_pick": cells[6][:60],
            "picks_done": picks_done,
            "picks_total": picks_total,
            "wallet_trunc": f"{wallet_m.group(1)}…{wallet_m.group(2)}" if wallet_m else None,
            "trust": trust_score(win, picks_total),
        }
        traders.append(entry)
    # de-dup by handle (page may render multiple views)
    seen: set[str] = set()
    deduped = []
    for t in traders:
        if t["handle"] not in seen:
            seen.add(t["handle"])
            deduped.append(t)
    deduped.sort(key=lambda t: -t["trust"])
    return deduped


def save(traders: list[dict], data_dir: pathlib.Path) -> pathlib.Path:
    out = data_dir / "copy"
    out.mkdir(parents=True, exist_ok=True)
    path = out / "traders.json"
    path.write_text(
        json.dumps(
            {
                "fetched_at": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
                "source": LEADERBOARD,
                "note": "trust = heuristic prior (win rate x pick sufficiency); "
                        "not an execution instruction — straight mirrors test far worse",
                "traders": traders,
            },
            indent=2,
        )
    )
    return path


def run(show: int) -> int:
    data_dir = pathlib.Path(os.environ.get("DATA_DIR", "/app/data"))
    traders = fetch_traders()
    if not traders:
        print("copy: no traders parsed — page structure may have changed")
        return 1
    path = save(traders, data_dir)
    print(f"copy: {len(traders)} traders → {path}")
    print(f"{'handle':22s} {'win%':>6s} {'picks':>8s} {'trust':>6s} {'roi-bot%':>9s}")
    for t in traders[:show]:
        wr = f"{t['win_rate']:.0f}" if t["win_rate"] is not None else "?"
        print(
            f"{t['handle']:22s} {wr:>6s} "
            f"{t['picks_done']:>4d}/{t['picks_total']:<3d} {t['trust']:>6.3f} "
            f"{t['copy_roi_bot_pct'] if t['copy_roi_bot_pct'] is not None else '?':>9}"
        )
    # always surface the owner's handle if present
    for t in traders:
        if t["handle"].lower() == "princeofegypt":
            print(f"\nOWNER HANDLE FOUND: {t}")
    return 0


# ---------------------------------------------------------------- mirror
#
# Replay simulator for copy signals (memecoin equivalent, M-stage 1).
#
# Signal schema — data/copy/signals.jsonl, one JSON per line:
#   {"id": "...", "token_mint": "<solana mint>", "chain": "solana",
#    "side": "buy"|"sell", "ts_unix": 1796000000, "size_usd": 50.0,
#    "trader": "handle", "source": "fomo|manual|..."}
#
# v1 is an OFFLINE REPLAY: it never touches a wallet or a venue. It honors
# the SYSTEM kill switch and pause flag (read-only) so a stopped Athena
# cannot produce fresh mirror trades. Live copy execution (later stage)
# must additionally pass the daemon's risk gate — that is the plan of
# record in DESIGN §11.
#
# Fill model: signal at T → entry at the OPEN of the next bar (no lookup
# ahead), plus fee + slippage per side. Timeframe by signal age: signals
# < 12h old replay on 1-MINUTE bars (the researched edge lives in the
# first ~60 seconds — fomotop.money/guide), older signals fall back to
# hourly. Exit model = the guide's documented "full-clip" variant:
# 100% take-profit at +30% with a -20% stop, time cap 60 minutes —
# explicitly the consistency setup, not the moonbag/trailer (sub-minute
# floor tightening is not representable on bar data).
#
# HONEST LIMIT: this engine tests strategies at bar granularity. It cannot
# reproduce the ~1s copy-fill edge; that needs tick data + fast execution
# (later stage, with the transfer-pattern wallet watcher).

GECKO = "https://api.geckoterminal.com/api/v2"
MEME_FEE_BPS = 50.0
MEME_SLIP_BPS = 200.0
FAST_SIGNAL_AGE_S = 12 * 3600
DEFAULT_TP = 0.30
DEFAULT_SL = 0.20
DEFAULT_MAX_HOLD_MIN = 60


def system_halted(data_dir: pathlib.Path) -> str | None:
    """Shared halt flags — read-only. Returns reason or None."""
    if (data_dir / "KILL").exists():
        return "kill switch tripped"
    try:
        st = json.loads((data_dir / "state.json").read_text())
        if st.get("paused"):
            return "system paused"
    except Exception:
        pass
    return None


def _get(url: str) -> dict:
    import time

    resp = requests.get(url, headers={"User-Agent": "Mozilla/5.0", "Accept": "application/json"}, timeout=30)
    resp.raise_for_status()
    time.sleep(1.2)  # gecko free tier: stay well under 30 req/min
    return resp.json()


def resolve_pool(mint: str) -> str | None:
    d = _get(f"{GECKO}/networks/solana/tokens/{mint}/pools?limit=1")
    data = d.get("data") or []
    if not data:
        return None
    return data[0]["id"].split("_")[-1]


def fetch_ohlcv(pool: str, since_unix: int, tf: str = "hour") -> list[list]:
    """tf: 'hour' | 'minute' (aggregate=1)."""
    agg = ""
    after = since_unix - 7200 if tf == "hour" else since_unix - 120
    try:
        d = _get(
            f"{GECKO}/networks/solana/pools/{pool}/ohlcv/{tf}"
            f"?limit=200&after={after}{agg}"
        )
        pts = d["data"]["attributes"]["ohlcv_list"]
    except Exception:
        d = _get(f"{GECKO}/networks/solana/pools/{pool}/ohlcv/{tf}?limit=200")
        pts = d["data"]["attributes"]["ohlcv_list"]
    return sorted(pts, key=lambda p: p[0])


def simulate_signal(
    sig: dict,
    ohlcv: list[list],
    tp_pct: float,
    sl_pct: float,
    max_hold_bars: int,
    fee_bps: float,
    slip_bps: float,
    tf: str,
) -> dict | None:
    """Replay one buy signal. Returns trade dict or None (can't fill)."""
    t = sig["ts_unix"]
    # entry: first bar OPEN strictly after the signal bar (no lookahead)
    after = [p for p in ohlcv if p[0] > t]
    if not after:
        return None
    entry_bar = after[0]
    entry_px = entry_bar[1] * (1 + (fee_bps + slip_bps) / 10_000.0)
    tp = entry_px * (1 + tp_pct)
    sl = entry_px * (1 - sl_pct)
    held = 0
    exit_px = None
    exit_reason = None
    # Exit checks start AT the entry bar: we enter at its OPEN, so its own
    # high/low are live after that point (standard backtest semantics —
    # same-bar stop-outs must count; SL checked before TP on any bar).
    for p in after:
        held += 1
        if p[3] <= sl:
            exit_px, exit_reason = sl, "sl"
            break
        if p[2] >= tp:
            exit_px, exit_reason = tp, "tp"
            break
        if held >= max_hold_bars:
            exit_px, exit_reason = p[4], "time"
            break
    if exit_px is None:
        # ran out of bars (data edge) → mark-to-last for the report
        exit_px, exit_reason = after[-1][4], "data-edge"
    net_frac = (exit_px - entry_px) / entry_px
    size = float(sig.get("size_usd") or 50.0)
    return {
        "id": sig.get("id", "?"),
        "trader": sig.get("trader", "?"),
        "token": sig.get("token_mint", "?")[:12],
        "signal_ts": t,
        "tf": tf,
        "entry_bar": entry_bar[0],
        "entry_px": entry_px,
        "exit_px": exit_px,
        "exit_reason": exit_reason,
        "hold_bars": held,
        "hold_min": held * (1 if tf == "minute" else 60),
        "net_pct": round(net_frac * 100, 4),
        "net_usd": round(net_frac * size, 4),
        "size_usd": size,
        "demo": bool(sig.get("demo")),
    }


def load_signals(data_dir: pathlib.Path) -> list[dict]:
    path = data_dir / "copy" / "signals.jsonl"
    if not path.exists():
        return []
    out = []
    for line in path.read_text().splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            try:
                out.append(json.loads(line))
            except Exception:
                continue
    return out


def demo_signals() -> list[dict]:
    """Clearly-labeled synthetic signals on a REAL pool (pipeline proof,
    never counted as evidence — ledger params carry demo=true)."""
    now = int(dt.datetime.now(dt.timezone.utc).timestamp())
    return [
        {"id": "demo-1", "token_mint": "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm",
         "chain": "solana", "side": "buy", "ts_unix": now - 24 * 3600,
         "size_usd": 50.0, "trader": "DEMO", "source": "demo", "demo": True},
        {"id": "demo-2", "token_mint": "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm",
         "chain": "solana", "side": "buy", "ts_unix": now - 6 * 3600,
         "size_usd": 50.0, "trader": "DEMO", "source": "demo", "demo": True},
    ]


def run_mirror(demo: bool, tp: float, sl: float, max_hold: int, no_safety: bool = False) -> int:
    data_dir = pathlib.Path(os.environ.get("DATA_DIR", "/app/data"))
    config_dir = pathlib.Path(os.environ.get("CONFIG_DIR", "/app/config"))
    halted = system_halted(data_dir)
    if halted:
        print(f"copy-mirror: HALTED ({halted}) — honoring the system flag")
        return 2
    signals = demo_signals() if demo else load_signals(data_dir)
    if not signals:
        print("copy-mirror: no signals — add data/copy/signals.jsonl rows or use --demo")
        return 1

    from . import safety as safety_mod

    rules = {"enabled": False} if no_safety else safety_mod.load_rules(config_dir)
    safety_active = bool(rules.get("enabled", False))
    safety_rows: list[tuple] = []
    safety_passed = 0
    safety_vetoed = 0

    trades = []
    errors = 0
    for sig in signals:
        if sig.get("side", "buy") != "buy":
            # v1 mirrors ENTRIES only — sells are recorded by the poller but
            # the replay engine has no short/exit side yet
            continue
        mint = sig.get("token_mint", "")
        if safety_active:
            try:
                rep = safety_mod.evaluate_token(mint, rules)
            except Exception as e:
                # a failed CHECK is a failed verification — never a pass
                rep = {"verdict": "fail", "results": [], "failures": [f"adapter error: {e}"],
                       "unverified_critical": [], "n_checks": 0, "n_pass": 0, "n_skip": 0}
            safety_rows.append((sig.get("id", "?"), mint[:14], rep))
            if rep["verdict"] != "pass":
                reasons = rep.get("failures", []) + [
                    f"unverified:{r}" for r in rep.get("unverified_critical", [])
                ]
                print(f"  {sig.get('id')}: SAFETY VETO — {'; '.join(reasons) or 'fail'}")
                safety_vetoed += 1
                continue
            safety_passed += 1
            print(
                f"  {sig.get('id')}: safety pass "
                f"({rep['n_pass']}/{rep['n_checks']} checks, {rep['n_skip']} skipped)"
            )
        try:
            pool = resolve_pool(mint)
            if not pool:
                print(f"  {sig.get('id')}: no pool for token — skipped")
                errors += 1
                continue
            # timeframe by signal age: recent → minute (the researched edge
            # lives in the first minutes), old → hour
            age = int(dt.datetime.now(dt.timezone.utc).timestamp()) - sig["ts_unix"]
            tf = "minute" if age < FAST_SIGNAL_AGE_S else "hour"
            tf_min = 1 if tf == "minute" else 60
            max_bars = max(1, round(max_hold / tf_min))
            ohlcv = fetch_ohlcv(pool, sig["ts_unix"], tf=tf)
            tr = simulate_signal(sig, ohlcv, tp, sl, max_bars,
                                 MEME_FEE_BPS, MEME_SLIP_BPS, tf)
            if tr is None:
                print(f"  {sig.get('id')}: no fill bars — skipped")
                errors += 1
                continue
            trades.append(tr)
            print(f"  {sig['id']}: {tr['exit_reason']:>9} tf={tr['tf']:>6} "
                  f"hold={tr['hold_min']:>4}m net={tr['net_pct']:+.2f}% "
                  f"(${tr['net_usd']:+.2f})")
        except Exception as e:
            errors += 1
            print(f"  {sig.get('id')}: ERROR {type(e).__name__}: {str(e)[:100]}")

    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "copy"
    out_dir.mkdir(parents=True, exist_ok=True)
    report = out_dir / f"mirror-{ts}.md"
    lines = [
        f"# Copy-mirror replay — {ts}",
        "",
        f"signals: {len(signals)} · trades: {len(trades)} · errors/skips: {errors} · "
        f"demo={demo}",
        f"safety: {'ACTIVE' if safety_active else 'bypassed'} · "
        f"passed {safety_passed} · vetoed {safety_vetoed}",
        f"costs: {MEME_FEE_BPS:.0f}bps fee + {MEME_SLIP_BPS:.0f}bps slip/side · "
        f"exit model = guide full-clip (tp=+{tp*100:.0f}% sl=-{sl*100:.0f}% "
        f"cap={max_hold}min) · tf by signal age (<12h → 1m, else 1h)",
        "limit: bar-granularity replay — cannot reproduce the ~1s copy-fill edge",
        "",
        "| id | trader | tf | entry→exit | hold | reason | net% | net$ |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for t in trades:
        lines.append(
            f"| {t['id']} | {t['trader']} | {t['tf']} | {t['entry_px']:.6g}→{t['exit_px']:.6g} "
            f"| {t['hold_min']}m | {t['exit_reason']} | {t['net_pct']:+.2f} | {t['net_usd']:+.2f} |"
        )
    if trades:
        wins = sum(1 for t in trades if t["net_pct"] > 0)
        net = sum(t["net_usd"] for t in trades)
        lines += ["", f"**win rate {wins}/{len(trades)} · net ${net:+.2f}**"]
    if safety_rows:
        lines += ["", "### safety detail (per signal)", ""]
        for sid, m, rep in safety_rows:
            detail = "; ".join(rep.get("failures", [])) or (
                f"unverified: {', '.join(rep.get('unverified_critical', []))}"
                if rep.get("unverified_critical")
                else f"{rep.get('n_pass', 0)}/{rep.get('n_checks', 0)} checks ok"
            )
            lines.append(f"- {sid} ({m}): **{rep['verdict'].upper()}** — {detail}")
    report.write_text("\n".join(lines) + "\n")
    print(f"copy-mirror report → {report}")

    # ledger: one row (research ledger counts trials incl. demos — honest N)
    from . import ledger as led

    conn = led.connect(data_dir / "ledger.db")
    led.add(
        "copy_mirror",
        {"copy_mirror": True, "demo": demo, "tp": tp, "sl": sl,
         "max_hold": max_hold, "fee_bps": MEME_FEE_BPS, "slip_bps": MEME_SLIP_BPS,
         "safety": safety_active, "safety_vetoed": safety_vetoed},
        (str(trades[0]["signal_ts"]) if trades else "none",
         str(trades[-1]["signal_ts"]) if trades else "none"),
        n=len(trades),
        metrics={
            "trades": len(trades),
            "net_usd": round(sum(t["net_usd"] for t in trades), 4),
            "win_rate": round(sum(1 for t in trades if t["net_pct"] > 0) / len(trades), 4)
            if trades else None,
            "errors": errors,
            "safety_passed": safety_passed,
            "safety_vetoed": safety_vetoed,
        },
        status="ok",
        conn=conn,
    )
    conn.close()
    return 0 if (trades or safety_vetoed) else 1
