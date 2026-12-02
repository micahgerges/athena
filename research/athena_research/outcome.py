"""Verdict outcomes — grade the JUDGE, not just the trades.

Owner (2026-12-01): the loop learns from its trades but not from its
rejections. This module follows every recent candidate (take / watch /
reject / safety-veto) forward from the price at assessment time and
reports what each verdict class did next — so the nightly reflection can
ask "was the judge right?" and threshold reviews use numbers, not vibes.

Price-then = the dossier's price_usd at assessment. Price-now =
DexScreener token endpoint (keyless, 300 rpm; only window candidates are
fetched, rate-polite). Snapshots append to data/copy/outcomes.jsonl —
latest per mint wins on read (ledger style, never rewritten).

CLI:
  python -m athena_research outcomes              # summary to stdout
  python -m athena_research outcomes --hours 72   # wider window
  python -m athena_research outcomes --report     # + data/bench/verdict-review-*.md
"""
from __future__ import annotations

import datetime as dt
import json
import pathlib
import time

DEX_TOKENS = "https://api.dexscreener.com/latest/dex/tokens/{mint}"
GROUPS = ("take", "watch", "reject", "safety", "error")


def _verdict_of(status: str) -> str:
    if status.startswith("assessed_"):
        return status.removeprefix("assessed_")
    if status == "safety_fail":
        return "safety"
    if status.startswith("assess"):
        return "error"
    return "other"


def load_candidates(path: pathlib.Path, hours: float) -> list[dict]:
    """Latest row per mint within the window (jsonl, tolerant parse)."""
    if not path.exists():
        return []
    cutoff = time.time() - hours * 3600.0
    latest: dict[str, dict] = {}
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        mint = row.get("mint")
        ts = row.get("ts_unix") or 0
        if not mint or ts < cutoff:
            continue
        if mint not in latest or ts > (latest[mint].get("ts_unix") or 0):
            latest[mint] = row
    return sorted(latest.values(), key=lambda r: -(r.get("ts_unix") or 0))


def fetch_price(mint: str, timeout: int = 20) -> float | None:
    """Current USD price from DexScreener's deepest pair (keyless)."""
    import requests
    try:
        r = requests.get(DEX_TOKENS.format(mint=mint),
                         headers={"User-Agent": "athena/0.2"}, timeout=timeout)
        if r.status_code != 200:
            return None
        pairs = (r.json() or {}).get("pairs") or []
        if not pairs:
            return None
        best = max(pairs, key=lambda p: ((p.get("liquidity") or {}).get("usd") or 0))
        return float(best.get("priceUsd") or 0.0) or None
    except (requests.RequestException, ValueError, TypeError):
        return None


def compute(rows: list[dict], price_fn) -> list[dict]:
    """Attach forward returns; a candidate without price-then or price-now
    is recorded with ret None (never guessed)."""
    out = []
    for row in rows:
        then = row.get("price_usd")
        try:
            then = float(then) if then else None
        except (TypeError, ValueError):
            then = None
        now_px = price_fn(row.get("mint", "")) if then and then > 0 else None
        ret = round((now_px / then - 1.0) * 100.0, 2) if now_px else None
        out.append({
            "mint": row.get("mint"),
            "symbol": row.get("symbol"),
            "verdict": _verdict_of(str(row.get("status", ""))),
            "ts_unix": row.get("ts_unix"),
            "price_then": then,
            "price_now": now_px,
            "ret_pct": ret,
            "size_mult": (row.get("assessment") or {}).get("size_mult"),
            "fomo_board_rank": row.get("fomo_board_rank"),
        })
    return out


