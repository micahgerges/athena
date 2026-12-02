# Athena — Design Document v0.1

Living document. Major adjustments expected and welcome; update this file when
decisions change so it stays the single source of truth.

## 1. Summary

Athena is a portable, self-improving crypto trading harness: a deterministic
Rust core that forecasts with a pluggable model roster (Kronos + friends),
decides in code, enforces a hard risk gate no model can override, executes
through swap-in venue adapters, and improves itself nightly through a bounded
reflection loop with an append-only evidence ledger. An LLM (opencode API)
provides reasoning, learning, and conversation — never execution. Capital starts
at $50 after paper trading proves readiness; state lives in one directory that
survives a USB move.

## 2. Design principles

1. **Models propose, code decides.** The LLM can veto/reduce with reasons; it
   can never size, place, or approve an order. Its reasoning happens *inside a
   fence* (propose-intent / halt / reduce) whose boundary is code, with raw
   exchange credentials never reaching it.
2. **Look-ahead is inexpressible, not discouraged.** Leakage prevention lives
   in the type system, single evaluation entry point, and trial ledger.
3. **The risk gate is math.** Independent of model state and LLM availability.
   Kill switch never auto-rearms.
4. **Every number has provenance.** Each trade records its full input set →
   replayable. Each strategy version is a config hash + evidence row.
5. **Modularity is a contract.** New model/venue/strategy = one trait impl +
   one config entry. No core edits.
6. **Portability by construction.** One directory, three recovery channels
   (git / restic / secrets), reconcile-with-exchange before any order after
   resume.
7. **The loop cannot grade itself.** Evaluation code lives outside the agent's
   write path; the agent proposes config diffs, never promotes itself silently.

## 3. Architecture

```
DATA PLANE (bars→Parquet, book, funding, on-chain, fomo feed, news)
    │ immutable, point-in-time
    ▼
SIGNAL PRODUCERS (plugins, individually benched)
    Kronos path/vol/rank · Chronos-2 ranges · LightGBM direction ·
    baselines EWMA/HAR/momentum (the bar) · sentiment · copy-signal scorecards
    ▼ structured numeric signals per bar
DECISION ENGINE (deterministic)
    score = Σ wᵢ·confᵢ·signᵢ / Σ wᵢ,  wᵢ = trailing walk-forward IC per regime
    triggers → LLM arbitration (disagreement | regime flip | new asset class)
    ▼ OrderIntent
RISK GATE (pure code — hard veto)
    sizing (fixed-fractional ∧ ¼Kelly ∧ ATR) · caps · daily breaker ·
    kill switch · liquidity/honeypot · fee+slippage+MEV reserve
    ▼
EXECUTOR (venue adapters: CEX · Jupiter/GMX DEX · reconcile on boot)
    ▼
PERSISTENCE: state.db (journal) + audit JSONL + Parquet + config + models  ← brain
    ▼ nightly
SELF-IMPROVEMENT LOOP
    reflect → distill ≤10 rules → propose config diff → trial-ledger eval
    (walk-forward, DSR, cost curve, single-use holdout) → shadow → canary → promote
```

Cadence: bar-close driven (1h primary) · copy-feed event-driven · nightly
reflection cron · 30s heartbeat · reconciliation on every boot.

## 4. What executes the decisions? (No model.)

The **Decision Engine** — Rust code — aggregates model outputs. Models vote;
code computes. The Risk Gate can veto anything. The LLM may reduce or veto
*with reasons* but never sizes or executes. If every LLM goes offline, trading
continues under deterministic rules; if data feeds are stale, new orders halt.
The Executor is the only component that touches an exchange.

Why not an agentic executor: order placement is an irreversible, money-touching
act where improvisation = loss; deterministic execution makes replay = truth;
order paths can't wait on token generation. Judgment belongs *around*
execution (arbitration before, reflection after, exception escalation that may
only retry/halt/flatten/escalate-to-human), not inside it.

## 5. Model roster (initial)

| Role | v1 pick | Promote criterion |
|---|---|---|
| Path/vol/rank | Kronos-small→base (+ eval-mode patch) | beats EWMA/HAR + naive on our walk-forward |
| Ranges | Chronos-2 (Apache) | interval calibration (Brier/coverage) |
| Direction rank | LightGBM on our features | IC vs baselines |
| Baselines | EWMA(0.94), HAR, momentum, reversal | always on — the bar |
| Regime | 3-state HMM, filtered probs, monthly retrain | stable state stats |
| Sentiment | MIT-licensed financial sentiment encoder | adds IC to copy/news channel |
| Copy-signal | per-trader scorecard → trust weight | FomoTop leaderboard + on-chain fills |
| Reasoning/chat | opencode API workhorse; DI local fallback | not P&L-scored |

