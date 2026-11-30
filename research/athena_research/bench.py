"""The bench: producers vs baselines on ONE shared out-of-sample origin set.

Design rules:
  * origins are shared across all producers (apples-to-apples),
  * stride >= horizon → non-overlapping labels (no autocorrelation tricks),
  * every attempt lands in the trial ledger — success AND failure,
  * metrics are signal-quality only (M1: no execution costs — no trades yet).
"""
from __future__ import annotations

import datetime as dt
import json
import pathlib

import numpy as np
import pandas as pd

from . import backtest, baselines, data, ledger, producers, validation

HORIZON = 12        # hours ahead being predicted
STRIDE = 24         # >= HORIZON → non-overlapping targets
OOS_FRAC = 0.30     # final 30% of bars = evaluation window
CONTEXT = 512       # model context (bars)
START = "2021-01-01"


def origin_positions(n: int, h: int, stride: int, oos_frac: float) -> list[int]:
    oos_start = int(n * (1.0 - oos_frac))
    oos_start = max(oos_start, CONTEXT + 100, 200)
    return list(range(oos_start, n - h, stride))


def metrics(pred: pd.Series, realized: pd.Series) -> dict:
    both = pd.concat([pred.rename("p"), realized.rename("r")], axis=1).dropna()
    both = both[both["r"] != 0]
    called = both[both["p"] != 0]
    out: dict = {
        "n": int(len(both)),
        "coverage": round(float(len(called) / len(both)), 4) if len(both) else 0.0,
        "base_rate_up": round(float((both["r"] > 0).mean()), 4) if len(both) else 0.0,
    }
    if len(called) >= 20:
        acc = float((np.sign(called["p"].to_numpy()) == np.sign(called["r"].to_numpy())).mean())
        out["accuracy"] = round(acc, 4)
        out["edge_vs_base"] = round(acc - out["base_rate_up"], 4)
        ic = called["p"].corr(called["r"], method="spearman")
        out["ic"] = round(float(ic), 4) if pd.notna(ic) else None
    return out


def run(
    pairs: list[str],
    data_dir: pathlib.Path,
    only: list[str] | None = None,
    stride: int = STRIDE,
    horizon: int = HORIZON,
    oos_frac: float = OOS_FRAC,
    source: str = "binance",
) -> int:
    window_start = START
    report_rows: list[dict] = []
    run_failures = 0

    wanted = only  # None = everything (baselines always + ML if available)

    for pair in pairs:
        bars = data.load(data_dir, pair, 60, source=source)
        bars = bars.loc[bars.index >= pd.Timestamp(START, tz="UTC")]
        n = len(bars)
        pos = origin_positions(n, horizon, stride, oos_frac)
        if len(pos) < 50:
            raise SystemExit(f"{pair}: only {len(pos)} origins — download more history first")
        fwd = bars["close"].shift(-horizon) / bars["close"] - 1.0
        realized = pd.Series(
            fwd.to_numpy()[[p for p in pos]],
            index=pd.Index([bars.index[p] for p in pos], name="ts"),
        )
        window = (
            str(bars.index[pos[0]]),
            str(bars.index[min(pos[-1] + horizon, n - 1)]),
        )
        print(f"\n=== {pair}: {n} bars · {len(pos)} origins · window {window[0]} → {window[1]}", flush=True)

        jobs: dict[str, object] = {}
        for name, fn in baselines.BASELINES.items():
            jobs[name] = lambda bars=bars, fn=fn: fn(bars, horizon)

        # chronos runs ONCE per pair; chronos_flip is its registered negation
        # (owner hypothesis 2026-11-30: chronos' consistent negative IC may be
        # a usable inverse signal — tested as its own ledger trial).
        chronos_cache: dict[str, pd.Series] = {}

        def _chronos_cached() -> pd.Series:
            if "p" not in chronos_cache:
                chronos_cache["p"] = producers.chronos_forecast(
                    bars, horizon, pos, context=CONTEXT
                )
            return chronos_cache["p"]

        wanted_names = wanted or ["lightgbm", "kronos", "chronos", "chronos_flip"]
        if "lightgbm" in wanted_names:
            jobs["lightgbm"] = lambda bars=bars, pos=pos: producers.lgbm_forecast(
                bars, horizon, pos, train_end=int(n * (1.0 - oos_frac))
            )
        if "kronos" in wanted_names:
            jobs["kronos"] = lambda bars=bars, pos=pos: producers.kronos_forecast(
                bars, horizon, pos, context=CONTEXT
            )
        if "chronos" in wanted_names:
            jobs["chronos"] = _chronos_cached
        if "chronos_flip" in wanted_names:
            jobs["chronos_flip"] = lambda: -_chronos_cached()

        ppy = 365.0 * 24.0 / float(stride)

        conn = ledger.connect(data_dir / "ledger.db")
        for name, fn in jobs.items():
            params = {
                "pair": pair, "h": horizon, "stride": stride, "oos_frac": oos_frac,
                "start": START, "context": CONTEXT, "source": source,
                "device": producers.DEVICE,
                "fee_bps": backtest.FEE_BPS, "slip_bps": backtest.SLIP_BPS,
            }
            try:
                pred_full = fn()
                pred = pred_full.reindex(realized.index)  # align to shared origins
                m = metrics(pred, realized)
                # trade-level truth: fees+slippage on every round trip
                trade_m, trade_returns = backtest.simulate(
                    pred, bars["close"], horizon, periods_per_year=ppy
                )
                m.update(trade_m)
                # Deflated Sharpe with TRUE trial count from the ledger
                if trade_m.get("trades", 0) >= 10:
                    n_trials = validation.distinct_trials(conn, name)
                    dsr = validation.deflated_sharpe(trade_returns, n_trials, ppy)
                    m["dsr"] = dsr.get("dsr")
                    m["sr"] = dsr.get("sr")
                    m["n_trials"] = dsr.get("n_trials")
                ledger.add(name, params, window, n=m.get("n"), metrics=m, status="ok", conn=conn)
                print(f"  {name:12s} n={m.get('n')} acc={m.get('accuracy')} "
                      f"edge={m.get('edge_vs_base')} ic={m.get('ic')} | "
                      f"trades={m.get('trades')} exp30={m.get('exp_rtt30')} "
                      f"dd={m.get('max_dd')} dsr={m.get('dsr')}",
                      flush=True)
                report_rows.append({"pair": pair, "producer": name, "status": "ok", **m})
            except Exception as e:
                run_failures += 1
                msg = f"{type(e).__name__}: {e}"
                ledger.add(name, params, window, n=None, metrics=None, status="failed",
                           error=msg[:500], conn=conn)
                print(f"  {name:12s} FAILED — {msg}", flush=True)
                report_rows.append({"pair": pair, "producer": name, "status": f"failed: {msg}"})
        conn.close()

    _write_report(report_rows, data_dir, pairs, stride, horizon)
    return run_failures


