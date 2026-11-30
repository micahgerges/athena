"""The variant sweep — M2's first hunt for something that survives costs.

Every (producer × hold × conviction-threshold) combination is a REGISTERED
trial: distinct params land in the ledger, N grows, and Deflated Sharpe gets
strictly harder to fool — multiplicity is charged, not hidden.

The threshold is ex-ante by construction: trade only when |signal| exceeds
k × trailing h-bar return volatility (rolling window over PAST bars only).
k = 0 disables the filter. Horizons use stride = h so labels never overlap.
"""
from __future__ import annotations

import datetime as dt

import pandas as pd

from . import backtest, baselines, data, ledger, producers, validation
from .bench import (
    CONTEXT,
    OOS_FRAC,
    START,
    metrics as signal_metrics,
    origin_positions,
)

DEFAULT_PRODUCERS = ["mom20", "rev5", "ewma094", "chronos_flip"]
DEFAULT_HORIZONS = [12, 24, 48]
DEFAULT_THRESHOLDS = [0.0, 0.5, 1.0]
SWEPT = set(DEFAULT_PRODUCERS) | {"chronos"}


def trailing_vol(close: pd.Series, h: int, window: int = 24) -> pd.Series:
    """Ex-ante vol of h-bar returns — uses only bars up to each point."""
    return close.pct_change(h).rolling(window, min_periods=8).std()


def apply_threshold(pred: pd.Series, vol: pd.Series, k: float) -> pd.Series:
    """Zero out forecasts weaker than k×trailing-vol (k=0 → keep all).
    NaN vol (warmup) masks the forecast out — conservative by default."""
    if k <= 0:
        return pred
    thr = k * vol.reindex(pred.index)
    return pred.where(pred.abs() >= thr.fillna(float("inf")), 0.0)


def run(
    pairs: list[str],
    data_dir,
    source: str = "binance",
    prods: list[str] | None = None,
    horizons: list[int] | None = None,
    thresholds: list[float] | None = None,
    log=print,
) -> int:
    prods = [p for p in (prods or DEFAULT_PRODUCERS) if p in SWEPT] or list(DEFAULT_PRODUCERS)
    horizons = horizons or DEFAULT_HORIZONS
    thresholds = thresholds if thresholds is not None else DEFAULT_THRESHOLDS

    conn = ledger.connect(data_dir / "ledger.db")
    rows: list[dict] = []
    failures = 0

    for pair in pairs:
        bars = data.load(data_dir, pair, 60, source=source)
        bars = bars.loc[bars.index >= pd.Timestamp(START, tz="UTC")]
        n = len(bars)
        close = bars["close"]

        for h in horizons:
            pos = origin_positions(n, h, h, OOS_FRAC)  # stride == h: no overlap
            if len(pos) < 20:
                log(f"  {pair} h={h}: only {len(pos)} origins — skipped")
                continue
            ppy = 365.0 * 24.0 / float(h)
            fwd = close.shift(-h) / close - 1.0
            realized = pd.Series(
                fwd.to_numpy()[[p for p in pos]],
                index=pd.Index([bars.index[p] for p in pos], name="ts"),
            )
            window = (str(realized.index[0]), str(realized.index[-1]))
            vol = trailing_vol(close, h)
            vol_at_origins = vol.reindex(realized.index)
            log(f"\n=== sweep {pair} h={h}: {len(pos)} origins {window[0]} → {window[1]}", flush=True)

            # forecasts ONCE per h; thresholds reuse them (chronos = one pass)
            preds: dict[str, pd.Series] = {}
            for name in prods:
                try:
                    if name in baselines.BASELINES:
                        preds[name] = baselines.BASELINES[name](bars, h)
                    elif name in ("chronos", "chronos_flip"):
                        p = producers.chronos_forecast(bars, h, pos, context=CONTEXT)
                        preds[name] = -p if name == "chronos_flip" else p
                except Exception as e:
                    failures += 1
                    msg = f"{type(e).__name__}: {e}"[:500]
                    ledger.add(name, {"sweep": True, "pair": pair, "h": h, "source": source},
                               window, status="failed", error=msg, conn=conn)
                    log(f"  {name} h={h} FAILED — {msg}", flush=True)

            for name, p_full in preds.items():
                p_o = p_full.reindex(realized.index)
                sm = signal_metrics(p_o, realized)
                for k in thresholds:
                    p_m = apply_threshold(p_o, vol_at_origins, k)
                    tm, rets = backtest.simulate(p_m, close, h, periods_per_year=ppy)
                    params = {
                        "sweep": True, "pair": pair, "h": h, "k": k, "source": source,
                        "device": producers.DEVICE, "start": START,
                        "fee_bps": backtest.FEE_BPS, "slip_bps": backtest.SLIP_BPS,
                    }
                    met: dict = {"accuracy": sm.get("accuracy"), "ic": sm.get("ic"), **tm}
                    if tm.get("trades", 0) >= 10:
                        d = validation.deflated_sharpe(
                            rets, validation.distinct_trials(conn, name), ppy
                        )
                        met["dsr"] = d.get("dsr")
                        met["n_trials"] = d.get("n_trials")
                        met["sr"] = d.get("sr")
                    ledger.add(name, params, window, n=sm.get("n"), metrics=met,
                               status="ok", conn=conn)
                    rows.append({"pair": pair, "producer": name, "h": h, "k": k, **met})
                    log(
                        f"  {name:13s} h={h:>2} k={k} trades={tm.get('trades')} "
                        f"win={tm.get('win_rate')} exp30={tm.get('exp_rtt30')} "
                        f"dd={tm.get('max_dd')} dsr={met.get('dsr')}",
                        flush=True,
                    )
    conn.close()
    _report(rows, data_dir, prods, horizons, thresholds)
    return failures


def _report(rows: list[dict], data_dir, prods, horizons, thresholds) -> None:
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"sweep-{ts}.md"
    pos_exp = [r for r in rows if (r.get("exp_rtt30") or 0) > 0]

    def dsr_key(r: dict):
        d = r.get("dsr")
        return -(d if d is not None else -1.0)

    lines = [
        f"# Athena variant sweep — {ts}",
        "",
        f"producers={prods} · horizons={horizons}h · thresholds k={thresholds} (× trailing vol) · "
        f"pairs · costs {backtest.FEE_BPS}+{backtest.SLIP_BPS}bps/side",
        "",
        f"**combos tested: {len(rows)} · positive-after-costs: {len(pos_exp)}**",
        "",
        "| pair | model | h | k | trades | win | exp(RTT) | net | dd | DSR(N) |",
        "|---|---|---|---|---|---|---|---|---|---|",
    ]
    for r in sorted(rows, key=dsr_key)[:25]:
        lines.append(
            f"| {r['pair']} | {r['producer']} | {r['h']} | {r['k']} "
            f"| {r.get('trades', '—')} | {r.get('win_rate', '—')} | {r.get('exp_rtt30', '—')} "
            f"| {r.get('net_total_rtt30', '—')} | {r.get('max_dd', '—')} "
            f"| {r.get('dsr', '—')}({r.get('n_trials', '?')}) |"
        )
    if pos_exp:
        lines += ["", "## Positive after costs 🎯", ""]
        lines += [
            f"- **{r['pair']}/{r['producer']} h={r['h']} k={r['k']}**: "
            f"exp={r.get('exp_rtt30')} dsr={r.get('dsr')}"
            for r in sorted(pos_exp, key=dsr_key)
        ]
    path.write_text("\n".join(lines) + "\n")
    log_line = f"sweep report → {path} ({len(rows)} combos, {len(pos_exp)} positive)"
    print(log_line, flush=True)