Every producer ships with a bench slot (fixed walk-forward harness, cost curve,
baseline comparison). New model → bench → promote or reject. No seat is permanent.

## 6. Risk framework ($50 live profile; paper first)

At $50 the binding constraints are concentration (20% = $10) and venue minimum
(~$5), not risk% — sizing = clamp(risk_budget ÷ (stop+costs), venue_min,
min(cap, cash)). Effective risk/trade ≈ 0.1–0.5% until equity grows.

| Parameter | Value |
|---|---|
| Risk per trade | 0.5% of equity (cap 1%), round down |
| Max spot exposure | 50% of equity |
| Per-asset (majors) | 20% of equity |
| Per-asset (memecoins, M5) | 5% AND ≤1% of pool liquidity |
| Correlated cluster (memes = 1) | ≤2% total risk |
| Total open risk Σ1R | ≤3% of equity |
| Daily loss | 3% → flatten + halt 24h (UTC reset) |
| Drawdown kill switch | 15% from HWM → flatten + disable, manual re-arm only |
| Personal stop line | −50% of lifetime funded stake → permanent halt |
| Perps (later) | ≤30% margin, isolated only, ≤3x (hard 5x) |
| Memecoin pre-buy | LP burned, mint/freeze null, top-10 <30%, pool ≥$100k |

## 7. Paper → $50 gate (evidence-based, not calendar- or count-based)

"Stop paper trading when the harness has shown it would actually profit" —
operationalized as a **pre-registered readiness score** (thresholds fixed in
`config/risk.yaml` by us; the loop cannot modify its own graduation criteria):

- walk-forward OOS net-positive across ≥2 regimes incl. ≥1 drawdown period
- Deflated Sharpe > 0 with true trial count N; PBO < 0.5
- expectancy in R > 0 net of **measured** costs, block-bootstrap CI excluding 0
- calibration sane (Brier improving, coverage sane)
- measured paper fills matching the model within declared tolerance

The harness computes this nightly and reports it; PASS unlocks the $50. The
$50→scale gate is then **live execution quality** (slippage-vs-model, rejects,
reconciliation clean), not P&L.

## 8. Self-improvement loop (bounded)

- **May propose:** declarative config diffs over a fixed vocabulary (lookback,
  horizon, threshold, producer weights, filters). Never code, never risk limits,
  never its own score.
- **Evidence protocol:** discovery / validation / single-use holdout (opens
  once, behind a receipt) · walk-forward with params frozen per segment · cost
  curve 0/5/10/20/50bps · block bootstrap · DSR with true trial count · PBO ·
  every trial (including failures) appends to the ledger · 3–5 revisions max.
- **Acceptance = conjunction of absolute gates**, never one score.
- **Anti-reward-hacking:** score is benchmark-relative (vs buy&hold AND cash)
  + multi-objective (return, drawdown, Brier, slippage-vs-model,
  rule-compliance, signal-coverage), weights fixed in advance; forbidden
  shortcuts enumerated (`zero-trade solutions fail`, `disabled checks fail`);
  grading code outside the agent's write path; audit log agent-inaccessible.
- **Reflection (nightly):** structured post-mortem (regime, skill-vs-luck,
  cost realized vs assumed, calibration, counterfactual exit) → distill ≤10
  rules with reinforcement counts → mandatory pre-flight filters.
- **Promotion:** SHADOW (≥50 signals, matches backtest fire-rate) → CANARY
  (execution metrics, not PnL) → PRODUCTION. Within pre-set bounds = auto;
  outside = alert + hold.

## 9. LLM integration

Roles by frequency: ① journal reader & explainer for the owner (MCP, read-only)
② triggered arbitrator (veto/reduce + falsification clause) ③ nightly reflector
④ weekly strategy critic ⑤ monthly adversarial "break my best hypothesis".

Rules: never in the sizing path · confidence logged as text, not used as a
probability · schema-enforced output · fallback chain workhorse API → cheap API
→ local DI model → deterministic rules-only · trigger-based invocation only
(projected ~$10–30/mo; per-bar polling forbidden).

## 10. Venues (hybrid) & fund segregation

- Majors: one reputable exchange, sub-account funded ≤2 weeks of capital,
  trade-only keys, IP-allowlisted, **withdrawal permission never**, withdrawal
  whitelist pre-set. Fiat ramp via a separate reputable KYC venue.
- Memecoins: DEX from day one (Jupiter `/build` + Helius + Jito, MEV-protected).
- No-KYC venues used: per-venue balance capped at "fine if frozen 30 days",
  separate identity cluster, never withdraw to KYC-linked addresses.
- Venue abstraction = a dead platform is a config change, not a re-architecture.
- MCP/API builds: ① fomo social-signal ② on-chain wallet-watcher ③ token-safety
  (GoPlus/honeypot.is/RugCheck + Bubblemaps holder concentration) ④ venue
  abstraction ⑤ journal/research scope.

