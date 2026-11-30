"""Walk-forward validation of a FIXED configuration across time.

The sweep SELECTED mom20-48h-k1.0 on the final-30% window (2025-02→2026-10).
This asks whether the frozen config held across EVERY regime in the history —
especially 2021-2024, which no selection ever saw.

Nothing is refitted per window (params fixed; k-threshold is ex-ante
trailing-vol), so each window is pure out-of-sample replication. Windows are
validation, not selection: every row carries IDENTICAL params (window lives in
the ledger's window column), so Deflated-Sharpe's N is charged once for the
selection, not per window.
"""
from __future__ import annotations

import datetime as dt

import pandas as pd

from . import backtest, baselines, data, ledger, sweep, validation
from .bench import START

DEFAULT_PRODUCERS = ["mom20", "ewma094"]
DEFAULT_HORIZON = 48
DEFAULT_THRESHOLDS = [0.0, 1.0]
DEFAULT_WINDOWS = 12
DEFAULT_GATES = ["none", "sma200", "sma100"]  # sma200 = primary declared trial
# sma4800 = 200 *days* on hourly bars — the corrected regime filter
# (declared 2026-11-30 after the 8-day "sma200" design flaw failed)
GATE_WINDOWS = {"none": None, "sma200": 200, "sma100": 100, "sma4800": 4800}


def split_windows(n: int, windows: int) -> list[tuple[int, int]]:
    """Contiguous, non-overlapping, exhaustive [start, end) index spans."""
    if windows < 2:
        raise ValueError("need >= 2 windows")
    if n < windows * 100:
        raise ValueError(f"only {n} bars for {windows} windows — too thin")
    edges = [round(i * n / windows) for i in range(windows + 1)]
    return [(edges[i], edges[i + 1]) for i in range(windows)]


def apply_gate(pred: pd.Series, close: pd.Series, gate: str) -> pd.Series:
    """Ex-ante regime gate: keep forecasts only while close > SMA(w).
    NaN SMA (warmup) or tie → masked out (conservative). `none` = passthrough."""
    w = GATE_WINDOWS.get(gate)
    if w is None:
        if gate not in GATE_WINDOWS:
            raise SystemExit(f"unknown gate '{gate}' (allowed: {sorted(GATE_WINDOWS)})")
        return pred
    sma = close.rolling(w, min_periods=w).mean()
    ok = close.reindex(pred.index) > sma.reindex(pred.index)
    return pred.where(ok.fillna(False), 0.0)


def run(
    pairs: list[str],
    data_dir,
    source: str = "binance",
    prods: list[str] | None = None,
    horizon: int = DEFAULT_HORIZON,
    thresholds: list[float] | None = None,
    windows: int = DEFAULT_WINDOWS,
    gates: list[str] | None = None,
    log=print,
) -> int:
    prods = prods or DEFAULT_PRODUCERS
    thresholds = thresholds if thresholds is not None else DEFAULT_THRESHOLDS
    gates = gates or DEFAULT_GATES
    conn = ledger.connect(data_dir / "ledger.db")
    rows: list[dict] = []
    failures = 0
    ppy = 365.0 * 24.0 / float(horizon)

    for pair in pairs:
        bars = data.load(data_dir, pair, 60, source=source)
        bars = bars.loc[bars.index >= pd.Timestamp(START, tz="UTC")]
        n = len(bars)
        close = bars["close"]
        fwd = close.shift(-horizon) / close - 1.0
        spans = split_windows(n, windows)

        for producer in prods:
            if producer not in baselines.BASELINES:
                raise SystemExit(
                    f"walkforward v1 supports baselines only (got {producer}) — "
                    "kronos/chronos runs are GPU-window material"
                )
            pred_full = baselines.BASELINES[producer](bars, horizon)
            vol = sweep.trailing_vol(close, horizon)

            for k in thresholds:
                pred_k = sweep.apply_threshold(pred_full, vol, k)
                for gate in gates:
                    pred_m = apply_gate(pred_k, close, gate)
                    for wi, (a, b) in enumerate(spans):
                        pos = list(range(a, max(b - horizon, a + 1), horizon))
                        if len(pos) < 5:
                            continue
                        realized = pd.Series(
                            fwd.to_numpy()[pos],
                            index=pd.Index([bars.index[p] for p in pos], name="ts"),
                        )
                        window = (str(realized.index[0]), str(realized.index[-1]))
                        p_o = pred_m.reindex(realized.index)
                        try:
                            tm, rets = backtest.simulate(
                                p_o, close, horizon, periods_per_year=ppy
                            )
                            # identical params per (k, gate) — validation adds no trials
                            params = {
                                "walkforward": True, "pair": pair, "producer": producer,
                                "h": horizon, "k": k, "gate": gate, "source": source,
                                "start": START,
                                "fee_bps": backtest.FEE_BPS, "slip_bps": backtest.SLIP_BPS,
                            }
                            met: dict = dict(tm)
                            if tm.get("trades", 0) >= 10:
                                d = validation.deflated_sharpe(
                                    rets, validation.distinct_trials(conn, producer), ppy
                                )
                                met["dsr"] = d.get("dsr")
                                met["n_trials"] = d.get("n_trials")
                            ledger.add(producer, params, window, n=tm.get("trades"),
                                       metrics=met, status="ok", conn=conn)
                            rows.append({
                                "pair": pair, "producer": producer, "k": k, "gate": gate,
                                "win_idx": wi,
                                "period": f"{window[0][:10]}→{window[1][:10]}",
                                **met,
                            })
                            log(
                                f"  {pair} {producer} k={k} {gate} win{wi:>2} "
                                f"{window[0][:10]}→{window[1][:10]} trades={tm.get('trades')} "
                                f"exp30={tm.get('exp_rtt30')} dd={tm.get('max_dd')} dsr={met.get('dsr')}",
                                flush=True,
                            )
                        except Exception as e:
                            failures += 1
                            msg = f"{type(e).__name__}: {e}"[:500]
                            ledger.add(producer, {"walkforward": True, "pair": pair,
                                                  "h": horizon, "k": k, "gate": gate},
                                       window, status="failed", error=msg, conn=conn)
                            log(f"  {pair} {producer} k={k} {gate} win{wi} FAILED — {msg}", flush=True)
    conn.close()
    _report(rows, data_dir, prods, horizon, thresholds, windows, gates)
    return failures


