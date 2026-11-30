# Athena

A portable, self-improving crypto trading **harness**: deterministic Rust core
(risk gate → decision → execution), pluggable model producers (Kronos +
baselines + LLM reasoning), append-only evidence journal, and a bounded
self-improvement loop. The LLM reasons, learns, and explains — it never executes.

**Status: M2 in progress** — M0 (harness skeleton, risk gate, kill switch,
journal, restore drill), M0.5/0.6 (dashboard + TradingView charts + Signal
notifier), M1 (Parquet data plane, baseline suite, Kronos/Chronos/LightGBM
bench, trial ledger, producer ranking) all shipped. First cost-aware verdict:
*nobody survives 30bps round-trip at 12h yet* — chronos_flip is the DSR
leader; the variant sweep hunts combinations that survive costs.

## Layout

```
crates/
  athena-core/      domain types (Bar, Signal, OrderIntent, Position)
  athena-risk/      THE risk gate — sizing, caps, daily breaker, kill switch
  athena-journal/   append-only SQLite event log (the audit trail)
  athena-daemon/    CLI: status | pause | resume | kill | heartbeat
config/             risk.yaml, venues.yaml, producers.yaml, llm.yaml (no secrets)
data/               state.db, state.json, KILL flag, market/ — THE BRAIN (backed up)
secrets/            .env (gitignored)
scripts/            backup.sh, restore-drill.sh
research/           Python sidecar (M1): model training/inference, validation
```

## Quickstart

```sh
# run tests (no toolchain needed — uses Docker)
docker run --rm -v "$PWD":/src -w /src rust:1-slim cargo test --workspace -j 2

# build + run the stack (dashboard + heartbeat)
docker compose up -d --build
docker compose exec athena athena status

# dashboard — http://192.168.0.100:7788/ from any device on your LAN
# (read-only open; pause/resume/kill buttons need the token from
#  secrets/.env — the browser prompts once)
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
