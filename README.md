# Athena

A portable, self-improving crypto trading **harness**: deterministic Rust core
(risk gate → decision → execution), pluggable model producers (Kronos +
baselines + LLM reasoning), append-only evidence journal, and a bounded
self-improvement loop. The LLM reasons, learns, and explains — it never executes.

**Status: M2 complete** — cost model + trade-level backtest + Deflated Sharpe,
variant sweep (13/48 positive after costs), 12-window walk-forward (only
`ETH·mom20·48h·k1` survives history at +74% pooled), pre-registered regime-gate
trial (failed honestly), CSCV-PBO, DESIGN §7 readiness score (NOT READY — as it
should be), and the **reflection loop v1 live on mimo via the opencode API**
(post-mortem + distilled rules + registered hypotheses, read-only). No live
money anywhere; paper trading (real markets, simulated fills) is M3.

## Layout

```
crates/
  athena-core/      domain types (Bar, Signal, OrderIntent, Position)
  athena-risk/      THE risk gate — sizing, caps, daily breaker, kill switch
  athena-journal/   append-only SQLite event log (the audit trail)
  athena-daemon/    CLI: status | pause | resume | kill | heartbeat
config/             risk.yaml, venues.yaml, producers.yaml, llm.yaml (no secrets)
data/               state.db, state.json, KILL flag, market/ — THE BRAIN (backed up)
.env                root-level secrets: dashboard token, LLM_*, HELIUS_API_KEY,
                    FOMOAPI_KEY (gitignored; .env.example = committed shape)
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
