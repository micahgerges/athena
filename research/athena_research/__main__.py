"""CLI: selftest | download | bench | ledger

    python -m athena_research selftest
    python -m athena_research download --pair BTC/USD --pair ETH/USD --since 2021-01-01
    python -m athena_research bench
    python -m athena_research ledger --tail 20
"""
from __future__ import annotations

import argparse
import datetime as dt
import sys

import numpy as np
import pandas as pd


def cmd_selftest(args) -> int:
    """No network, no torch — pure logic checks (delegates to selftest.py)."""
    from . import selftest
    return selftest.run()

def cmd_download(args) -> int:
    from . import data as d
    from . import ledger

    ddir = ledger.data_dir()
    for pair in args.pair:
        if args.source == "binance":
            print(f"downloading {pair} @{args.interval}m from binance dumps since {args.since} …")
            df = d.fetch_binance(pair, since=args.since, until=args.until, interval_min=args.interval)
        else:
            print(f"downloading {pair} @{args.interval}m from kraken since {args.since} …")
            df = d.fetch_all(pair, interval_min=args.interval, since=args.since)
        path = d.save(df, ddir, pair, args.interval, source=args.source)
        print(f"  saved {len(df)} bars → {path}")
    return 0


def cmd_bench(args) -> int:
    from . import bench as b
    from . import data as d
    from . import ledger

    only = args.producers.split(",") if args.producers else None
    failures = b.run(
        pairs=args.pair,
        data_dir=ledger.data_dir(),
        only=only,
        stride=args.stride,
        horizon=args.horizon,
        oos_frac=args.oos,
        source=args.source,
    )
    print(f"bench done — {failures} recorded failure(s)")
    return 0


def cmd_ledger(args) -> int:
    from . import ledger

    for r in ledger.tail(args.tail):
        met = r.get("metrics") or ""
        print(f"#{r['id']} {r['ts']} {r['producer']:10s} {r['status']:6s} n={r.get('n')} {met[:120]}"
              + (f" err={r['error'][:100]}" if r.get("error") else ""))
    return 0


def cmd_sweep(args) -> int:
    from . import ledger, sweep
    from . import data as d

    prods = args.producers.split(",") if args.producers else None
    horizons = [int(x) for x in args.horizons.split(",")] if args.horizons else None
    thresholds = [float(x) for x in args.thresholds.split(",")] if args.thresholds else None
    failures = sweep.run(
        pairs=args.pair,
        data_dir=ledger.data_dir(),
        source=args.source,
        prods=prods,
        horizons=horizons,
        thresholds=thresholds,
    )
    print(f"sweep done — {failures} recorded failure(s)")
    return 0


def cmd_walkforward(args) -> int:
    from . import ledger, walkforward

    failures = walkforward.run(
        pairs=args.pair,
        data_dir=ledger.data_dir(),
        source=args.source,
        prods=[p for p in args.producers.split(",") if p],
        horizon=args.horizon,
        thresholds=[float(x) for x in args.thresholds.split(",")],
        windows=args.windows,
        gates=[g for g in args.gates.split(",") if g],
    )
    print(f"walkforward done — {failures} recorded failure(s)")
    return 0


def cmd_reflect(args) -> int:
    from . import reflect

    return reflect.run(digest_only=args.digest_only)


def cmd_readiness(args) -> int:
    from . import readiness

    return readiness.run(pairs=args.pair)


def cmd_pbo(args) -> int:
    from . import pbo

    return pbo.run(pairs=args.pair)


def cmd_analyze(_args) -> int:
    from . import analyze

    return analyze.run()


def cmd_copy(args) -> int:
    from . import copy as copymod

    if args.mirror:
        return copymod.run_mirror(
            args.demo, args.tp, args.sl, args.max_hold, no_safety=args.no_safety
        )
    return copymod.run(show=args.show)


def cmd_scout(args) -> int:
    """The autonomous hunter: scout trending → safety → LLM assess."""
    import pathlib

    from . import agent

    return agent.run(pathlib.Path(args.config_dir),
                     pathlib.Path(args.data_dir))


