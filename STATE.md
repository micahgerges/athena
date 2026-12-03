# Athena — State of the System

> **⚠2026-12-03: Athena is being rebuilt (v2).** The direction and the new
> organization live in **RESTART.md** — that is the anchor document now.
> This file describes the v1 system, which keeps running until v2 swaps in
> (then it gets rewritten). Owner mandate: keep the UI/style, rebuild
> everything else; Rust-first; everything UI-manageable; four LLM job boxes
> (scout / trade / strategies / trash).

> Living document. Read this first, always. Updated2026-12-02.
> Repo: `/bulk/athena` · dashboard: `:7788` · paper account: $1,000

##0. The original goal (the anchor)

A self-improving,24/7 crypto trading harness that runs **PAPER until
the readiness gate passes**, then graduates to **$50 real, majors
only** (M4). Memes are mathematically untradeable at $50 (M5 scale).

- **The gate (unchanged, absolute):** ≥9/12 walk-forward windows +
  DSR ≥0.95, personal stop −50%. Evidence accumulates; nothing else
  moves it.
- **The risk gate (unchanged, absolute):** AI may only SHRINK risk —
  never widen it. Kill switch shares real/paper. `athena kill` stops
  everything.
- Everything else in this file exists to feed those two gates faster
  and more honestly.

##1. What is actually running right now

| loop | cadence | what it does | code |
|---|---|---|---|
| heartbeat | every30s | journal ticks, kill/pause flags, per-config bar cursors, **LLM exit review** (mimo may EXIT/HOLD only, never opens), trade alerts | `main.rs run_heartbeat` |
| **scout pass** | **every5m** | FOMO trending (hourly refresh) + followed traders' positions + Gecko pools → safety checklist (max60/pass) → mimo judgment (max6/pass,6h re-judge cooldown) + Laya shadow vote + ensemble verdict → journal | `scout.rs` spawns `agent.py` |
| paper engine | **hourly bar closes** | evaluates8 configs, runs the exit stack, simulates fills at close +15bps round-trip, marks equity | `paper.rs` |
| bars | on demand + cursors | GeckoTerminal/Kraken OHLC → `bars.db` | `bars.rs` |
| copy pipeline | manual / periodic | FomoTop scorecard + trust prior + mirror | `copy` cmd |
| notify | on events | quiet hours + cooldowns; `data/notify.live` gates LIVE | `notify.rs` |
| chat | on demand | mimo over the journal (read-only) | `chat.rs` |

**Timeframe — phase1 = HOURLY, multi-tf plumbing BUILT, selector =
registered trial.** Per DESIGN §14.3:1h is the primary timeframe for
FIRST VALIDATION; the harness extends to5m later and *decides
dynamically*. Built (2026-12-03): `config/chart.yaml → intervals:
[60,15,5]` — majors ingest hourly+15m+5m every5min while hourly stays
the trade timeframe; `paper.yaml → tf_minutes` (default60) drives the
majors' evaluation with `horizon_bars()` converting "48h" into bars so
horizons stay in HOURS at any tf (at60 it's identity — phase1
behavior unchanged); the meme/event lane stays Gecko HOURLY by design
(per-position marks use the right tf); status exposes
`trade_interval_minutes` and the chart warns whenever its feed ≠ the
trade interval. NOT built: the selector itself — picking the tf is a
registered walk-forward trial (offline evidence first, like every
other change), not a live auto-switcher. Storage was already
multi-tf (`bars` keyed by (pair, interval, time)).

**NOT running (offline/manual/parked):** bench & sweep (run by hand),
regime A/B (parked, mixed results), RWA scan (`rwa --scan`, manual),
decision-layer live wiring (parked), backups (`scripts/backup.sh`,
host-side).

##2. The funnel (measured2026-12-02)

```
1,036 candidates seen
   →960 (92%) killed by the safety checklist   ← the front door
   →  79 ever judged by the LLM
   →  50 takes (verdicts)
   →   entries: risk gate +30m take TTL +5 meme slots + fresh-take
   → today:8 exits, hourly (majors cadence)
```