## 11. Copy-signal ingestion (fomo = one input of many)

Followed traders → handle→wallet resolution → on-chain fill stream (Helius/GMGN)
→ per-trader scorecard (hit-rate, lead, follow-through → trust weight; priors
from FomoTop leaderboard) → Athena's own filter + conviction + full risk gate →
our venue. The leader's trade influences weights and can trigger arbitration;
it never bypasses sizing. Copy-lag is assumed and modeled — the scorecard uses
*our* measured fills, not theirs.

## 12. Portability, backup, ops

- Backup: nightly `sqlite3 state.db ".backup …"` (never `cp` a live WAL db) →
  restic (encrypted, dedup) → `restic check` + alert fail-loudly → monthly
  restore drill + `PRAGMA integrity_check`.
- USB move: stop → snapshot → copy repo+config(+secrets separately) → new
  machine `compose up` → restore → **boot = open DB → reconcile positions with
  exchange (exchange = truth) → verify kill state (tripped survives restart) →
  only then accept orders.**
- Ops: 3-tier alerting to **JARVIS's Signal channel** (signal-cli JSON-RPC,
  same thread as hermes/turn-done — 10-min cooldown, quiet hours 00–05
  owner-local, **dry-run by default**: `data/notify.live` must exist to
  actually send), kill switch 3 ways (file flag, dashboard/CLI, drawdown
  auto), rehearsed quarterly; structured JSON audit with correlation IDs
  across the order lifecycle. Web dashboard at `:7788` (read-only open,
  token-gated controls).

## 13. Roadmap

| | Deliverable | Gate |
|---|---|---|
| **M0** ✅ | repo, crates, compose, journal, risk gate + kill switch, USB restore drill | restore drill passes |
| **M0.5/0.6** ✅ | dashboard, LAN access, Signal notifier (dry-run), TradingView charts | HTTP smoke + DRY_SEND logged |
| **M1** ✅ (2026-11-30) | data plane (Binance dumps → Parquet), baselines, Kronos+Chronos+LightGBM benched, trial ledger | producer ranking known — **baselines beat all models; nobody survives 30bps at 12h; chronos_flip = DSR leader** |
| **M2** ✅ (2026-11-30) | cost-aware sweep, walk-forward + PBO + readiness, reflection loop v1 | any combo with positive exp after costs + DSR bar; reflection rules journaled — **verdict: NOT READY (correctly); PBO BTC 0.36/ETH 0.77; reflection live on mimo** |
| **M3** ✅ (2026-12-01) | paper BTC/ETH + memecoin lane, alerts, LLM conversation over journal, Scout + social layer + execution bridge (paper) | shipped |
| **M4** | $50 live, majors only | execution-quality gate → owner go/no-go |
| **M5** | scale stake → memecoin copy-mirroring lane (scout lane already paper-trading) | owner go/no-go |

## 14. Open questions

1. Majors venue: Bitget vs Bybit vs OKX (OKX has an official agent MCP) + which
   fiat-ramp venue (Kraken/Coinbase class).
2. ~~`jarvis-signal` channel~~ **RESOLVED 2026-11-29**: it's JARVIS's existing
   Signal account (signal-cli, `jarvis-opencode` network). Athena alerts reuse
   it via JSON-RPC with turn-done's flood rules; dry-run until `notify.live`.
3. Primary timeframe: 1h recommended for first validation; harness may extend
   to 5m later (owner: "the harness decides dynamically").
4. Exact fee tiers at onboarding (verify, don't trust docs).
5. ~~Owner wants the **full TradingView widget embedded**~~ **RESOLVED
   2026-12-01**: added as a chart-engine toggle (self-hosted |
   TradingView). The widget is a browser-side iframe from
   tradingview.com — the server never contacts TV; symbols come from
   `config/chart.yaml → tv_symbols` (majors only — on-chain mints have
   no exchange listing, so memes always render on the self-hosted chart
   with their Gecko candles). Drawing tools visible
   (`hide_side_toolbar: 0`).
   **Follow-up same day**: the owner dropped the Advanced Charts (full
   library) access request — it requires a company + signed agreement
   ("not worth it"). The shipped full-tools engine is therefore
   **KLineChart** (Apache-2.0, vendored, third chart mode "pro tools"):
   drawing toolbar + indicators for ALL coins on our own data, with the
   entry line drawn on the chart.
   **Second follow-up (owner: "definitely remove the advanced charts
   stuff")**: the dormant Advanced Charts stack (custom datafeed, routes,
   boot branches, vendored-runtime slot) was REMOVED entirely — three
   engines remain: self-hosted (lightweight-charts), pro tools
   (KLineChart), public TV widget (majors). Reintroducing Advanced
   Charts later = the integration commit history + a fresh access
   request.
