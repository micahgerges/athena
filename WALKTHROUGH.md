# Athena — Component Walkthrough

*Written for the owner, 2026-11-30. Read top-to-bottom once; after that use
it as a reference. Every section says: what it is → how it works → how to
change it. File paths are real — open them alongside this doc.*

---

## 0. The one-paragraph version

Athena is a **harness** (deterministic Rust core) with **pluggable models**
(the research package, same container) and an **LLM that reasons but never
executes**. Models
produce numbers → code combines them → a pure-math risk gate can veto
anything → a thin executor places orders (paper today, live only after the
readiness exam passes). Everything is journaled append-only; the nightly
reflection loop turns the journal into rules and hypotheses; those become
registered trials with honest statistics (Deflated Sharpe, PBO,
walk-forward). State lives in one directory — the whole brain fits on a USB.

## 1. Map

```
                    ┌── DASHBOARD (browser, :7788) ──────────────────┐
                    │ status · charts (one tab per open trade) ·     │
                    │ roster · Ask Athena · paper · event feed       │
                    │ controls (token-gated)                         │
                    └──────────────┬─────────────────────────────────┘
                                   │ HTTP API (axum, Rust daemon)
┌── ATHENA CONTAINER — ONE service (Rust + Python) ─────────────────┐
│ SCOUT + SCIENCE (Python — scheduled hunter + on-demand runs):     │
│ hunter: trending → TokenSafety → fomo social → mimo assess →      │
│ candidates.jsonl → execution bridge                               │
│ science: data plane (Kraken/Binance → Parquet) · baselines ·      │
│ bench/sweep/walkforward/analyze/pbo/readiness · reflect (LLM) ·   │
│ copy scorecard + memecoin mirror                                  │
│                     │ shares data/* with ▼                        │
│ DAEMON (Rust, 24/7):                                              │
│ heartbeat → journal + paper engine + execution bridge (take →     │
│ risk gate → Gecko hourly bars → dynamic exits) · serve →          │
│ dashboard API + chat (mimo via simurg) · risk gate (pure math) ·  │
│ kill switch · notify (Signal) · bars.db (Kraken majors + Gecko    │
│ memecoins) · Helius wallet poller (watchlist parked)              │
└────────────────────────────────────────────────────────────────────┘
```

**Rule of thumb:** Rust touches money-path state (risk, kill, paper,
journal). Python does science and hunting (data, models, statistics,
scout). LLM does reasoning (assessment, reflection, chat) and can only
READ — its verdicts queue, the gate decides.

---

## 2. The decision pipeline (where a trade comes from)

1. **Bar closes** — the data plane writes it (chart feed: Kraken → `bars.db`,
   refreshed every 5 min; research history: Binance dumps → Parquet).
2. **Signal producers** — plugins implementing `SignalProducer`
   (`research/athena_research/baselines.py`, `producers.py`): each returns a
   signed score for (pair, horizon). Baselines (ewma094, mom20, rev5, mom1)
   are literature-fixed arithmetic. Models (Kronos, Chronos, LightGBM) are
   replaceable — each has a **bench slot**: fixed walk-forward harness,
   promote/demote by measured edge, no seniority.
3. **Decision engine** (`bench.py` fusion logic; live version lands with M4)
   — weighted combination by trailing walk-forward IC; disagreement can
   trigger the LLM arbitrator (veto/reduce only, never size).
4. **Risk gate** (`crates/athena-daemon/src/paper.rs` uses it; core logic in
   `crates/athena-risk/src/lib.rs`) — see §3. **No gate = no order.**
5. **Executor** — today: simulated fills in `paper.rs`; tomorrow: venue
   adapters (`config/venues.yaml` is their stub). Only this layer ever
   talks to an exchange.

### Stage 0 — the Scout (autonomous discovery, live since 2026-12-01)

The hunter that finds what to trade, so nobody adds pairs by hand:

