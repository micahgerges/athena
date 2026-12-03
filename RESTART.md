# Athena v2 — restart blueprint (2026-12-03)

Owner mandate: **keep the UI/style, rebuild everything else.**
Labels: **[FIRM]** = stated definitively, built exactly. **[DIR]** = direction /
example — stays loose until confirmed, never hard-coded as spec.

> **Status (corrected2026-12-03, owner: "you don't have to rewrite v1,
> you can just change the stuff i wanted to be different"):** v2 lives
> **inside the existing `athena` process** — no second binary, no second
> container. New routes at `http://192.168.0.100:7788/api/{jobs,categories,sources,candidates}`
> inherit v1's `auth_gate` + sessions automatically; the three job loops
> tick in `crates/athena-daemon/src/jobs.rs`; handlers in `src/v2.rs`.
> Kept untouched: auth, sessions, bars, paper, notify, chat, dashboard
> (its look, its wiring stays until the UI port). The temporary
> `athena-api`/`athena-server` scaffolding crates were merged in and
> deleted; `athena-v2` compose service removed.

## Working rules (from the restart conversation)

- Loose ideas stay loose. Typed examples are direction, not requirements.
- Firm things are firm. No creative liberties.
- The risk gate stays absolute — AI may only shrink risk, never widen it.
- One organization, distinct boxes, everything running fits a box, nothing
  slips between them.

## Mandate [FIRM]

- **Rust-first.** Python only where it is legitimately better/faster/cleaner.
- **API-first, user-friendly.** Every rule, variable, LLM, API key, source
  and toggle is set through the API and managed from the UI.
- **LLM-driven jobs** — **REVISED 2026-12-03** (owner: "keep LLM usage
  limited to what genuinely needs that level of intelligence, bc its too
  expensive and im running on emergency credits"): LLM only at genuine
  judgment points, see **LLM policy** below. Within those points the
  original plan stands: strong model to start, engineered down.
- **Organized split** of the whole trading process, start to finish,
  including self-improvement.
- **Kept:** dashboard look (themes, fonts, layout, toggle style).
  **Gone:** everything else.

## WHAT we trade — `config/categories.yaml` (UI toggles) [FIRM]

```
stocks                 — incl. ETFs like the S&P500 · venue: Alpaca
                         INERT until the owner opens an account
                         (build what can be built; never enable)
crypto                 — venue: a good DEX, or multiple if needed
  ├─ pairs             (like Bitcoin/USD)
  └─ memecoins
```

- Subcategory toggles use the same switch style as the current settings menu.
- Everything applies equally to every category. The only differences: where
  things are **found**, where they're **traded**, which **strategies** apply.
- More categories later. Instruments start empty — scout fills them.

## HOW we trade — three jobs [FIRM] (one daemon runs all three)

```
sources (UI) ─┐
autonomous ───┼──► SCOUT ──► candidates ──► ANALYSIS/TRADE ──► gate ──► venue
search [DIR]  │        ▲                        ▲   │
              │        │                        │   └── rejected → tagged + why (in the journal)
              │   STRATEGIES ── approved ───────┘
              │        ▲   │
              │        └───┴── rejected → tagged + why (in its own record)
```

**SCOUTING** — go out and find stocks/coins worth trading.
- Searches only what's toggled on [FIRM].
- Researches — especially memecoin criteria — and decides worth-trading [FIRM].
- Pulls from data sources. Sources are **addable, visible, equal (yet judged
  by an LLM), manageable from the UI** [FIRM]. Example sources [DIR]:
  fomo.family (someone I follow bought a coin), London Strategic Edge,
  politician / large-company trading.
- Output: `core::Candidate` → trade. Scout rejections stay tagged in the
  journal — status + the judge's reasons (the rejection philosophy).

**ANALYSIS / TRADE** — reads the data (meme media included) like English:
how much, which timeframe, how long to hold, when to close, execution —
everything about the actual trade [FIRM]. Based on rules (UI), datapoints
(UI — the current models count as datapoints) and STRATEGIES output.
Every order intent passes the risk gate before execution [FIRM].

**STRATEGIES** [FIRM] —
- find strategies (UI-manageable datapoints + autonomous searching),
- test as many in parallel as possible: backtests, forward tests,
  walk-forward tests, one-variable-at-a-time tests,
- self-improvement loop: hypothesis → test → correction → new prompt → repeat,
- optimize and tune.
Approved → trade. Rejected → tagged `Rejected` + the reason in its own
record (no separate store). The loop may **never** write
`risk.yaml` / `memecoin_rules.yaml` (anti-reward-hacking, owner-owned).

**REJECTIONS — a philosophy, not a job** (revised2026-12-03, owner:
*"it should no longer be its own job, but a philosophy used in the other
jobs … the scout already has this perfectly"*): every job tags what it
rejects **as rejected, with the reason, in its own record** — the
scout's journal already does it (`assessed_reject` + the judge's
reasons; safety vetoes carry the checklist verdict), strategies will tag
`Rejected` + notes, trades carry exit reasons in the journal. The future
self-improvement loop reads those tagged records directly. Nothing is
lost; nothing is centralized; there is no trash store, panel or job.

**LLM policy — REVISED 2026-12-03** (owner: *"keep LLM usage limited to
what genuinely needs that level of intelligence, bc its too expensive and
im running on emergency credits"*): **judgment points, not LLM-per-loop.**
The three job loops are deterministic Rust; a model is invoked only at a
judgment event. Borrowed directly from v1's proven call sites:

| judgment point | borrows from v1 | cadence |
|---|---|---|
| `scout-assess` | memecoin prose assessor + source-point judging | per research pass |
| `trade-decide` | world-knowledge read → decision datapoints | per candidate/event |
| `exit-review` | `paper.rs llm_review` — may only EXIT, never open; failures = hold | per bar, open positions only |
| `reflect` | `reflect.py` — bounded digest → rules/hypotheses only, every call audited | nightly |
| `chat` | Ask Athena (`chat.rs`) | owner-driven |

**Never calls a model:** loop ticks, threshold filters
(`memecoin_rules.yaml`), the risk gate (pure math), fetches, bookkeeping,
status.

**Cost controls [FIRM] (revised2026-12-03):** a model either has a job
in the **code** or it doesn't — that shouldn't be config, it should be
code (owner; the `models.yaml` judgment-points panel + `/api/models`
were removed on exactly this principle — "right now we've got almost
nothing"). When a call site gets wired: job + model + daily budget live
together **in code**, judgments cached (never re-judge unchanged
inputs), **every call persisted for audit AND counted**, spend fails
closed (no wiring = no calls). Free cloud only.

## Manageability layer (all through API → UI) [FIRM]

| file | contents |
|---|---|
| `config/categories.yaml` | category tree + toggles |
| `config/sources.yaml` | source registry: add / edit / toggle / test |
| `config/*.yaml` (existing rules) | served through `/api/config/*` |
| `config/risk.yaml` | **owner-owned** — self-improvement can never write it |
| `config/memecoin_rules.yaml` | owner-owned thresholds |
| keys | written via UI, stored gitignored (`data/api_keys.json`, `.env`) |

Planned API surface (the only door; the UI is a client):

```
GET/PUT /api/config/{file}        allowlisted files, generic
GET/PUT /api/categories
GET/PUT /api/sources
GET     /api/jobs                 scout/trade/strategies status
POST    /api/jobs/{id}/{action}   run / pause / retry
GET     /api/candidates  /api/strategies  /api/trades
+ auth (v1 session pattern), status/events/notify as needed
```

## Code organization (cargo workspace, one process)

```
crates/
  athena-core        vocabulary (Bar/Signal/OrderIntent kept) + pipeline
                     contracts (Candidate, StrategyRecord,
                     JobStatus) + config schema
  athena-risk        KEPT UNTOUCHED — the absolute gate
  athena-journal     trade journal (kept)
  athena-scout       job box
  athena-trade       job box: analysis → decision → gate → execution
  athena-strategies  job box: find/test/tune/self-improve
  athena-llm         shared client for hardwired call sites
  athena-venues      alpaca (inert) + dex (TBD)
  athena-daemon      THE one process: v1 subsystems kept (auth, bars,
                     paper, notify, chat, dashboard) + v2 merged in —
                     routes in src/v2.rs, job loops in src/jobs.rs

research/ (python)  the ONE justified island: backtest / walk-forward /
                     sweep math (pandas ecosystem is legitimately better),
                     called by the strategies job — not spawned as
                     free-running processes the way v1 did.
```

## What dies when v2 swaps in

Python agent passes as separate processes (scout/agent/analyze/decision
schedulers), the scattered schedulers, v1's main.rs route table, the v1
paper/exit loop as-is. The dashboard's **look** survives; its wiring gets
repointed at the v2 API.

## Resolved (2026-12-03, owner)

- **Sources: "for fomo and LSE we already use them so just use those."**
  `fomo-family` → fomoapi.io social layer (`social.py`, FOMOAPI_KEY) +
  Helius wallet poller (`watched_wallets.yaml`); `london-strategic-edge`
  → `lse.py` (official SDK, LSE_API_KEY). Both slots **enabled** in
  `config/sources.yaml` with their real endpoints and keys.
- **Alpaca:** "inert until account is right" — confirmed.
- **DEX for now:** "just use whatever we were already using for paper
  trading" → Kraken for pairs, GeckoTerminal for memecoins (data +
  simulated fills), recorded in `categories.yaml`. Real-DEX choice is a
  go-live decision, not a blocker.

## Open items (NOT decided — research before building)

- **Real DEX venue** at go-live: spot swaps (Jupiter/Orca class),
  native-BTC routes (THORChain class), or perps (Hyperliquid class) —
  safety-checklist review first, same as the chain-widening review.
- **Politician/company source** candidates (capitoltrades / quiver /
  openinsider class) [DIR "maybe"] — corporate insiders already arrive
  via LSE.
- **Alpaca adapter** scope while inert: config + client, no keys, no orders.
- **Porting v1's source fetchers** (`social.py`, `lse.py`) to Rust when
  the scout loop lands — thin HTTP + TTL cache fits Rust; the documented
  budget discipline carries over.
- Auth middleware on the v2 API (reuse v1 session pattern).
- Porting the dashboard UI onto the v2 API.