**Levers that widen the POOL without touching any gate** (applied
2026-12-02): pass interval600→300s, max_scout15→60, max_assess3→6,
trending refresh6h→1h, positions top5→10 /24h→12h. The next pool
lever (NOT applied): chains beyond solana — requires a safety-
checklist review first (rugcheck is solana-specific).

##3. Money & risk (paper)

$1,000 paper · fees10bps + slippage5bps per side · risk/trade0.5% ·
max exposure50% · asset cap20% · daily breaker3% →24h halt ·
drawdown kill15% below HWM · personal stop50%. LLM exit review on.

##4. Glossary — the terminology, translated

| term | means |
|---|---|
| config / cfg_id | one trading rule set (e.g. `eth-mom20-48h-k1`) |
| mom20 | momentum producer — the walk-forward survivor (+74% pooled,8/12 windows) |
| ewma094 | EWMA runner; with `sma200` gate = +36% pooled variant |
| k (=1) | conviction threshold × trailing volatility |
| horizon | max hours a position may live |
| gate | pre-entry filter (`sma200` or `none`) |
| assessed_take / watch / reject | the LLM's verdict on a candidate |
| safety_fail / veto | checklist rejection (rug, liquidity, holders…) |
| size_mult | LLM sizing scale0..1 (shrinks size only) |
| take | scout-approved meme entry; TTL30min, needs a FRESH take to re-enter |
| signal_flip | exit when the entry signal reverses (shown as "trend flip exit") |
| llm_exit | mimo's per-bar EXIT/HOLD review (shown as "AI exit review") |
| tp / sl / trail | take-profit / stop-loss / trailing stop |
| exec | an execution event (entry/exit filled on paper) |
| shadow | journal-only decisions (Laya ONNX + world-knowledge + ensemble) — never trade |
| DSR / PBO | gate statistics: deflated Sharpe ratio / probability of backtest overfit |
| walk-forward | the evidence method: rolling out-of-sample windows |
| M0.5…M5 | money milestones; M4 = $50 real, majors only |
| posture | scout judgment aggression (`balanced` = clean dossier → watch) |

The dashboard now translates the common ones inline (`say()`), but
this table is the source of truth.

##5. Lanes

- **majors** (BTC/ETH spot, hourly bars): `mom20` + `ewma094` configs
- **memecoin copy lane** (solana): scout → risk gate → Gecko hourly
  bars;5 concurrent slots,5% equity per take
- **RWA** (analysis only): xStocks peg scans (`rwa --scan`), manual
- **Library** (Strategies tab): notes + status workflow
  (idea → candidate → testing → proven → live). Status `candidate`
  = research queue; **nothing yet auto-runs trials from it** (planned:
  candidate → offline walk-forward → registered config; live wiring
  only through the normal evidence path).

##6. File map

```
crates/athena-daemon/src/
  main.rs         routes, heartbeat, bench views (slimmed by the reorg)
  auth.rs         token / sessions / login / logout / auth-gate
  secrets.rs      Settings-page API-key store (allowlisted names)
  strategies.rs   library store + handlers
  paper.rs bars.rs chat.rs notify.rs poller.rs scout.rs summary.rs
  dashboard.html  ALL dashboard UI (single page)
research/athena_research/
  agent.py        the scout (safety → assess → shadow → execute)
  selftest.py     the153-check trust suite (moved out of __main__)
  __main__.py     CLI only (thin: subcommands delegate)
  safety bars lse rwa decision decision_layer shadow bench sweep
  outcome social copy keys …   one concern per file
config/                 agent.yaml (scout), paper.yaml (configs+exits),
                        producers.yaml (roster metadata), notifications.yaml
data/                   RUNTIME ONLY (gitignored): bars.db, journal,
                        candidates, strategies, sessions, keys, weights
scripts/                backup.sh
DESIGN.md README.md WALKTHROUGH.md   historical detail — this file is
                                     what is true today
```

##7. Open decisions (owner)

1. chains beyond solana (bigger pool; needs safety review)
2. library research-pipeline build (candidate → auto offline trials)
3. regime A/B calibration (parked)
4. M4 real money: unchanged — evidence only