- **SCOUT** — three sources: FOMO's trending board (the crowd order),
  GeckoTerminal trending pools, and **new pools** (the early side —
  trending only shows coins that already ran). Candidates that failed
  the checklist skip re-vetting for `safety_fail_cooldown_mins` (faster
  passes, slots go to fresh coins).
- **RESEARCH** — each candidate runs the TokenSafety checklist
  (`memecoin_rules.yaml`): liquidity/volume/age bands, holder
  concentration, mint/freeze authority, socials. Failures are recorded
  as rejects — never judged by the LLM.
- **ASSESS** — mimo scores SAFE dossiers on a rubric →
  `take | watch | reject` + conviction + **size multiplier** (0–1; the
  risk gate's absolute cap always wins over it). The judgment, not the
  gate, decides *whether* and *how much*. **Ordering**: past WATCHes
  re-judge first (promotion lane — the likeliest takes), then
  never-judged coins, then re-judged rejects; bounded by `max_assess`.
  **Posture** (`assess_posture: selective|balanced`) is the owner's
  risk-appetite knob — it moves how often the judge says yes, never the
  gate.

Runs: `python -m athena_research scout` (manual) or automatically — the
daemon heartbeat launches a pass every `interval_secs` in a detached
thread (it can take a minute; the paper engine never waits on it).
Single-flight lock prevents double passes. Every candidate lands in
`data/copy/candidates.jsonl` (append-only dossier + verdict) and SCOUT
lines hit the journal (dashboard feed).

### Stage 0a — the social layer (what HIS people are trading)

`social.py` + `config/agent.yaml → fomo:` (fomoapi.io, FOMOAPI_KEY,
250k free credits/month, everything TTL-cached — failures never block
the hunt):

- **follows** — `GET /v2/users/princeofegypt/following` (7-day cache):
  who the owner follows, annotated by FOMO with their pnl24h/volume.
- **positions** — top-K follows by recent profit (24-h cache): their
  OPEN coins + 25 recent closes = "what my people hold and just traded".
- **trending board** — FOMO's trending tokens (6-h cache, ETag → 304
  pulls are free): "what FOMO users are trading right now". These tokens
  LEAD the candidate queue; the board spans chains, so non-Solana mints
  are filtered.

The dossier carries `followed_open_by`, `followed_exited_24h_by`,
`fomo_trending_rank`, and `data_gaps` (explicit "we lack this metric"
markers — missing data must never read as wash trading). The assessor
weighs it all: a followed holder is the strongest corroboration, a
followed seller is a warning.

### Stage 0b — the execution bridge (takes → positions)

`paper.rs` (`process_takes` → `data/universe.json` → tick):

1. **Queue** — each fresh `assessed_take` (≤ `meme.take_ttl_secs` old,
   idempotent per mint, capped at `meme.max_open`) becomes a pending
   event-entry in `data/universe.json`.
2. **Bars** — GeckoTerminal hourly candles (pool auto-resolved from the
   mint when the scout row had none) → `bars.db`, refreshed every
   heartbeat for every tracked meme.