def append_outcomes(path: pathlib.Path, records: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    stamp = int(time.time())
    with path.open("a") as f:
        for rec in records:
            f.write(json.dumps({**rec,
                                "computed_at": rec.get("computed_at") or stamp})
                    + "\n")


def summarize(records: list[dict]) -> dict:
    """Per-verdict-class forward returns (latest snapshot per mint)."""
    latest: dict[str, dict] = {}
    for r in records:
        m = r.get("mint")
        if m and (m not in latest or (r.get("computed_at") or 0)
                  >= (latest[m].get("computed_at") or 0)):
            latest[m] = r
    out: dict = {}
    for g in GROUPS:
        rows = [r for r in latest.values()
                if r.get("verdict") == g and r.get("ret_pct") is not None]
        if not rows:
            out[g] = {"n": 0}
            continue
        rets = sorted(r["ret_pct"] for r in rows)
        n = len(rets)
        out[g] = {
            "n": n,
            "mean": round(sum(rets) / n, 2),
            "median": round(rets[n // 2] if n % 2 else
                            (rets[n // 2 - 1] + rets[n // 2]) / 2, 2),
            "win_rate": round(sum(1 for x in rets if x > 0) / n * 100.0),
            "best": rets[-1],
            "worst": rets[0],
        }
    return out


def veto_breakdown(rows: list[dict]) -> list[tuple[str, int]]:
    """Which safety rules kill the most candidates (threshold review)."""
    counts: dict[str, int] = {}
    for row in rows:
        if row.get("status") != "safety_fail":
            continue
        fails = ((row.get("dossier") or {}).get("failures")) or []
        for rule in fails:
            key = str(rule)[:60]  # failure text can embed raw account dumps
            counts[key] = counts.get(key, 0) + 1
    return sorted(counts.items(), key=lambda kv: -kv[1])


def format_summary(summary: dict, n_candidates: int) -> str:
    parts = [f"{n_candidates} candidates in window"]
    for g in GROUPS:
        s = summary.get(g) or {}
        if not s.get("n"):
            parts.append(f"{g}: no priced")
            continue
        parts.append(
            f"{g}: n={s['n']} mean {s['mean']:+.1f}% · median {s['median']:+.1f}% "
            f"· win {s['win_rate']:.0f}% (best {s['best']:+.1f}% / worst {s['worst']:+.1f}%)")
    return " · ".join(parts)


def run(hours: float = 24.0, report: bool = False,
        price_fn=None, write: bool = True) -> int:
    data_dir = pathlib.Path("/app/data")
    rows = load_candidates(data_dir / "copy" / "candidates.jsonl", hours)
    pf = price_fn or fetch_price
    records = compute(rows, pf)
    stamp = int(time.time())
    for r in records:
        r["computed_at"] = stamp  # fresh snapshots must beat older priors
    if write and records:
        append_outcomes(data_dir / "copy" / "outcomes.jsonl", records)
    summary = summarize(
        records + _prior(data_dir / "copy" / "outcomes.jsonl"))
    print(format_summary(summary, len(rows)))

    vetoes = veto_breakdown(rows)
    if vetoes:
        print("safety vetoes by rule: " + " · ".join(
            f"{r} ×{c}" for r, c in vetoes[:6]))

    shadow_line = ""
    srecs = shadow_records(rows, pf)
    exit_votes = shadow_exit_votes(data_dir)
    if srecs or exit_votes:
        shadow_line = format_shadow(srecs, exit_votes)
        exit_recs = shadow_exit_outcomes(data_dir)
        if exit_recs:
            shadow_line += " · " + format_exit_outcomes(exit_recs)
        print(shadow_line)
        # register the head-to-head as a trial (roster + reflection see it)
        try:
            from . import ledger as _lg
            agree = sum(1 for r in srecs if r["agree"])
            conn = _lg.connect(_lg.data_dir() / "ledger.db")
            _lg.add(
                "laya_shadow",
                {"hours": hours},
                (str(int(time.time() - hours * 3600)), str(int(time.time()))),
                n=len(srecs),
                metrics={"pairs": len(srecs),
                         "agreement": (round(agree / len(srecs), 3)
                                       if srecs else None),
                         "exit_votes": exit_votes},
                status="ok", conn=conn)
            conn.close()
        except Exception:  # noqa: BLE001 — registration never fails the run
            pass

    if report:
        stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        path = data_dir / "bench" / f"verdict-review-{stamp}.md"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_report_md(hours, len(rows), summary, vetoes,
                                   records, shadow_line))
        print(f"report → {path}")
    return 0


def shadow_records(rows: list[dict], price_fn) -> list[dict]:
    """Rows where BOTH mimo and Laya judged: agreement + forward returns
    per side — the head-to-head the shadow mode exists to produce."""
    out = []
    for r in rows:
        ma = r.get("assessment") or {}
        sh = r.get("shadow_assessment") or {}
        if not ma.get("verdict") or not sh.get("verdict") or sh.get("error"):
            continue
        try:
            then = float(r.get("price_usd") or 0)
        except (TypeError, ValueError):
            then = 0.0
        now_px = price_fn(r.get("mint", "")) if then > 0 else None
        ret = round((now_px / then - 1.0) * 100.0, 2) if now_px else None
        out.append({
            "symbol": r.get("symbol"),
            "mimo": ma["verdict"],
            "laya": sh["verdict"],
            "agree": ma["verdict"] == sh["verdict"],
            "ret_pct": ret,
        })
    return out


def format_shadow(recs: list[dict], exit_votes: dict | None = None) -> str:
    if not recs:
        return "shadow head-to-head: no paired verdicts yet"
    n = len(recs)
    agree = sum(1 for r in recs if r["agree"])
    parts = [f"shadow head-to-head (mimo vs Laya): {agree}/{n} agreement "
             f"({agree / n:.0%})"]
    for side in ("mimo", "laya"):
        bits = []
        for v in ("take", "watch", "reject"):
            rets = [r["ret_pct"] for r in recs
                    if r[side] == v and r["ret_pct"] is not None]
            if rets:
                bits.append(f"{v} n={len(rets)} mean {sum(rets)/len(rets):+.1f}%")
        parts.append(f"{side}: " + (" · ".join(bits) if bits else "no priced"))
    if exit_votes:
        parts.append("shadow exits: " + " · ".join(
            f"{k} {v}" for k, v in sorted(exit_votes.items())))
    return " · ".join(parts)


def shadow_exit_votes(data_dir: pathlib.Path) -> dict:
    """Tally of Laya's journal-only exit votes (the exit side of the
    head-to-head; outcome joins come later, once votes accumulate)."""
    path = data_dir / "copy" / "shadow_exits.jsonl"
    votes: dict = {}
    if not path.exists():
        return votes
    for line in path.read_text().splitlines():
        try:
            r = json.loads(line)
        except json.JSONDecodeError:
            continue
        if r.get("error"):
            votes["error"] = votes.get("error", 0) + 1
        else:
            c = str(r.get("call", "?")).upper()
            votes[c] = votes.get(c, 0) + 1
    return votes


def _close(conn, pair: str) -> float | None:
    try:
        row = conn.execute(
            "SELECT close FROM bars WHERE pair=? AND interval=60 "
            "ORDER BY time DESC LIMIT 1", (pair,)).fetchone()
        return float(row[0]) if row else None
    except Exception:  # noqa: BLE001
        return None


def shadow_exit_outcomes(data_dir: pathlib.Path,
                         hours: float = 24.0) -> list[dict]:
    """What happened AFTER each advisory vote: forward return from the
    vote-time price (recorded) to the newest bar close. If EXIT votes
    precede falling prices, the voter was right — that is the grade."""
    import sqlite3

    path = data_dir / "copy" / "shadow_exits.jsonl"
    if not path.exists():
        return []
    cutoff = time.time() - hours * 3600
    try:
        conn = sqlite3.connect(
            f"file:{data_dir / 'bars.db'}?mode=ro", uri=True)
    except Exception:  # noqa: BLE001
        return []
    closes: dict = {}
    out: list[dict] = []
    for line in path.read_text().splitlines():
        try:
            r = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (r.get("ts_unix") or 0) < cutoff:
            continue
        if r.get("error") or r.get("ret_pct") is not None:
            continue
        vote_px = float(r.get("now_px") or 0)
        pair = r.get("pair") or ""
        if vote_px <= 0 or not pair:
            continue
        if pair not in closes:
            closes[pair] = _close(conn, pair)
        latest = closes[pair]
        if not latest:
            continue
        out.append({
            "cfg_id": r.get("cfg_id"),
            "call": str(r.get("call", "?")).lower(),
            "confidence": r.get("confidence"),
            "ret_pct": round((latest / vote_px - 1.0) * 100.0, 2),
        })
    conn.close()
    return out


def format_exit_outcomes(recs: list[dict]) -> str:
    def mean(xs: list) -> float:
        return sum(xs) / len(xs)

    ex = [r["ret_pct"] for r in recs if r["call"] == "exit"
          and r["ret_pct"] is not None]
    hd = [r["ret_pct"] for r in recs if r["call"] == "hold"
          and r["ret_pct"] is not None]
    bits = []
    if ex:
        bits.append(f"EXIT votes: price after {mean(ex):+.1f}% (n={len(ex)})")
    if hd:
        bits.append(f"HOLD votes: price after {mean(hd):+.1f}% (n={len(hd)})")
    if not bits:
        return "shadow exit outcomes: no priced votes yet"
    return "shadow exit outcomes → " + " · ".join(bits)


def _prior(path: pathlib.Path) -> list[dict]:
    """Earlier snapshots so the summary isn't limited to this run."""
    if not path.exists():
        return []
    out = []
    for line in path.read_text().splitlines():
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return out


def _report_md(hours: float, n: int, summary: dict,
               vetoes: list[tuple[str, int]], records: list[dict],
               shadow_line: str = "") -> str:
    lines = [
        f"# Verdict review ({dt.datetime.now(dt.timezone.utc).isoformat(timespec='seconds')})",
        "",
        f"Window: last {hours:g}h · {n} unique candidates · forward returns from",
        "the dossier price at assessment to the current DexScreener price.",
        "",
    ]
    if shadow_line:
        lines += [f"**{shadow_line}**", ""]
    lines += [
        "| verdict | n | mean | median | win% | best | worst |",
        "|---|---|---|---|---|---|---|",
    ]
    for g in GROUPS:
        s = summary.get(g) or {}
        if not s.get("n"):
            lines.append(f"| {g} | 0 | – | – | – | – | – |")
            continue
        lines.append(f"| {g} | {s['n']} | {s['mean']:+.1f}% | {s['median']:+.1f}% "
                     f"| {s['win_rate']:.0f}% | {s['best']:+.1f}% | {s['worst']:+.1f}% |")
    lines += ["", "## Safety vetoes (rule × count)", ""]
    lines += [f"- `{r}` × {c}" for r, c in vetoes[:12]] or ["- none"]
    lines += ["", "## Priced candidates", ""]
    for r in sorted((x for x in records if x.get("ret_pct") is not None),
                    key=lambda x: -(x.get("ts_unix") or 0))[:40]:
        lines.append(f"- {r['symbol']} ({r['verdict']}): {r['ret_pct']:+.1f}% "
                     f"since assessment")
    lines.append("")
    return "\n".join(lines)


def digest_section(data_dir: pathlib.Path, hours: float = 48.0) -> str:
    """Bounded section for the nightly reflection digest. Never raises —
    a dead feed just means the judge goes ungraded tonight."""
    try:
        rows = load_candidates(data_dir / "copy" / "candidates.jsonl", hours)
        if not rows:
            return ""
        records = compute(rows[:30], fetch_price)  # bounded fetches
        summary = summarize(records)
        lines = [f"\n## Verdict outcomes (last {hours:g}h, grade the judge)",
                 format_summary(summary, len(rows))]
        vetoes = veto_breakdown(rows)
        if vetoes:
            lines.append("safety vetoes: " + " · ".join(
                f"{r} ×{c}" for r, c in vetoes[:5]))
        return "\n".join(lines)
    except Exception:  # noqa: BLE001 — digest must never fail the reflection
        return ""
