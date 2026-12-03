# Athena

A portable, self-improving crypto trading **harness**: deterministic Rust core
(risk gate → decision → execution), pluggable model producers (Kronos +
baselines + LLM reasoning), append-only evidence journal, and a bounded
self-improvement loop. The LLM reasons, learns, and explains — it never executes.

> **STATE.md is the source of truth for what's true today** — goal, running
> cadence, measured funnel, glossary, file map, open decisions. The status
> block below this line is historical.

**Status (2026-12-01)** — one container runs everything: the 24/7 daemon
(dashboard, paper trading, Signal alerts, chat) **and** the research runtime
(benches, sweep, walk-forward, PBO, readiness, reflection). The **Scout**
hunts memecoin candidates autonomously (FOMO trending board + GeckoTerminal →
TokenSafety checklist → mimo judgment), the **social layer** weighs what the
owner's fomo follows are trading, and the **execution bridge** turns `take`
verdicts into risk-gated paper positions with dynamic exits. Readiness score
stays **NOT READY** (as it should) — no live money anywhere; the $50 real-money
gate (M4) opens only on registered evidence.

## Layout

```
crates/
  athena-core/      domain types (Bar, Signal, OrderIntent, Position)
  athena-risk/      THE risk gate — sizing, caps, daily breaker, kill switch
  athena-journal/   append-only SQLite event log (the audit trail)
  athena-daemon/    serve | status | pause | resume | kill | heartbeat |
                    notify | fetch-bars | paper-tick | summary | copy-poll
config/             risk, paper (+ meme lane), agent (scout + fomo), chart,
                    memecoin_rules, notifications, producers, venues,
                    watched_wallets (no secrets)
data/               THE BRAIN (backed up, never committed): state.db (journal),
                    paper.db, bars.db, universe.json, ledger.db, bench/,
                    copy/ (candidates, follows), chat/
.env                root-level secrets: dashboard token, LLM_*, HELIUS_API_KEY,
                    FOMOAPI_KEY (gitignored; .env.example = committed shape)
scripts/            backup.sh, restore-drill.sh, overnight.sh
research/           Python package (same container): research + scout + social
WALKTHROUGH.md      how the machine works, component by component
DESIGN.md           why it is built this way (non-negotiables, gates, roadmap)
```

## Quickstart

```sh
# run tests (no toolchain needed — uses Docker)
docker run --rm -v "$PWD":/src -w /src rust:1-slim cargo test --workspace -j 2

# build + run the stack (ONE service: daemon + research runtime)
docker compose up -d --build
docker compose exec athena athena status
docker compose exec athena python -m athena_research selftest   # 92 checks

# the hunter, one pass (trending → safety → LLM assess)
docker compose exec athena python -m athena_research scout

# grade the judge: forward returns per verdict class (+ --report)
docker compose exec athena python -m athena_research outcomes --hours 48

# the decision model: train the policy (state → P(action-worthwhile))
docker compose exec athena python -m athena_research decision

# dashboard — http://192.168.0.100:7788/ from any device on your LAN
# (read-only open; pause/resume/kill buttons need the token from
#  .env — the browser prompts once)
curl http://192.168.0.100:7788/api/status

# controls (CLI, any of these)
docker compose exec athena athena pause --reason "manual"
docker compose exec athena athena resume
docker compose exec athena athena kill --reason "something is wrong"   # trips KILL
docker compose exec athena athena kill --rearm                        # manual re-arm ONLY

# alerts (Signal via JARVIS's signal-cli — dry-run by default)
docker compose exec athena athena notify --message "test"    # logs DRY_SEND
# go live: touch data/notify.live   (delete = instant kill)
```

## Non-negotiables (from DESIGN.md)

1. Models propose, code decides — the LLM can veto/reduce, never size or execute.
2. The risk gate runs regardless of any model, LLM, or optimism.
3. Kill switch survives restart and **never auto-rearms**.
4. Every decision is journaled with its inputs under a correlation ID.
5. State lives in `data/` — one directory, USB-portable, restic-backed.

See [DESIGN.md](DESIGN.md) for the full design.