3. **Fill** — on the next NEW bar, the entry runs the ordinary **risk
   gate** (never around it): `size_mult` (the assessor's conviction)
   scales `position_frac` down; the gate can only shrink further.
4. **Manage** — stop → tp → trail → 72h backstop + LLM review (NOT
   signal-flip: event entries were never signal-entered, so a momentum
   flip would churn them instantly — proved live). Mark-to-market
   unchanged. On exit the meme DROPS from the universe — a re-entry
   needs a fresh take. Vetoes drop it too.
5. **Watch it** — `exec`-kind journal events, the `paper.db` position
   rows, and a chart tab per open trade (mint pairs render from the same
   `/api/bars` endpoint).

Knobs: `config/paper.yaml → meme:` (max_open, sizing, exits, take TTL).

## 3. Risk gate — the part that cannot be talked into anything

File: `crates/athena-risk/src/lib.rs` (+ `config/risk.yaml`, OWNER-EDITED).

Evaluation order (first match wins):

| # | Check | Type |
|---|---|---|
| 1 | Kill switch tripped? (`data/KILL` file) | absolute veto |
| 2 | Operator paused? (`data/state.json`) | absolute veto |
| 3 | Drawdown ≥ 15% from high-water mark | veto, manual re-arm only |
| 4 | Lifetime stake down ≥ 50% (personal stop) | veto, permanent |
| 5 | Daily loss ≥ 3% of equity | veto, 24h halt |
| 6 | Notional below venue minimum / bad stop distance | veto |
| 7 | Risk-per-trade budget (0.5%: notional×stop ≤ budget) | **reduce** |
| 8 | Per-asset cap (20%) | reduce/veto |
| 9 | Total exposure cap (50%) | reduce/veto |

"Reduce" shrinks the order; it never grows it. **How to change it:**
edit `config/risk.yaml` (the loop cannot — anti-reward-hacking). Tests in
the same file's `mod tests` prove each rule; run with the workspace test cmd.

**Kill switch**: `data/KILL` JSON file. Trips via `athena kill`, dashboard
button, or drawdown. Survives restart. Re-arm is human-only
(`athena kill --rearm`) AND requires an explicit resume afterwards —
deliberate two-step. Kill also alerts Signal immediately (bypasses quiet
hours — §9).

## 4. Journal & event flow (how anything gets explained later)

- `crates/athena-daemon/src` writes every event to `data/state.db`
  (SQLite WAL, append-only): heartbeats, paper opens/closes/vetoes, pause/
  kill/rearm, summaries — each with a correlation id and full inputs.
- Research writes trials to `data/ledger.db` (`research/athena_research/
  ledger.py`): every bench/sweep/walkforward/copy run — **including
  failures** — with params, window, metrics. This is the anti-self-deception
  ledger: N (trial count) for Deflated Sharpe comes from *distinct params*,
  so re-running identical configs doesn't inflate it, but trying 18 variants
  charges 18.
- Dashboards and chat read these; neither can write to them except through
  their fixed paths.

## 5. Research — the science (`research/athena_research/`)

| Module | What it does | Key idea |
|---|---|---|
| `data.py` | Binance monthly dumps → Parquet (`download`); Kraken rolling API | immutable source files; handles the 2025 µs timestamp quirk |
| `baselines.py` | ewma094, mom20, rev5, mom1 | **the bar** — every model must beat these |
| `producers.py` | Kronos (+eval-mode fix #415), Chronos-2 (chunked), LightGBM | guarded imports: a broken model = recorded failure, never a crash |
| `backtest.py` | trade sim: next-bar-open fills, 10+5 bps/side, cost curve | accuracy ≠ money; this is where "profitable" is decided |
| `validation.py` | Deflated Sharpe with true trial count | punishes trial-spam mathematically |
| `bench.py` | shared origins, signal metrics + trade metrics + DSR per row | one row = one registered trial |
| `sweep.py` | variant grid: hold × conviction-threshold | ex-ante threshold: \|signal\| vs trailing vol |
| `walkforward.py` | frozen config × 12 contiguous windows over full history | catches window-luck (it caught ours) |
| `analyze.py` | registered-hypothesis tests (e.g., H3: does sweep DSR predict?) | pre-declared bar, honest verdict |
| `pbo.py` | CSCV Probability of Backtest Overfitting (924 splits) | "is our best config noise?" |
| `readiness.py` | DESIGN §7 gates G1–G5 → READY / NOT READY | thresholds hard-coded; the agent cannot move its graduation bar |
| `reflect.py` | nightly LLM pass: post-mortem + rules + hypotheses | reads-only; hypotheses are `proposed`, never auto-tested |
| `decision.py` | **decision model**: trained policy state → P(action-worthwhile) (LightGBM + isotonic calibration) | utility labels (net > 30bps), registered τ=0.62, temporal split, no-lookahead proven in selftest — the System-1 layer; LLM stays System 2 |
| `decision_layer.py` | **Laya** (open System-1 model, ONNX local) + mimo world-read hybrid: typed questions → verdicts, code fences | shadow mode first; confidence floor; hard world flags veto |
| `shadow.py` | shadow exit votes for every open position (journal-only) | same process as the hunt — one model load covers both shadows |
| `lse.py` | LSE Data: regime features (macro + calendar), RWA equity candles → data plane, crypto crosschecks | free 50GB plan, TTL-cached, no redistribution (gitignored) |
| `rwa.py` | tokenized-stock vs underlying peg analysis (deviation z-scores) | scale-agnostic (1:1 or1:100), session-aware inner join, analysis-only (M5 decides trading) |
| `copy.py` | FomoTop scorecard (trust prior) + memecoin mirror replay | keyless; honors KILL/pause; demo-labeled runs never count as evidence |
| `safety.py` | TokenSafety checklist (DexScreener + RugCheck + pump) | critical rule with no data = no trade (fails closed) |
| `agent.py` | the Scout: trending → safety → mimo assess → `candidates.jsonl` | fences: only SAFE dossiers reach the LLM; it judges, the gate sizes |
| `social.py` | fomo follows + their positions + FOMO trending board | TTL-cached, budget-bounded, `data_gaps` declared explicitly |
| `walkforward` gates | `none/sma100/sma200/sma4800` | regime filters; both sma200 (8-day!) and sma4800 (200-day) **failed** their declared bars — recorded |

CLI (all): `docker compose exec athena python -m athena_research <cmd>` —
`selftest · download · bench · sweep · walkforward · analyze · pbo · readiness · reflect · copy · scout · outcomes · ledger`.

### Copy intel (from fomotop.money/guide, 2026-10 edition)

Facts that shape the memecoin lane — worth knowing before you suggest changes:

- **FOMO buys are not DEX swaps.** They're signature-based and land on-chain
  as *airdrop-style transfers* — the wallet-watcher detects that transfer
  pattern via Helius balance-deltas (pattern-proof vs plain transfers);
  its watchlist (`config/watched_wallets.yaml`) is parked until wallets
  are resolved, the social layer already covers follows without them.
- **The real edge is speed**: fill ~1s after the leader, before the app's
  notification wave; it decays within ~60 seconds. Our mirror is a
  *bar-granularity strategy tester* (1-min bars for recent signals), **not**
  a latency bot — sub-second copying needs tick data + fast execution
  (later stage, with keys).
- **Exit model in use** = their documented "full-clip" variant: 100% TP at
  +30%, stop −20%, time cap 60min (their moonbag/trailer variant and
  50-second floor aren't representable on bars).
- **Trader selection**: conviction over frequency (high-frequency swingers
  bleed copiers), first-buy basis (no average-down inflation) — our trust
  prior + FomoTop's ranking already encode this.
- Their copy-ROI numbers assume exit rules — a straight mirror tests far
  worse (their words). Trust scorecard = prior, never an instruction.

## 6. The stats vocabulary (so the numbers mean something)

- **Accuracy / edge** — % of direction calls right, minus the base rate.
  ~51% is normal; the bar is the baseline, not 50%.
- **Exp(trade), net** — average return per trade after 30bps round-trip
  costs; net compounds all trades. *This* is what "profitable" means here.
- **DSR (Deflated Sharpe)** — your Sharpe corrected for how many variants
  you tried. Bar for readiness: **≥ 0.95**. Current best: ~0.45 → not ready.
- **PBO** — probability the backtest-optimal config is below-median
  out-of-sample. Current: BTC 0.36 (ambiguous), ETH 0.77 (overfit-likely).
- **Walk-forward** — frozen config replayed across 12 time windows;
  positive-window count is the consistency measure (need ≥ 9/12).
- **k (conviction threshold)** — trade only when |signal| > k × trailing
  vol. k=1.0 cut BTC/ETH trades ~4× and was the difference between
  −63% and +74% pooled on ETH.

## 7. Paper trading (live right now)

- `config/paper.yaml` — frozen configs on the **live Kraken feed** with
  simulated fills; `crates/athena-daemon/src/paper.rs` runs it every new
  hourly bar inside the heartbeat.
- Same math as the research backtest (so paper results stay comparable);
  every entry intent goes through the **real risk gate**; shares the real
  KILL and pause flag (proven: it vetoed entries while the system was
  paused from an old kill test).
- Current: 3 major configs (ETH survivor + BTC control + EWMA gate) **plus
  the memecoin lane** — scout `take` verdicts enter here through the same
  gate (§2 Stage 0b), Gecko hourly bars, dynamic exits; equity
  `data/paper.db` (positions/trades/meta). Dashboard → Paper trading section.
- **Trade report** (dashboard, under the closed-trades table): whole-history
  aggregates computed SQL-side — win rate, avg win/loss, expectancy per
  trade, profit factor, costs paid, exit mix (which exit verb fired how
  often), best/worst. The numbers behind "why is it losing".
- **What makes it graduate to real money:** the readiness score (§5), not
  time, not vibes. Real money = M4, hard-gated.

## 8. Chat ("Ask Athena")

- `crates/athena-daemon/src/chat.rs` — sessions in `data/chat/*.jsonl`
  (part of the brain); context = roster + ledger stats + rules + hypotheses
  + newest report summaries, bounded ~22k chars; model = **mimo via
  simurg** (opencode API, your directive).
- Tools: `query_trials`, `read_report` — read-only; structured tool-calls
  plus a text-form fallback parser (mimo emits the text variant). The
  strings are assembled from placeholders on purpose — literal tool markup
  in this source collides with harness parsers (cost us a session once).
- Fences are architectural: chat has no write path to trading state.
  Controls live behind the token-gated dashboard buttons only.

## 9. Notifications (Signal)

- `crates/athena-daemon/src/notify.rs` → `signal-cli` on the
  `jarvis-opencode` network — **the same Signal thread as JARVIS**.
- Flood rules (ported from the turn-done incident): 10-min cooldown,
  quiet hours 00:00–05:00 NY, dry-run unless `data/notify.live` exists.
- **Critical bypass**: kinds `kill`/`halt` skip quiet hours + cooldown —
  the one event that should wake you at 3am.
- **Trade fills** (kind `trade`): paper OPEN/CLOSE texts, sent from the
  heartbeat fire-and-forget — quiet hours + cooldown apply (an overnight
  fill waits until morning; kill/halt never do).
- `summary.rs`: daily summary at 09:00 NY (paper, readiness, kill/pause,
  trial count) — date flag written only after successful send.
- Config: `config/notifications.yaml`. Test: `athena notify --message ...`
  (add `--kind kill` to force through quiet hours).

## 10. Ops (the unglamorous part)

- **Deploy**: `docker compose up -d --build` (host rule: one heavy job at
  a time; check `free -g` first). ONE service: `athena` — the Rust daemon
  and the Python research runtime live in the same container (owner:
  2026-12-01, no sidecar); research runs via `docker compose exec athena
  python -m athena_research …`.
- **GPU windows**: the 3060 Ti belongs to DI (7/8GB). For GPU benches:
  pause llama-server → `TORCH_DEVICE=cuda` run → `/bulk/DI/serve-production.sh`.
  Never co-resident. Details: `research/README.md § GPU`.
- **udevd containment**: upstream systemd leak (#39817) re-grows RAM and
  spins CPU; caged by the drop-in (`/etc/systemd/system/systemd-udevd.service.d/
  50-memory-guard.conf`: MemoryMax 2G, MemoryHigh 1G, CPUQuota 25%) and
  flushed daily by `systemd-udevd-daily.timer` (05:30 NY). Root-cause hunt
  still open (inotify trigger).
- **Backups/portability**: `scripts/backup.sh` (WAL-safe sqlite `.backup`)
  → restic hook commented in-script → `scripts/restore-drill.sh` must pass
  before you trust any backup. Move = git clone + restore + reconcile with
  exchange before first order.
- **Secrets**: only `.env` (gitignored): dashboard token, LLM
  key/base/model. Never printed, never committed.

## 11. Data layout — "the brain"

```
data/
├── state.db        journal: every daemon event (append-only, WAL)
├── ledger.db       trials: every research run incl. failures (runs table)
├── bars.db         live hourly bars — Kraken majors + Gecko memecoins
│                   (memecoin pairs keyed by mint)
├── paper.db        paper positions/trades/meta
├── universe.json   execution bridge: queued/active scout entries + the
│                   processed-take map (idempotency)
├── agent_state.json  scout scheduler (last-run epoch)
├── state.json      pause flag, HWM (risk state)
├── KILL            kill-switch record (trips survive restart)
├── market/         research source Parquet (Binance dumps + Kraken history)
├── bench/          every report ever written (bench/sweep/walkforward/pbo/
│                   readiness/analyze/mirror + overnight.log)
├── memory/         reflections/*.json, rules.json (≤10, reinforced),
│                   hypotheses.jsonl (proposed, never auto-tested)
├── chat/           chat sessions (jsonl)
├── copy/           candidates.jsonl (scout dossiers + verdicts), follows.json,
│                   follow_positions.json, fomo_trending.json, traders.json
│                   (scorecard), signals.jsonl, mirror reports
├── summary.last    daily-summary date flag (flood control)
└── notify.log      every alert attempt (send/skip/why)

(+ notify.state / notify.live — alert routing flags)
```

Backup = this directory + `config/` + git for code — `scripts/backup.sh`
snapshots EVERY db through sqlite's online-backup API and tars the rest;
`scripts/restore-drill.sh` proves the restore (integrity + row counts).
Nothing else matters.

## 12. How to change things (recipes)

| You want to… | Do this |
|---|---|
| Tighten/loosen risk | edit `config/risk.yaml` (never the agent) |
| Add a model | impl `SignalProducer` (or Python endpoint) + row in `config/producers.yaml` → it gets a bench slot; promote by measured edge |
| Add a trading pair (chart) | `config/chart.yaml` + it auto-fetches |
| Feed a strategy/tip | translate to declarative config → registered trial (same gates as everything; failures recorded) |
| Add a copy signal | append a row to `data/copy/signals.jsonl` (schema in `copy.py`) → `copy --mirror` |
| Change paper configs | `config/paper.yaml` → heartbeat picks up next bar |
| Scout / social knobs | `config/agent.yaml` (cadence, max_scout/assess, fomo follows) |
| Memecoin lane knobs | `config/paper.yaml → meme:` (slots, sizing, exits, take TTL) |
| Alert routing | `config/notifications.yaml`; kinds table in §9 |
| Test anything | `selftest` first, then the specific command; everything lands in a ledger |

## 13. Where things stand (as of this doc, 2026-12-01)

- **M0–M3 shipped**: harness, dashboard, charts, Signal, data plane,
  benches, sweep/walkforward/PBO/readiness, reflection loop, chat with
  tools, paper trading, daily summary, copy v1 — **plus** the memecoin
  stack: Scout (§2 Stage 0), social layer (§0a), execution bridge (§0b),
  coin-name labels, single-container deployment.
- **Best config**: `ETH · mom20 · 48h · k=1.0 · no gate` (+74% pooled over
  5.8y, 8/12 windows) — **NOT READY** (needs 9/12 + DSR 0.95; PBO warns).
- **Dead ends on record**: regime gates (both), Kronos as signal (features
  only), BTC momentum/EWMA (untradeable after costs), Chronos unflipped.
- **Parked**: Helius wallet watchlist (needs resolved addresses — social
  layer covers follows meanwhile), full TradingView widget (§14 of DESIGN),
  real-money M4 (gated on readiness PASS).
- **Next**: readiness iteration via registered trials, memecoin paper
  evidence accumulation, dashboard refinement.

*Numbers change daily — check `data/bench/` and ask the dashboard chat for
the current state; this doc explains the machinery, not the score.*