def cmd_outcomes(args) -> int:
    """Forward returns per verdict class — grade the judge."""
    from . import outcome

    return outcome.run(hours=args.hours, report=args.report)


def cmd_decision(args) -> int:
    """Train/evaluate the decision model (policy: state → P(action))."""
    from . import decision

    return decision.run(pairs=args.pair or None)


def cmd_decide(args) -> int:
    """Run Laya (open System-1 decision model) on the newest real dossier."""
    from . import decision_layer

    return decision_layer.run_smoke()


def cmd_rwa(args) -> int:
    """Tokenized-stock vs underlying peg analysis (RWA lane)."""
    from . import rwa

    try:
        if args.scan:
            return rwa.scan(hours=args.hours)
        if not (args.token and args.underlying):
            print("rwa: need --token + --underlying, or --scan")
            return 2
        return rwa.run(args.token, args.underlying, network=args.network,
                       hours=args.hours)
    except RuntimeError as e:      # feed gaps / rate limits → clean line
        print(f"rwa: {e}")
        return 1


def cmd_lse(args) -> int:
    """LSE Data: regime features, RWA equity data, crypto crosschecks."""
    from . import lse

    try:
        if args.regime:
            # regime features want DEPTH (the shared --since default is
            # tuned for equity pulls; two years is the honest lookback)
            return lse.regime(since="2024-01-01")
        if args.crosscheck:
            return lse.crosscheck(args.crosscheck)
        if args.equity:
            return lse.equity(args.equity, timeframe=args.timeframe,
                              since=args.since, until=args.until)
        return lse.check()
    except RuntimeError as e:   # missing key → clean instruction, no traceback
        print(f"lse: {e}")
        return 1


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(prog="athena_research", description="Athena research + scout")
    sub = ap.add_subparsers(dest="cmd", required=True)

    sub.add_parser("selftest", help="logic checks, no network")

    p = sub.add_parser("download", help="market klines → Parquet (binance dumps | kraken API)")
    p.add_argument("--pair", action="append", required=True)
    p.add_argument("--since", default="2021-01-01")
    p.add_argument("--until", default=None, help="optional end (YYYY-MM-DD)")
    p.add_argument("--interval", type=int, default=60)
    p.add_argument("--source", choices=["binance", "kraken"], default="binance")

    p = sub.add_parser("bench", help="producers vs baselines on shared origins")
    p.add_argument("--pair", action="append", default=["BTC/USDT", "ETH/USDT"])
    p.add_argument("--source", choices=["binance", "kraken"], default="binance")
    p.add_argument("--producers", default=None, help="subset: lightgbm,kronos,chronos (baselines always run)")
    p.add_argument("--stride", type=int, default=24)
    p.add_argument("--horizon", type=int, default=12)
    p.add_argument("--oos", type=float, default=0.30)

    p = sub.add_parser("ledger", help="show recent trials")
    p.add_argument("--tail", type=int, default=20)

    p = sub.add_parser("sweep", help="registered variant grid: hold × threshold × model")
    p.add_argument("--pair", action="append", default=["BTC/USDT", "ETH/USDT"])
    p.add_argument("--source", choices=["binance", "kraken"], default="binance")
    p.add_argument("--producers", default=None, help="subset of: mom20,rev5,ewma094,chronos,chronos_flip")
    p.add_argument("--horizons", default=None, help="comma list, e.g. 12,24,48")
    p.add_argument("--thresholds", default=None, help="comma list in trailing-vol units, e.g. 0,0.5,1")

    p = sub.add_parser("walkforward", help="frozen-config replication across contiguous windows")
    p.add_argument("--pair", action="append", default=["BTC/USDT", "ETH/USDT"])
    p.add_argument("--source", choices=["binance", "kraken"], default="binance")
    p.add_argument("--producers", default="mom20,ewma094")
    p.add_argument("--horizon", type=int, default=48)
    p.add_argument("--thresholds", default="0,1.0")
    p.add_argument("--windows", type=int, default=12)
    p.add_argument("--gates", default="none,sma200,sma100",
                   help="regime gates: none | sma200 (primary) | sma100")

    p = sub.add_parser("reflect", help="LLM post-mortem over the journal (reads, never acts)")
    p.add_argument("--digest-only", action="store_true", help="print the digest, no LLM call")

    p = sub.add_parser("readiness", help="DESIGN §7 gates → READY / NOT READY")
    p.add_argument("--pair", action="append", default=None)

    p = sub.add_parser("pbo", help="CSCV probability of backtest overfitting")
    p.add_argument("--pair", action="append", default=None)

    p = sub.add_parser("analyze", help="registered-hypothesis analyses (sweep DSR vs walkforward)")

    p = sub.add_parser("scout", help="SCOUT trending → RESEARCH (safety) → ASSESS (LLM)")
    p.add_argument("--config-dir", default="/app/config")
    p.add_argument("--data-dir", default="/app/data")

    p = sub.add_parser("outcomes", help="forward returns per verdict — grade the judge")
    p.add_argument("--hours", type=float, default=24.0)
    p.add_argument("--report", action="store_true", help="also write data/bench/verdict-review-*.md")

    p = sub.add_parser("decision", help="train the decision model (policy: state → P(action))")
    p.add_argument("--pair", action="append", default=None,
                   help="default: BTC/USDT + ETH/USDT from the data plane")

    sub.add_parser("decide",
                   help="run Laya (open System-1 decision model) on the newest real dossier")

    p = sub.add_parser("rwa", help="tokenized-stock vs underlying peg analysis (RWA lane)")
    p.add_argument("--token", default=None, help="token mint address")
    p.add_argument("--underlying", default=None, help="underlying symbol (e.g. AAPL)")
    p.add_argument("--scan", action="store_true",
                   help="INTELLIGENT DISCOVERY: find + vet tokenized stocks (saves data/rwa_watch.json)")
    p.add_argument("--network", default="solana")
    p.add_argument("--hours", type=int, default=168)

    p = sub.add_parser("lse", help="LSE Data: regime features, RWA equity data, crosschecks")
    p.add_argument("--check", action="store_true", help="key + plan + sample candles")
    p.add_argument("--regime", action="store_true",
                   help="macro + economic-calendar features → parquet")
    p.add_argument("--crosscheck", nargs="?", const="BTC/USDT", default=None,
                   metavar="PAIR", help="LSE vs our Binance bars (default BTC/USDT)")
    p.add_argument("--equity", default=None, metavar="SYMBOL",
                   help="underlying equity candles → data plane (RWA lane)")
    p.add_argument("--timeframe", default="1h")
    p.add_argument("--since", default="2026-01-01")
    p.add_argument("--until", default=None)

    p = sub.add_parser("copy", help="FomoTop leaderboard → trader trust scorecard (keyless)")
    p.add_argument("--show", type=int, default=15, help="rows to print")
    p.add_argument("--mirror", action="store_true", help="replay copy signals (offline sim)")
    p.add_argument("--demo", action="store_true", help="use labeled synthetic signals (mirror)")
    p.add_argument("--no-safety", action="store_true", help="bypass the token checklist (journaled)")
    p.add_argument("--tp", type=float, default=0.30, help="take-profit fraction (mirror)")
    p.add_argument("--sl", type=float, default=0.20, help="stop-loss fraction (mirror)")
    p.add_argument("--max-hold", type=int, default=60, help="max hold MINUTES (mirror)")

    args = ap.parse_args(argv)
    ret = {"selftest": cmd_selftest, "download": cmd_download,
           "bench": cmd_bench, "ledger": cmd_ledger, "sweep": cmd_sweep,
           "walkforward": cmd_walkforward, "reflect": cmd_reflect,
           "readiness": cmd_readiness, "pbo": cmd_pbo,
           "analyze": cmd_analyze, "copy": cmd_copy,
           "scout": cmd_scout, "outcomes": cmd_outcomes,
           "decision": cmd_decision, "decide": cmd_decide,
           "lse": cmd_lse, "rwa": cmd_rwa}[args.cmd](args)
    return ret if isinstance(ret, int) else 0


if __name__ == "__main__":
    sys.exit(main())