def _report(rows, data_dir, prods, horizon, thresholds, windows, gates) -> None:
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"walkforward-{ts}.md"

    lines = [
        f"# Athena walk-forward — {ts}",
        "",
        f"frozen config: producers={prods} · h={horizon}h · stride=h · k thresholds={thresholds} · "
        f"gates={gates} · {windows} contiguous windows over full {START}→ history · "
        f"costs {backtest.FEE_BPS}+{backtest.SLIP_BPS}bps/side",
        "",
        "Validation only: identical params per (k, gate) — selection charged once in DSR N.",
        "",
    ]
    # per (pair, producer, k, gate): windows table + pooled summary
    combos: dict[tuple, list[dict]] = {}
    for r in rows:
        combos.setdefault(
            (r["pair"], r["producer"], r["k"], r.get("gate", "none")), []
        ).append(r)

    for (pair, producer, k, gate), rs in sorted(combos.items()):
        rs.sort(key=lambda x: x["win_idx"])
        pos_w = [r for r in rs if (r.get("exp_rtt30") or 0) > 0]
        worst = min(rs, key=lambda x: x.get("exp_rtt30") or 0)
        # pooled (windows are sequential & non-overlapping → compounding is exact)
        n_tr = sum(int(r.get("trades") or 0) for r in rs)
        wexp = (
            sum((r.get("exp_rtt30") or 0) * int(r.get("trades") or 0) for r in rs)
            / max(n_tr, 1)
        )
        net = 1.0
        for r in rs:
            net *= 1.0 + (r.get("net_total_rtt30") or 0)
        net -= 1.0
        lines += [
            f"## {pair} · {producer} · k={k} · gate={gate}",
            "",
            f"**windows positive after costs: {len(pos_w)}/{len(rs)}** · "
            f"worst window exp {worst.get('exp_rtt30')} ({worst['period']})",
            f"**POOLED: {n_tr} trades · weighted exp {wexp:.6f} · compounded net {net:.4f}**",
            "",
            "| # | period | trades | win | exp(RTT) | net | dd | DSR |",
            "|---|---|---|---|---|---|---|---|",
        ]
        for r in rs:
            lines.append(
                f"| {r['win_idx']} | {r['period']} | {r.get('trades', '—')} "
                f"| {r.get('win_rate', '—')} | {r.get('exp_rtt30', '—')} "
                f"| {r.get('net_total_rtt30', '—')} | {r.get('max_dd', '—')} "
                f"| {r.get('dsr', '—')} |"
            )
        lines.append("")
    path.write_text("\n".join(lines) + "\n")
    print(f"walkforward report → {path}", flush=True)