def _write_report(rows: list[dict], data_dir: pathlib.Path, pairs, stride, horizon) -> pathlib.Path:
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    out_dir = data_dir / "bench"
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"report-{ts}.md"
    ok = [r for r in rows if r.get("status") == "ok"]
    failed = [r for r in rows if r.get("status") != "ok"]
    lines = [
        f"# Athena producer bench — {ts}",
        "",
        f"pairs={pairs} · horizon={horizon}h · stride={stride}h · OOS final {int(OOS_FRAC*100)}% of bars from {START}",
        f"costs: {backtest.FEE_BPS}bps fee + {backtest.SLIP_BPS}bps slippage per side (RTT {(backtest.FEE_BPS+backtest.SLIP_BPS)*2:.0f}bps) · "
        "DSR = Deflated Sharpe with true distinct-trial count from the ledger",
        "",
        "| pair | producer | acc | edge | IC | trades | win | exp(RTT) | net | dd | Sharpe | DSR(N) |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]

    def _dsr_key(x: dict):
        d = x.get("dsr")
        return -(d if d is not None else -1.0)

    for r in sorted(ok, key=lambda x: (_dsr_key(x), x["pair"])):
        lines.append(
            f"| {r['pair']} | {r['producer']} | {r.get('accuracy')} | {r.get('edge_vs_base')} "
            f"| {r.get('ic')} | {r.get('trades', '—')} | {r.get('win_rate', '—')} "
            f"| {r.get('exp_rtt30', '—')} | {r.get('net_total_rtt30', '—')} "
            f"| {r.get('max_dd', '—')} | {r.get('sharpe_ann', '—')} "
            f"| {r.get('dsr', '—')}({r.get('n_trials', '?')}) |"
        )
    if failed:
        lines += ["", "## failures (still count against multiplicity)", ""]
        lines += [f"- **{r['pair']}/{r['producer']}**: {r['status']}" for r in failed]
    path.write_text("\n".join(lines) + "\n")
    print(f"\nreport → {path}")
    print(json.dumps({"ok": len(ok), "failed": len(failed)}))
    return path
