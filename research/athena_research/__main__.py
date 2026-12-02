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
    """No network, no torch — pure logic checks. Runs before any bench."""
    import pathlib
    import tempfile

    from . import backtest, validation
    from . import baselines, bench, data, ledger, producers, sweep

    failures = []

    def check(name, cond, detail=""):
        (print(f"  PASS {name}") if cond else (failures.append(name), print(f"  FAIL {name} {detail}")))

    print("selftest:")

    # 1) synthetic exponential uptrend (+0.2%/bar — well above the 30bps RTT
    #    cost floor; a linear drift made 12-bar moves smaller than costs)
    N = 5000
    idx = pd.date_range("2024-01-01", periods=N, freq="h", tz="UTC")
    closes = [100.0 * (1.002**i) for i in range(N)]
    bars = pd.DataFrame(
        {
            "open": closes,
            "high": [c + 1 for c in closes],
            "low": [c - 1 for c in closes],
            "close": closes,
            "volume": [10.0] * N,
        },
        index=idx,
    )
    check("ewma uptrend positive", bool((baselines.ewma_forecast(bars, 12).iloc[100:] > 0).all()))
    check("mom20 uptrend positive", bool((baselines.momentum_forecast(bars, 12).iloc[100:] > 0).all()))
    check("rev5 uptrend negative", bool((baselines.reversal_forecast(bars, 12).iloc[100:] < 0).all()))

    # 2) metrics: perfect prediction scores acc=1, ic=1 — on RETURNS, not prices
    pos = bench.origin_positions(len(bars), 12, 24, 0.30)
    fwd = bars["close"].shift(-12) / bars["close"] - 1.0
    realized = pd.Series(fwd.to_numpy()[[p for p in pos]], index=pd.Index([bars.index[p] for p in pos]))
    m = bench.metrics(realized, realized)  # predict exactly the outcome
    check("metrics acc=1", m.get("accuracy") == 1.0, str(m))
    check("metrics ic=1", m.get("ic") == 1.0, str(m))

    # 2b) sign discipline on data with BOTH directions (the base=1.0 trap:
    #     realized must be forward RETURNS — price would be all-positive)
    closes2 = 100 + 10 * np.sin(2 * np.pi * np.arange(N) / 48) + 0.001 * np.arange(N)
    fwd2 = pd.Series(closes2, index=idx).shift(-12) / pd.Series(closes2, index=idx) - 1.0
    r2 = pd.Series(fwd2.to_numpy()[[p for p in pos]], index=pd.Index([idx[p] for p in pos]))
    mn = bench.metrics(-r2, r2)  # perfectly WRONG predictor
    check("metrics wrong-pred acc=0", mn.get("accuracy") == 0.0, str(mn))
    check("metrics wrong-pred ic=-1", mn.get("ic") == -1.0, str(mn))
    check("base_rate strictly between 0 and 1", 0.0 < mn.get("base_rate_up", 0.5) < 1.0, str(mn))

    # 3) origins: stride >= horizon, within bounds
    check("origins stride>=h", all(
        pos[i + 1] - pos[i] >= 12 for i in range(len(pos) - 1)
    ))
    check("origins fit", pos[-1] + 12 < len(bars) and len(pos) > 50, f"n={len(pos)}")

    # 4) parquet roundtrip
    with tempfile.TemporaryDirectory() as td:
        tdp = pathlib.Path(td)
        saved = bars.copy()
        saved.insert(0, "ts", saved.index)  # canonical on-disk layout
        data.save(saved, tdp, "TST/USD", 60)
        back = data.load(tdp, "TST/USD", 60)
        check(
            "parquet roundtrip",
            len(back) == N
            and float(back["close"].iloc[-1]) == 100.0 * (1.002 ** (N - 1)),
        )

        # 5) ledger append + read
        rid = ledger.add("selftest", {"x": 1}, ("a", "b"), n=3,
                         metrics={"acc": 0.5}, status="ok", conn=ledger.connect(tdp / "ledger.db"))
        conn = ledger.connect(tdp / "ledger.db")
        rows = ledger.tail(5, conn=conn)
        check("ledger append/read", any(r["id"] == rid for r in rows))
        conn.close()

    # 6) kraken cursor normalization
    check("cursor ms→s", data.norm_cursor(1764454800000) == 1764454800)
    check("cursor s passthrough", data.norm_cursor(1764454800) == 1764454800)
    check("pair code", data.pair_code("BTC/USD") == "XBTUSD")

    # 6b) binance helpers
    check("binance symbol", data.binance_symbol("BTC/USDT") == "BTCUSDT")
    check("norm_time ms passthrough", data.norm_time(1609459200000) == 1609459200000)
    check("norm_time µs→ms", data.norm_time(1735689600000000) == 1735689600000)
    m = data.month_range("2021-01-01", "2021-03-31")
    check("month_range explicit", m == ["2021-01", "2021-02", "2021-03"], str(m))
    m_def = data.month_range("2021-01-01")
    now_month = pd.Timestamp.now(tz="UTC").strftime("%Y-%m")
    check("month_range excludes current", m_def[-1] < now_month, str(m_def[-3:]))

    # 7) guarded imports: asking for a producer with deps missing must raise
    #    ProducerError, not crash (verify the class linkage only — deps exist here)
    check("ProducerError type", issubclass(producers.ProducerError, RuntimeError))

    # 8) trade sim on the uptrend: all longs win, costs bite, no drawdown
    preds_pos = pd.Series(1.0, index=realized.index)
    tm, trets = backtest.simulate(preds_pos, bars["close"], 12, periods_per_year=8760.0)
    check("sim trades many", tm.get("trades", 0) > 40, str(tm.get("trades")))
    check("sim uptrend win=1", tm.get("win_rate") == 1.0, str(tm))
    check(
        "sim costs reduce exp",
        (tm.get("exp_rtt30") or 0) < (tm.get("cost_curve", {}).get("0", {}).get("exp") or 0),
        f"exp30={tm.get('exp_rtt30')} curve0={tm.get('cost_curve', {}).get('0')}",
    )
    check("sim zero dd on uptrend", tm.get("max_dd") == 0.0, str(tm.get("max_dd")))

    # 9) DSR sanity: in [0,1], rises with edge at fixed N, and multiplicity
    #    (more trials for the SAME returns) must lower it
    rng = np.random.default_rng(0)
    noise = rng.normal(0, 1, 400)
    d_noise = validation.deflated_sharpe(noise, 1)
    d_edge = validation.deflated_sharpe(noise + 0.3, 1)
    check("dsr bounds", 0.0 <= (d_noise.get("dsr") or -1) <= 1.0, str(d_noise))
    check(
        "dsr rises with edge",
        (d_edge.get("dsr") or 0) > (d_noise.get("dsr") or -1),
        f"noise={d_noise.get('dsr')} edge={d_edge.get('dsr')}",
    )
    d_many = validation.deflated_sharpe(noise + 0.3, 25)
    check(
        "dsr penalizes multiplicity",
        (d_many.get("dsr") or 0) < (d_edge.get("dsr") or 1),
        f"N=1 {d_edge.get('dsr')} vs N=25 {d_many.get('dsr')}",
    )
    d_const = validation.deflated_sharpe(np.full(50, 0.01), 1)
    check("dsr zero-var handled", d_const.get("dsr") is None, str(d_const))

    # 10) sweep helpers: ex-ante threshold + non-overlapping horizon stride
    toy_idx = pd.date_range("2024-06-01", periods=3, freq="h", tz="UTC")
    p_toy = pd.Series([0.01, 0.002, -0.05], index=toy_idx)
    v_toy = pd.Series([0.005, 0.005, 0.005], index=toy_idx)
    pm = sweep.apply_threshold(p_toy, v_toy, 0.5)  # thr = 0.0025
    check("thr keeps strong", float(pm.iloc[0]) == 0.01, str(pm.tolist()))
    check("thr zeros weak", float(pm.iloc[1]) == 0.0, str(pm.tolist()))
    check("thr preserves sign", float(pm.iloc[2]) == -0.05, str(pm.tolist()))
    check("thr k0 passthrough", sweep.apply_threshold(p_toy, v_toy, 0.0).equals(p_toy))
    pm_warm = sweep.apply_threshold(
        p_toy, pd.Series([np.nan, np.nan, np.nan], index=toy_idx), 0.5
    )
    check("thr warmup NaN masks out", float(pm_warm.iloc[0]) == 0.0, str(pm_warm.tolist()))
    pos48 = bench.origin_positions(N, 48, 48, 0.30)
    check("sweep stride==h non-overlap", all(
        pos48[i + 1] - pos48[i] == 48 for i in range(len(pos48) - 1)
    ))

    # 11) walk-forward window splitting: contiguous, exhaustive, non-overlapping
    from . import walkforward
    spans = walkforward.split_windows(51106, 12)
    check("wf covers exactly", spans[0][0] == 0 and spans[-1][1] == 51106)
    check("wf contiguous", all(spans[i][1] == spans[i + 1][0] for i in range(len(spans) - 1)))
    check("wf non-empty", all(b - a >= 100 for a, b in spans))
    try:
        walkforward.split_windows(500, 12)
        check("wf rejects thin data", False)
    except ValueError:
        check("wf rejects thin data", True)

    # 12) regime gate: ex-ante SMA comparison; warmup/ties masked; none = passthrough
    g_idx = pd.date_range("2024-01-01", periods=120, freq="h", tz="UTC")
    g_pred = pd.Series(1.0, index=g_idx)
    up = pd.Series(np.arange(100.0, 220.0), index=g_idx)      # strictly ascending
    down = pd.Series(np.arange(220.0, 100.0, -1.0), index=g_idx)  # strictly descending
    g_up = walkforward.apply_gate(g_pred, up, "sma100")
    g_dn = walkforward.apply_gate(g_pred, down, "sma100")
    check("gate keeps above-SMA", float(g_up.iloc[119]) == 1.0, str(g_up.iloc[95:105].tolist()))
    check("gate warmup masked", float(g_up.iloc[50]) == 0.0, str(g_up.iloc[50]))
    check("gate blocks below-SMA", float(g_dn.iloc[119]) == 0.0 and float(g_dn.iloc[105]) == 0.0,
          str(g_dn.iloc[100:110].tolist()))
    check("gate none passthrough", walkforward.apply_gate(g_pred, up, "none").equals(g_pred))
    try:
        walkforward.apply_gate(g_pred, up, "sma_toy")
        check("gate unknown rejected", False)
    except SystemExit:
        check("gate unknown rejected", True)

    # 13) reflection: JSON parsing + rules merge + digest construction
    from . import reflect as rf

    good = '{"post_mortem":"x","rules":[{"rule":"R1","rationale":"why"}],"hypotheses":[]}'
    check("reflect parses raw", rf.parse_response(good)["post_mortem"] == "x")
    check("reflect strips fences",
          rf.parse_response("```json\n" + good + "\n```")["rules"][0]["rule"] == "R1")
    try:
        rf.parse_response('{"post_mortem":"x"}')
        check("reflect rejects missing keys", False)
    except ValueError:
        check("reflect rejects missing keys", True)
    merged = rf.merge_rules(
        [{"rule": "Trade only with the trend", "times_reinforced": 1}],
        [{"rule": "trade only with the trend!"}], "T2")
    check("rules reinforce repeats", merged[0]["times_reinforced"] == 2, str(merged))
    capped = rf.merge_rules([], [{"rule": f"rule-{i}"} for i in range(15)], "T")
    check("rules capped", len(capped) <= rf.RULES_CAP, str(len(capped)))

    # 14) PBO: a config that beats everything in-sample AND oos → PBO 0
    from . import pbo as pbo_mod

    matrix = {
        "A": {i: 0.05 for i in range(12)},
        "B": {i: 0.01 for i in range(12)},
        "C": {i: -0.02 for i in range(12)},
    }
    r_pbo = pbo_mod.cscv_pbo(matrix, 12)
    check("pbo in bounds", r_pbo["pbo"] is not None and 0.0 <= r_pbo["pbo"] <= 1.0, str(r_pbo))
    check("pbo dominated config = 0", r_pbo["pbo"] == 0.0, str(r_pbo))

    # 15) readiness gates flip correctly on synthetic pooled stats
    from . import readiness as rd

    ok_pool = {"net": 0.7, "wexp": 0.003, "pos_windows": 10, "windows": 12,
               "best_dsr": 0.96, "per_window": [{"exp_rtt30": 0.01}] * 12}
    g_ok = {k: v for k, v in rd.evaluate(ok_pool).items() if not k.startswith("_")}
    check("readiness passes strong pool", all(g_ok.values()), str(g_ok))
    bad_pool = {"net": -0.1, "wexp": -0.001, "pos_windows": 5, "windows": 12,
                "best_dsr": 0.1, "per_window": [{"exp_rtt30": -0.01}] * 12}
    g_bad = {k: v for k, v in rd.evaluate(bad_pool).items() if not k.startswith("_")}
    check("readiness fails weak pool", not all(g_bad.values()))

    # 16) copy scorecard helpers (FomoTop parsing is network-tested separately)
    from . import copy as copy_mod

    check("trust caps at 1", copy_mod.trust_score(100.0, 100) == 1.0)
    check("trust scales with samples",
          copy_mod.trust_score(60.0, 10) < copy_mod.trust_score(60.0, 30))
    check("num parser signed pct",
          copy_mod._num("+186%") == 186.0 and copy_mod._num("-14%") == -14.0)
    row = ('<td>1</td><td><a href="https://fomo.family/profile/testh?r=x">testh</a> '
           '<span>6bQS…Wmso</span></td><td>61%</td><td>+101%</td><td>+32%</td>'
           '<td>-20%</td><td>AVNT +4429%</td><td>▼</td><td>127/200</td>')
    cells = copy_mod._cells(row)
    check("td cells parsed", len(cells) == 9, str(len(cells)))
    check("wallet fragment", "6bQS" in cells[1], cells[1])

    # 17) copy mirror simulation: tp exit, same-bar SL precedence, time, no-fill
    base = 1_800_000_000
    sig = {"id": "t", "token_mint": "x", "trader": "t",
           "ts_unix": base, "size_usd": 50.0, "demo": True}
    bars_tp = [[base - 60, 100, 100, 100, 100, 1.0],
               [base + 60, 101, 140, 100.5, 130, 9.0],
               [base + 120, 130, 131, 129, 130, 1.0]]
    tr = copy_mod.simulate_signal(sig, bars_tp, 0.30, 0.20, 60, 50.0, 200.0, "minute")
    check("mirror tp exit", tr is not None and tr["exit_reason"] == "tp", str(tr))
    check("mirror entry has costs", tr is not None and tr["entry_px"] > 101.0, str(tr))
    bars_sl = [[base - 60, 100, 100, 100, 100, 1.0],
               [base + 60, 101, 140, 50, 60, 9.0]]
    tr2 = copy_mod.simulate_signal(sig, bars_sl, 0.30, 0.20, 60, 50.0, 200.0, "minute")
    check("mirror same-bar SL wins", tr2 is not None and tr2["exit_reason"] == "sl", str(tr2))
    bars_time = [[base - 60, 100, 100, 100, 100, 1.0],
                 [base + 60, 101, 102, 100.5, 101, 1.0],
                 [base + 120, 101, 101, 100.9, 101, 1.0],
                 [base + 180, 101, 101, 100.9, 101, 1.0]]
    tr3 = copy_mod.simulate_signal(sig, bars_time, 0.30, 0.20, 2, 50.0, 200.0, "minute")
    check("mirror time exit", tr3 is not None and tr3["exit_reason"] == "time", str(tr3))
    bars_none = [[base - 120, 100, 100, 100, 100, 1.0]]
    tr4 = copy_mod.simulate_signal(sig, bars_none, 0.30, 0.20, 60, 50.0, 200.0, "minute")
    check("mirror no-fill", tr4 is None, str(tr4))

    # 18) safety checklist logic (injected fetchers — zero network)
    from . import safety

    now = dt.datetime.now(dt.timezone.utc)
    rules = {
        "enabled": True,
        "age": {"min_minutes": 30, "max_hours": 48},
        "liquidity": {"min_usd": 1000, "min_liq_over_mcap": 0.03},
        "volume": {"min_24h_usd": 1000, "max_24h_usd": 4_000_000, "max_vol_over_liq": 10.0},
        "graduation": {"mode": "if_pump"},
        "holders": {"max_top10_pct": 30, "max_single_pct": 10, "min_count": 50},
        "mechanics": {"require_mint_revoked": True, "require_freeze_revoked": True,
                      "max_rugcheck_score": 1000},
        "social": {"require_any": True},
    }
    dex_ok = {
        "liquidity": {"usd": 50000}, "volume": {"h24": 100000},
        "marketCap": 1000000,
        "pairCreatedAt": (now - dt.timedelta(hours=2)).isoformat(),
        "info": {"socials": [{"type": "twitter"}]},
    }
    rc_ok = {"mintAuthority": None, "freezeAuthority": None, "score": 100,
             "topHoldersPct": 15.0, "totalHolders": 300,
             "topHolders": [{"owner": "a", "pct": 6.0}]}
    base = {"dexscreener": lambda m: dex_ok, "rugcheck": lambda m: rc_ok,
            "pump": lambda m: {"complete": True}}

    rep = safety.evaluate_token("m", rules, fetchers=base, now=now)
    check("safety all-pass", rep["verdict"] == "pass", str(rep))

    f_liquidity = dict(base); f_liquidity["dexscreener"] = lambda m: {**dex_ok, "liquidity": {"usd": 500}}
    rep2 = safety.evaluate_token("m", rules, fetchers=f_liquidity, now=now)
    check("safety liquidity veto", rep2["verdict"] == "fail"
          and any("min_liquidity" in x for x in rep2["failures"]), str(rep2["failures"]))

    f_holders = dict(base)
    f_holders["rugcheck"] = lambda m: {**rc_ok,
                                       "topHolders": [{"address": "whale", "pct": 55.0},
                                                      {"address": "b", "pct": 4.0}]}
    rep3 = safety.evaluate_token("m", rules, fetchers=f_holders, now=now)
    check("safety concentration veto", rep3["verdict"] == "fail"
          and any("max_top10" in x for x in rep3["failures"]), str(rep3["failures"]))

    f_grad = dict(base); f_grad["pump"] = lambda m: {"complete": False}
    rep4 = safety.evaluate_token("m", rules, fetchers=f_grad, now=now)
    check("safety graduation veto", rep4["verdict"] == "fail", str(rep4["failures"]))

    f_nopump = dict(base); f_nopump["pump"] = lambda m: None
    rep5 = safety.evaluate_token("m", rules, fetchers=f_nopump, now=now)
    grad_row = next((r for r in rep5["results"] if r["rule"] == "graduation"),
                    {"status": "?"})
    check("safety non-pump = na, verdict pass",
          grad_row["status"] == "na" and rep5["verdict"] == "pass",
          f"{grad_row} / {rep5['verdict']}")

    # critical rule with NO data = no trade (unverified critical)
    f_nodex = dict(base); f_nodex["dexscreener"] = lambda m: None
    rep6 = safety.evaluate_token("m", rules, fetchers=f_nodex, now=now)
    check("safety unverified critical fails",
          rep6["verdict"] == "fail" and "min_liquidity_usd" in rep6["unverified_critical"],
          str(rep6))

    check("safety disabled verdict",
          safety.evaluate_token("m", {"enabled": False}, fetchers=base, now=now)["verdict"]
          == "disabled")

    # 19) scout agent: JSON extraction, dossier math, disabled config (no network)
    import os
    import time

    from . import agent as agent_mod

    nested = '{"verdict": "take", "conviction": 72, "size_mult": 0.6, "reasons": ["a } brace { inside", "b"]}'
    check("agent extract_json nested braces",
          agent_mod.extract_json("```json\n" + nested + "\n```")["size_mult"] == 0.6)
    try:
        agent_mod.extract_json("no json here")
        check("agent extract_json rejects junk", False)
    except ValueError:
        check("agent extract_json rejects junk", True)

    fake_row = {
        "network": "solana", "mint": "x", "symbol": "TST", "name": "Test",
        "pool": "p", "pool_created_at": now.isoformat(), "price_usd": 0.01,
        "liquidity_usd": 50000.0, "fdv_usd": None, "market_cap_usd": None,
        "vol24_usd": 200000.0, "vol6_usd": 50000.0, "vol1_usd": 8000.0,
        "chg_h24_pct": 40.0, "chg_h1_pct": -2.0,
        "buys24": 900, "sells24": 600, "traders24": 300,
    }
    d = agent_mod.build_dossier(fake_row, rep, rules)
    check("agent dossier vol/liq", d["vol_over_liq"] == 4.0, str(d["vol_over_liq"]))
    check("agent dossier buy/sell", d["buy_sell_ratio"] == 1.5, str(d["buy_sell_ratio"]))
    check("agent dossier safety verdict", d["safety"]["verdict"] == "pass")

    # FOMO-board row: no liq/vol/age of its own — safety's REAL measurements
    # must fill the dossier (the assessor never sees zeros for a passed coin)
    board_row = dict(fake_row, liquidity_usd=0.0, vol24_usd=0.0,
                     pool_created_at=None, fomo_board_rank=1)
    rep_board = {"verdict": "pass", "failures": [], "results": [
        {"rule": "min_liquidity_usd", "value": 76000, "status": "pass",
         "source": "dex", "need": None},
        {"rule": "min_24h_usd", "value": 350000, "status": "pass",
         "source": "dex", "need": None},
        {"rule": "age_min", "value": 2730, "status": "pass",
         "source": "dex", "need": None},
    ]}
    db2 = agent_mod.build_dossier(board_row, rep_board, rules)
    check("agent board dossier fills from safety",
          db2["liquidity_usd"] == 76000 and db2["vol24_usd"] == 350000
          and db2["age_hours"] == 45.5 and db2["vol_over_liq"] == 4.61,
          str(db2))

    # board-only row (no Gecko merge): gaps must be DECLARED, not zeroed
    pure_board = dict(fake_row, liquidity_usd=0.0, vol24_usd=0.0, vol6_usd=0.0,
                      vol1_usd=0.0, pool_created_at=None, fomo_board_rank=4,
                      buys24=0, sells24=0, traders24=0, chg_h1_pct=0.0)
    db3 = agent_mod.build_dossier(pure_board, rep_board, rules)
    check("agent data_gaps declared",
          db3["data_gaps"] is not None
          and "buys_sells_traders" in db3["data_gaps"]
          and "short_window_volume" in db3["data_gaps"]
          and "age" not in db3["data_gaps"],  # age recovered from safety
          str(db3["data_gaps"]))
    check("agent gecko row carries no gaps",
          d.get("data_gaps") is None, str(d.get("data_gaps")))

    with tempfile.TemporaryDirectory() as td:
        cfg0 = agent_mod.load_cfg(pathlib.Path(td))
        check("agent cfg defaults",
              cfg0["enabled"] is True and cfg0["max_assess"] == 3
              and cfg0["networks"] == ["solana"], str(cfg0))
        # disabled explicitly → no events, no network, no LLM
        (pathlib.Path(td) / "agent.yaml").write_text("enabled: false\n")
        events2, st2 = agent_mod.run_once(pathlib.Path(td), pathlib.Path(td))
        check("agent honors enabled:false",
              st2 == {"enabled": False} and events2 == [], f"{st2} {events2}")
        # single-flight lock: held → skip; stale → take over; released → free
        lock = agent_mod._acquire_lock(pathlib.Path(td))
        check("agent lock acquired", lock is not None)
        check("agent lock blocks second pass",
              agent_mod._acquire_lock(pathlib.Path(td)) is None)
        os.utime(lock, (time.time() - 5000, time.time() - 5000))
        lock2 = agent_mod._acquire_lock(pathlib.Path(td))
        check("agent stale lock taken over", lock2 is not None)
        if lock2:
            lock2.unlink()

    # 19b) social layer: pure logic only (network paths are TTL-cached live)
    from . import social as social_mod

    follows = [
        {"handle": "hot", "pnl24h": 500, "volume_usd": 1000, "private": False},
        {"handle": "cold", "pnl24h": -50, "volume_usd": 9e9, "private": False},
        {"handle": "hidden", "pnl24h": 99, "volume_usd": 1, "private": True},
    ]
    top = social_mod.rank_follows(follows, 2)
    check("social ranks profitable first",
          top[0] == "hot" and "hidden" not in top, str(top))

    sctx = {"followed": {"mintA": [
                {"handle": "hot", "status": "open"},
                {"handle": "cold", "status": "closed",
                 "closed_at": (dt.datetime.now(dt.timezone.utc)
                               - dt.timedelta(hours=5)).isoformat()},
                {"handle": "old", "status": "closed",
                 "closed_at": (dt.datetime.now(dt.timezone.utc)
                               - dt.timedelta(days=3)).isoformat()}],
            "mintB": []},
            "trending_rank": {"mintA": 3}}
    sf = social_mod.social_fields("mintA", sctx)
    check("social follows open/exited fields",
          sf["followed_open_by"] == ["hot"]
          and sf["followed_exited_24h_by"] == ["cold"]
          and sf["fomo_trending_rank"] == 3, str(sf))
    check("social absent mint neutral",
          social_mod.social_fields("mintX", sctx) == {
              "followed_open_by": [], "followed_exited_24h_by": [],
              "fomo_trending_rank": None})

    # 20) verdict outcomes: dedup, window, forward returns, summarize
    #     (injected prices — zero network)
    import json as _json

    from . import outcome as oc

    rows = [
        {"mint": "A", "symbol": "AAA", "status": "assessed_watch",
         "ts_unix": 1000, "price_usd": 10.0},
        {"mint": "A", "symbol": "AAA", "status": "assessed_take",  # newer wins
         "ts_unix": 2000, "price_usd": 10.0, "assessment": {"size_mult": 0.4}},
        {"mint": "B", "symbol": "BBB", "status": "safety_fail",
         "ts_unix": 1500, "price_usd": 5.0,
         "dossier": {"failures": ["min_liquidity_usd", "min_24h_usd"]}},
    ]
    with tempfile.TemporaryDirectory() as td:
        p = pathlib.Path(td) / "c.jsonl"
        p.write_text("\n".join(_json.dumps(r) for r in rows) + "\nnot json\n")
        got = oc.load_candidates(p, hours=1e9)
        check("outcomes dedup latest-per-mint",
              len(got) == 2 and got[0]["mint"] == "A"
              and got[0]["status"] == "assessed_take", str([(r['mint'], r['status']) for r in got]))
        check("outcomes window filters old",
              oc.load_candidates(p, hours=0.0) == [], str(oc.load_candidates(p, hours=0.0)))

    prices = {"A": 12.0, "B": None}
    recs = oc.compute([rows[1], rows[2]], lambda m: prices.get(m))
    check("outcomes forward return",
          recs[0]["ret_pct"] == 20.0 and recs[0]["verdict"] == "take"
          and recs[1]["ret_pct"] is None and recs[1]["verdict"] == "safety",
          str(recs))
    # newest computed_at wins (fresh run beats an older prior snapshot)
    for r in recs:
        r["computed_at"] = 3
    summ = oc.summarize(recs + [{"mint": "A", "verdict": "take",
                                 "ret_pct": -5.0, "computed_at": 2}])
    check("outcomes summarize latest + mean",
          summ["take"]["n"] == 1 and summ["take"]["mean"] == 20.0
          and summ["safety"]["n"] == 0, str(summ))
    check("outcomes veto breakdown",
          oc.veto_breakdown([rows[2]]) ==
          [("min_liquidity_usd", 1), ("min_24h_usd", 1)],
          str(oc.veto_breakdown([rows[2]])))
    check("outcomes summary text",
          "take: n=1" in oc.format_summary(summ, 2),
          oc.format_summary(summ, 2))

    # 21) trade-volume knobs: posture, candidate-state read, priority tiers
    sys_sel = agent_mod.assess_system("selective")
    sys_bal = agent_mod.assess_system("balanced")
    check("posture swaps stance, keeps fences",
          "genuinely compelling" in sys_sel and "default for a CLEAN" in sys_bal
          and sys_sel is not sys_bal
          and all(x in sys_bal for x in ("gate's absolute cap always wins",
                                         "JSON ONLY", "data_gaps",
                                         "followed_open_by")),
          "posture build broken")
    check("posture unknown falls back safe",
          agent_mod.assess_system("yolo") == sys_sel)

    with tempfile.TemporaryDirectory() as td:
        p = pathlib.Path(td) / "c.jsonl"
        p.write_text("\n".join([
            _json.dumps({"mint": "W", "status": "assessed_watch",
                         "ts_unix": 100, "assessment": {"conviction": 61}}),
            _json.dumps({"mint": "W", "status": "assessed_take",  # newer wins
                         "ts_unix": 200, "assessment": {"conviction": 70}}),
            _json.dumps({"mint": "F", "status": "safety_fail", "ts_unix": 150}),
        ]) + "\n")
        latest, fails = agent_mod._read_candidate_state(p)
        check("candidate state latest + fails",
              latest["W"]["status"] == "assessed_take" and fails == {"F": 150.0},
              f"{latest.get('W', {}).get('status')} {fails}")
    check("tier: watch promotes first",
          agent_mod._tier({"status": "assessed_watch",
                           "assessment": {"conviction": 80}}) == (0, -80.0)
          and agent_mod._tier(None)[0] == 1
          and agent_mod._tier({"status": "assessed_reject",
                               "assessment": {}})[0] == 2,
          str(agent_mod._tier({"status": "assessed_watch",
                               "assessment": {"conviction": 80}})))

    # 23) decision model: ex-ante features, utility labels, train+calibrate
    from . import decision as dm

    rng = np.random.default_rng(7)
    n_syn = 3000
    idx_syn = pd.date_range("2024-01-01", periods=n_syn, freq="h", tz="UTC")
    drift = np.where(np.arange(n_syn) < 1500, 0.0006, -0.0004)
    closes_syn = pd.Series(
        100.0 * np.cumprod(1.0 + drift + 0.003 * rng.standard_normal(n_syn)),
        index=idx_syn)
    vols_syn = pd.Series(1000.0 + 200.0 * rng.random(n_syn), index=idx_syn)

    # no-lookahead: perturb the FUTURE → features up to the cut unchanged
    f1 = dm.features(closes_syn, vols_syn)
    c2 = closes_syn.copy()
    c2.iloc[2000:] *= 1.5
    f2 = dm.features(c2, vols_syn)
    check("decision features ex-ante",
          f1.iloc[:2000].equals(f2.iloc[:2000]),
          "future perturbation leaked into past features")

    # utility labels: flat → never clears costs; a +1% jump at the horizon
    # from the decision bar → clears the 30bps floor
    flat = pd.Series([100.0] * 40,
                     index=pd.date_range("2024-01-01", periods=40,
                                         freq="h", tz="UTC"))
    y_flat, _ = dm.labels(flat, horizon=2, cost=0.003)
    check("decision label: no edge → 0", int(y_flat.iloc[10]) == 0,
          str(y_flat.iloc[10]))
    jumped = flat.copy()
    jumped.iloc[12] = 101.0
    y_j, _ = dm.labels(jumped, horizon=2, cost=0.003)
    check("decision label: cleared cost → 1", int(y_j.iloc[10]) == 1,
          str(y_j.iloc[10]))

    # regime features: same-day join + publication lag (no lookahead)
    reg = pd.DataFrame({"date": ["2024-01-01", "2024-01-02"],
                        "US10Y": [4.0, 4.1],
                        "US.core_inflation_rate": [3.0, 3.1],
                        "days_to_event": [5, 4], "event_today": [0, 0]})
    idx2 = pd.date_range("2024-01-01 00:00", periods=48, freq="h", tz="UTC")
    c2 = pd.Series(100.0, index=idx2)
    v2 = pd.Series(1000.0, index=idx2)
    fr = dm.features(c2, v2, regime=reg)
    check("decision regime same-day join",
          fr.loc["2024-01-01 05:00", "r_US10Y"] == 4.0
          and fr.loc["2024-01-02 05:00", "r_US10Y"] == 4.1
          and fr.loc["2024-01-01 05:00", "r_days_to_event"] == 5,
          str(fr.loc[["2024-01-01 05:00", "2024-01-02 05:00"],
                     ["r_US10Y", "r_days_to_event"]]))
    check("decision cpi publication lag blocks leak",
          fr["r_US.core_inflation_rate"].isna().all(),
          "lagged survey data must not appear before it is published")
    fb = dm.features(c2, v2)
    check("decision features backward compatible",
          "r_US10Y" not in fb.columns, str(list(fb.columns)[-3:]))

    # train + isotonic-calibrate offline (seconds, no network)
    df_syn = pd.DataFrame({"close": closes_syn, "volume": vols_syn})
    rep = dm.train_pair("SYN/USDT", df_syn)
    check("decision trains honestly",
          rep["n"] > 1000 and 0.0 <= rep["ece_cal"] <= 1.0
          and 0.0 <= rep["auc"] <= 1.0 and rep["brier_cal"] <= 1.0,
          str({k: rep[k] for k in ("n", "auc", "ece_cal")}))
    check("decision reliability bounded",
          all(0.0 <= ph <= 1.0 and 0.0 <= emp <= 1.0
              for _, _, _, ph, emp in rep["reliability"]),
          str(rep["reliability"]))

    # save → load → predict round-trip (the Phase-2 live interface)
    with tempfile.TemporaryDirectory() as td:
        dm.save_model("SYN/USDT", rep["model"], rep["iso"], pathlib.Path(td))
        p = dm.predict("SYN/USDT", f1.iloc[1999].to_dict(),
                       out_dir=pathlib.Path(td))
        check("decision predict roundtrip", 0.0 <= p <= 1.0, str(p))

    # 24) decision layer (Laya): typed question contract + code aggregation
    from . import decision_layer as dl

    check("laya questions all typed with fixed levels",
          all(q.get("type") in ("choice", "score", "noul") and q.get("criteria")
              for q in dl.MEME_QUESTIONS.values()),
          str(list(dl.MEME_QUESTIONS)))
    check("laya question set covers the decision",
          "final_action" in dl.MEME_QUESTIONS
          and set(dl.MEME_QUESTIONS["final_action"]["criteria"])
          == {"take", "watch", "reject"}
          and "size_band" in dl.MEME_QUESTIONS,
          str(dl.MEME_QUESTIONS.get("final_action")))
    # confidence floor: a take below the floor must downgrade to watch
    low = dl.verdict_from({"final_action": {"choice": "take", "confidence": 0.40},
                           "size_band": {"choice": "full", "confidence": 0.9}},
                          min_conf=0.55)
    check("laya floor downgrades low-confidence take",
          low["verdict"] == "watch" and low["size_mult"] == 0.0,
          str(low))
    ok = dl.verdict_from({"final_action": {"choice": "take", "confidence": 0.90},
                          "size_band": {"choice": "half", "confidence": 0.8}})
    check("laya confident take keeps size map",
          ok["verdict"] == "take" and ok["size_mult"] == 0.5
          and ok["conviction"] == 90 and len(ok["reasons"]) == 2,
          str(ok))
    # missing/garbage answers must never produce a take (fail safe)
    junk = dl.verdict_from({})
    check("laya empty answers fail safe to watch",
          junk["verdict"] == "watch" and junk["size_mult"] == 0.0, str(junk))
    # fences: the model's own incoherence (major flags + take) is overridden
    vetoed = dl.verdict_from({"final_action": {"choice": "take", "confidence": 0.9},
                              "red_flags": {"choice": "major", "confidence": 0.8},
                              "size_band": {"choice": "full", "confidence": 0.9}})
    check("laya red-flag fence vetoes the model's take",
          vetoed["verdict"] == "reject" and vetoed["size_mult"] == 0.0,
          str(vetoed))
    soften = dl.verdict_from({"final_action": {"choice": "take", "confidence": 0.9},
                              "red_flags": {"choice": "minor", "confidence": 0.7}})
    check("laya minor flags downgrade take→watch",
          soften["verdict"] == "watch" and soften["size_mult"] == 0.0,
          str(soften))
    # compact state: scalars + statuses only, no raw dumps (latency lever)
    st = dl.render_state({
        "symbol": "X", "liquidity_usd": 5e4, "vol24_usd": 1e5,
        "vol_over_liq": 2.0, "age_hours": 30.0, "chg_h24_pct": 10.0,
        "chg_h1_pct": 1.0, "buy_sell_ratio": 1.2, "traders24": 500,
        "safety": {"verdict": "pass", "failures": ["f1"],
                   "checks": {"max_top10_pct": {"status": "pass",
                                                "value": 20.0}}},
        "social": {"followed_open_by": []}, "data_gaps": None,
        "rules_in_effect": {"liquidity": {"min_usd": 1000}},
    })
    check("laya state is compact scalars",
          st["safety_checks"]["max_top10_pct"] == "pass"
          and "rules_in_effect" not in st
          and "value" not in str(st.get("safety_checks"))
          and st["safety_failures"] == ["f1"],
          str(st))

    # 25) shadow mode: paired head-to-head extraction + exit votes (no network)
    from . import outcome as oc2
    from . import shadow as sh

    fake_agent = type("Fake", (), {
        "predict": lambda self, state, questions=None: {
            "answers": {
                "final_action": {"choice": "take", "confidence": 0.8},
                "size_band": {"choice": "half", "confidence": 0.7},
                "red_flags": {"choice": "none", "confidence": 0.9},
                "exit_call": {"choice": "hold", "confidence": 0.75},
            },
            "routing": {},
        }})()
    sv = dl.assess_shadow({"symbol": "T", "safety": {}}, agent=fake_agent)
    check("shadow assess via injected engine",
          sv.get("verdict") == "take" and sv.get("size_mult") == 0.5
          and sv.get("engine") == "laya-onnx", str(sv))
    ev = dl.exit_shadow({"pair": "ETH/USD", "entry_px": 100.0,
                         "now_px": 104.0, "unreal_pct": 4.0,
                         "age_hours": 6.0, "notional_usd": 25.0},
                        agent=fake_agent)
    check("shadow exit vote typed",
          ev.get("call") == "hold" and 0.0 <= ev.get("confidence", -1) <= 1.0,
          str(ev))
    broken = dl.assess_shadow({"symbol": "T"}, agent=object())  # no predict
    check("shadow fails safe to error record",
          "error" in broken and broken.get("engine") == "laya-onnx", str(broken))

    # exit state math (pure)
    stx = sh.build_exit_state({"pair": "X", "entry_px": 100.0,
                               "entry_bar_ms": 0, "notional": 25.0},
                              now_px=110.0, now_ms=7_200_000)
    check("shadow exit state math",
          stx["unreal_pct"] == 10.0 and stx["age_hours"] == 2.0, str(stx))

    # paired extraction: agreement + per-side returns (injected prices)
    rows = [
        {"symbol": "A", "mint": "A", "price_usd": 10.0,
         "assessment": {"verdict": "take"},
         "shadow_assessment": {"verdict": "take"}},
        {"symbol": "B", "mint": "B", "price_usd": 10.0,
         "assessment": {"verdict": "take"},
         "shadow_assessment": {"verdict": "reject"}},
        {"symbol": "C", "mint": "C", "price_usd": 10.0,
         "assessment": {"verdict": "watch"},
         "shadow_assessment": {"error": "boom"}},
    ]
    srecs = oc2.shadow_records(rows, lambda m: {"A": 11.0, "B": 9.0}.get(m))
    check("shadow pairing extracts both-sided rows",
          len(srecs) == 2 and srecs[0]["agree"] and not srecs[1]["agree"]
          and srecs[0]["ret_pct"] == 10.0 and srecs[1]["ret_pct"] == -10.0,
          str(srecs))
    line = oc2.format_shadow(srecs, {"EXIT": 3, "HOLD": 7})
    check("shadow report line",
          "2/2" not in line and "agreement" in line and "EXIT 3" in line,
          line)

    # 26) world-knowledge read (System 2 → System 1 state) + hybrid fences
    w = dl.world_read({"symbol": "X", "safety": {}}, completion=lambda s, u, t: (
        '{"crowd": "chasing", "narrative": "strong", '
        '"archetype_flags": ["cult-community", "fresh-launch"], '
        '"novelty": "unusual", "one_line": "a community coin with a loud crowd"}'))
    check("world read parses typed fields",
          w and w["crowd"] == "chasing" and w["novelty"] == "unusual"
          and len(w["archetype_flags"]) == 2, str(w))
    w2 = dl.world_read({"symbol": "X"}, completion=lambda s, u, t:
                       '{"crowd":"BANANA","narrative":7,"archetype_flags":"x"}')
    check("world read clamps bad enums",
          w2 and w2["crowd"] == "steady" and w2["narrative"] == "none"
          and w2["archetype_flags"] == [], str(w2))
    check("world read fails safe on garbage",
          dl.world_read({"symbol": "X"},
                        completion=lambda s, u, t: "not json at all") is None)
    hard = dl.assess_shadow(
        {"symbol": "X", "safety": {}}, agent=fake_agent,
        world_completion=lambda s, u, t:
        '{"crowd":"early","narrative":"strong","archetype_flags":["known-scam"],"novelty":"routine","one_line":"x"}')
    check("world hard flag vetoes Laya's take",
          hard.get("verdict") == "reject" and hard.get("size_mult") == 0.0
          and "hard flag" in (hard.get("reasons") or ["nope"])[0], str(hard))
    chase = dl.assess_shadow(
        {"symbol": "X", "safety": {}}, agent=fake_agent,
        world_completion=lambda s, u, t:
        '{"crowd":"chasing","narrative":"weak","archetype_flags":[],"novelty":"routine","one_line":"x"}')
    check("chasing crowd caps take at watch",
          chase.get("verdict") == "watch" and chase.get("size_mult") == 0.0
          and chase.get("world", {}).get("crowd") == "chasing", str(chase))

    # 27) LSE integration: pure feature math + cache + key (no network)
    from . import lse as lse_mod

    check("lse row parsing tolerant of key drift",
          lse_mod._row_date({"date": "2026-01-02"}) == "2026-01-02"
          and lse_mod._row_value({"value": "1.5"}) == 1.5
          and lse_mod._row_value({"foo": 1}) is None)
    feats = lse_mod.build_regime_features(
        {"US10Y": [{"date": "2026-01-01", "value": 4.0},
                   {"date": "2026-01-05", "value": 4.2}]},
        [{"date": "2026-01-10"}],
        ["2026-01-01", "2026-01-03", "2026-01-10"])
    check("lse regime ffill + event proximity",
          feats[1]["US10Y"] == 4.0 and feats[2]["US10Y"] == 4.2
          and feats[0]["days_to_event"] == 9 and feats[2]["event_today"] == 1,
          str(feats))
    d = lse_mod.crosscheck_diff([100.0, 100.0], [100.0, 101.0])
    check("lse crosscheck deviation math",
          d["n"] == 2 and abs(d["mean_pct"] - 0.495) < 0.01, str(d))
    check("lse crosscheck empty safe",
          lse_mod.crosscheck_diff([], []) == {"n": 0})
    check("lse timeframe map",
          lse_mod._tf_minutes("4h") == 240 and lse_mod._tf_minutes("1d") == 1440)
    os.environ["LSE_API_KEY"] = "lse_test_x"
    try:
        check("lse key from env", lse_mod._key() == "lse_test_x")
    finally:
        del os.environ["LSE_API_KEY"]
    # dashboard Settings store (keys.py): env wins, store is the fallback
    import json

    from . import keys as keys_mod
    saved_tk = os.environ.pop("ATHENA_TEST_KEY", None)
    saved_kf = os.environ.get("ATHENA_KEYS_FILE")
    try:
        with tempfile.TemporaryDirectory() as td:
            kf = pathlib.Path(td) / "keys.json"
            kf.write_text(json.dumps({"ATHENA_TEST_KEY": "from_settings"}))
            os.environ["ATHENA_KEYS_FILE"] = str(kf)
            check("keys: settings-store value",
                  keys_mod.key("ATHENA_TEST_KEY") == "from_settings")
            os.environ["ATHENA_TEST_KEY"] = "from_env"
            check("keys: store overrides env (UI must take effect)",
                  keys_mod.key("ATHENA_TEST_KEY") == "from_settings")
            del os.environ["ATHENA_TEST_KEY"]
            kf.unlink()
            os.environ["ATHENA_TEST_KEY"] = "from_env"
            check("keys: env used when store lacks key",
                  keys_mod.key("ATHENA_TEST_KEY") == "from_env")
            del os.environ["ATHENA_TEST_KEY"]
            check("keys: missing → empty",
                  keys_mod.key("ATHENA_TEST_KEY") == "")
    finally:
        if saved_tk is not None:
            os.environ["ATHENA_TEST_KEY"] = saved_tk
        if saved_kf is not None:
            os.environ["ATHENA_KEYS_FILE"] = saved_kf
        else:
            os.environ.pop("ATHENA_KEYS_FILE", None)
    with tempfile.TemporaryDirectory() as td:
        calls: list = []

        def builder():
            calls.append(1)
            return {"x": len(calls)}

        r1 = lse_mod._cached("t", builder, root=pathlib.Path(td), ttl=9999)
        r2 = lse_mod._cached("t", builder, root=pathlib.Path(td), ttl=9999)
        check("lse cache ttl prevents refetch",
              r1 == r2 and len(calls) == 1, str(calls))

    # 28) world cache (Laya efficiency) + ensemble policy (registered rules)
    wcalls: list = []

    def fake_world(system, user, temp):
        wcalls.append(1)
        return ('{"crowd": "early", "narrative": "strong", '
                '"archetype_flags": [], "novelty": "routine", "one_line": "x"}')

    with tempfile.TemporaryDirectory() as td:
        cp = str(pathlib.Path(td) / "world.json")
        d1 = {"mint": "MINTA", "symbol": "A", "safety": {}}
        w1 = dl.world_read(d1, completion=fake_world, cache_path=cp)
        w2 = dl.world_read(d1, completion=fake_world, cache_path=cp)
        check("world cache prevents repeat mimo calls",
              w1 is not None and w2 == w1 and len(wcalls) == 1, str(wcalls))
        blob = _json.loads(pathlib.Path(cp).read_text())
        blob["MINTA"]["ts"] = time.time() - (dl.WORLD_TTL_HOURS + 1) * 3600
        pathlib.Path(cp).write_text(_json.dumps(blob))
        dl.world_read(d1, completion=fake_world, cache_path=cp)
        check("world cache ttl expiry refetches", len(wcalls) == 2, str(wcalls))
        w3 = dl.world_read({"symbol": "B"}, completion=fake_world, cache_path=cp)
        check("world cache mintless always fetches",
              w3 is not None and len(wcalls) == 3, str(wcalls))

    L_take = {"verdict": "take", "conviction": 80, "size_mult": 0.8,
              "reasons": ["l1"]}
    M_take = {"verdict": "take", "conviction": 60, "size_mult": 0.5}
    both = dl.combine(L_take, M_take)
    check("ensemble: take needs both, min conviction/size",
          both["verdict"] == "take" and both["conviction"] == 60
          and both["size_mult"] == 0.5, str(both))
    check("ensemble: reject dominates either side",
          dl.combine(L_take, {"verdict": "reject", "conviction": 90})["verdict"] == "reject"
          and dl.combine({"verdict": "reject", "conviction": 40},
                         M_take)["verdict"] == "reject")
    solo = dl.combine(L_take, None)
    check("ensemble: mimo absent never takes",
          solo["verdict"] == "watch" and solo["size_mult"] == 0.0, str(solo))
    weak = dl.combine({"verdict": "take", "conviction": 40,
                       "size_mult": 0.8, "reasons": []},
                      {"verdict": "take", "conviction": 50, "size_mult": 0.5})
    check("ensemble: confidence floor downgrades",
          weak["verdict"] == "watch" and weak["size_mult"] == 0.0, str(weak))
    check("ensemble: disagreement → watch",
          dl.combine(L_take, {"verdict": "watch", "conviction": 55,
                              "size_mult": 0.4})["verdict"] == "watch")

    # 29) shadow exit outcomes: vote-time anchor → forward return (pure db)
    import sqlite3 as _sq

    with tempfile.TemporaryDirectory() as td:
        tdp = pathlib.Path(td)
        (tdp / "copy").mkdir()
        now_ts = int(time.time())
        (tdp / "copy" / "shadow_exits.jsonl").write_text(
            _json.dumps({"ts_unix": now_ts, "cfg_id": "meme-X", "pair": "P",
                         "now_px": 100.0, "call": "exit", "confidence": 0.6}) + "\n"
            + _json.dumps({"ts_unix": now_ts, "cfg_id": "meme-Y", "pair": "P",
                           "now_px": 100.0, "call": "hold",
                           "confidence": 0.7}) + "\n")
        conn = _sq.connect(tdp / "bars.db")
        conn.execute("CREATE TABLE bars (pair TEXT, interval INT, time INT, "
                     "open REAL, high REAL, low REAL, close REAL, volume REAL)")
        conn.execute("INSERT INTO bars VALUES ('P', 60, 1000, 90, 95, 85, 110, 1)")
        conn.commit()
        conn.close()
        recs = oc.shadow_exit_outcomes(tdp, hours=24)
        check("shadow exit outcome join",
              len(recs) == 2 and all(r["ret_pct"] == 10.0 for r in recs)
              and {r["call"] for r in recs} == {"exit", "hold"}, str(recs))
        line = oc.format_exit_outcomes(recs)
        check("shadow exit outcome line",
              "EXIT votes" in line and "10.0%" in line and "HOLD" in line,
              line)
        check("shadow exit outcomes empty safe",
              oc.format_exit_outcomes([])
              == "shadow exit outcomes: no priced votes yet")

    # 30) RWA lane: scale-agnostic peg + z verdicts (pure math)
    from . import rwa as rwa_mod

    base = [100.0 + i * 0.1 for i in range(40)]
    tok1 = list(base)
    tok1[39] = base[39] * 1.06          # rich NOW (one outlier)
    r1 = rwa_mod.peg_norm(tok1, base)
    check("rwa peg normalization",
          r1["n"] == 40 and abs(r1["peg_ratio"] - 1.0) < 0.02
          and r1["dev_now_pct"] > 3.0, str(r1))
    r2 = rwa_mod.peg_norm([u * 100 for u in base], base)
    check("rwa peg scale-invariant (1:100 tokens)",
          abs(r2["peg_ratio"] - 100.0) < 1.0, str(r2))
    check("rwa z-score verdicts",
          rwa_mod.verdict_from_z(2.5).startswith("token-rich")
          and rwa_mod.verdict_from_z(-2.5).startswith("token-cheap")
          and rwa_mod.verdict_from_z(0.1) == "at peg (normal)"
          and rwa_mod.verdict_from_z(None) == "insufficient-data")
    thin = rwa_mod.peg_norm([1.0], [1.0])
    check("rwa thin data refused",
          "n" in thin and "z" not in thin, str(thin))
    check("rwa ticker → underlying (xStocks convention)",
          rwa_mod.underlying_of("NVDAx") == "NVDA"
          and rwa_mod.underlying_of("SPYx") == "SPY"
          and rwa_mod.underlying_of("BRK.B") == "BRK.B"
          and rwa_mod.underlying_of("MSFT") == "MSFT")
    tight = {"aligned": 60, "dev_max_pct": 0.6, "dev_min_pct": -0.7}
    wide = {"aligned": 60, "dev_max_pct": 9.0, "dev_min_pct": -7.0}
    thinr = {"aligned": 10, "dev_max_pct": 0.5, "dev_min_pct": -0.5}
    check("rwa reliability filter (band + evidence)",
          rwa_mod.reliable(tight) and not rwa_mod.reliable(wide)
          and not rwa_mod.reliable(thinr), str(tight))
    check("rwa universe ranks by activity",
          rwa_mod.top_universe([{"symbol": "LOW", "ticks": 5},
                                {"symbol": "HI", "ticks": 900},
                                {"symbol": "MID", "ticks": 100}], 2)
          == ["HI", "MID"])

    if failures:
        print(f"selftest: {len(failures)} FAILED ({failures})")
        return 1
    print("selftest: all passed")
    return 0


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
