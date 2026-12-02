# research/ — the science (runs inside the athena container)

Where Python earns its place:

1. **Data plane** — keyless Kraken OHLC paged back to 2021+ → **Parquet**
   (canonical research store) under `data/market/`. The Rust daemon keeps
   SQLite as its live-serving cache; Parquet is what the science runs on.
2. **Baselines** — EWMA(0.94), momentum(20), reversal(5), momentum(1):
   always-on, literature-fixed params. *The bar every model must beat.*
3. **Model benches** — Kronos (MIT, eval-mode fix applied in code per
   upstream issue #415), Chronos (Amazon, Apache-2.0), LightGBM trained on
   our own bars. All CPU-only; weights cached in `data/models/hf/`.
4. **Trial ledger** — `data/ledger.db`: every run (including FAILURES)
   recorded with params, window, metrics. Counts feed Deflated-Sharpe math
   later (M2) — unlogged trials don't exist, failed trials still count.
5. **Validation statistics** — the readiness score (DESIGN.md §7) lands here.

## CLI

```sh
docker compose exec athena python -m athena_research selftest
docker compose exec athena python -m athena_research download \
    --pair BTC/USD --since 2021-01-01
docker compose exec athena python -m athena_research bench
docker compose exec athena python -m athena_research sweep   # variant grid
docker compose exec athena python -m athena_research ledger --tail 20
docker compose exec athena python -m athena_research scout   # the hunter: SCOUT → RESEARCH → ASSESS
docker compose exec athena python -m athena_research outcomes --hours 48 --report  # grade the judge
docker compose exec athena python -m athena_research decision    # train the decision model (policy → P(action))
docker compose exec athena python -m athena_research lse --check # LSE Data key/plan sanity (RWA + regime data)
```

## Scout & social layer (`agent.py`, `social.py`)

The autonomous hunter (scheduled by the daemon every `agent.yaml`
`interval_secs`): GeckoTerminal trending ∪ FOMO's trending-tokens board →
TokenSafety checklist (fails are rejects, never judged) → mimo assesses
SAFE dossiers (`take|watch|reject` + conviction + size multiplier).
Verdicts land append-only in `data/copy/candidates.jsonl`; `take`
verdicts feed the execution bridge (`paper.rs process_takes`).

The **social layer** (`config/agent.yaml → fomo:`) is what the owner
means by "what others are trading": his fomo.family follows
(`/v2/users/{handle}/following`), the open positions of his top-K most
profitable follows, and FOMO's trending board — all TTL-cached with
explicit `data_gaps` markers so missing feed data never reads as market
evidence. Budget: follows weekly, positions daily (top-5), board 6-hourly
with ETag (304 pulls are free). 250k free credits/month, ~50k used.

## GPU (optional — time-sliced, never co-resident)

The 3060 Ti is DI's: `llama-server` (Bonsai 27B) holds **7046/8192 MiB**
(measured 2026-11-30) — our models alone need ~600MB + activations, so
`TORCH_DEVICE=cuda` against a loaded GPU just OOMs our own process.

The working pattern is a **GPU window** (same one DI's own evals use):

```sh
# 1) one-time: build the CUDA image (~2.5GB wheel, when the host is idle)
TORCH_INDEX=cu124 docker compose build athena

# 2) open the window: pause DI's llama-server  → see /bulk/DI/INFERENCE.md §5
#    (their scoring runs do exactly this, then serve-production.sh relaunches)

# 3) bench on GPU (seconds instead of ~25 CPU-minutes)
docker compose exec -e TORCH_DEVICE=cuda athena \
    python -m athena_research bench

# 4) close the window: relaunch DI production
#    ssh host-access '/bulk/DI/serve-production.sh'
```

Rules: CPU remains the default everywhere (compose defaults
`TORCH_DEVICE=cpu`); a CUDA attempt on a CPU-built image fails fast with a
recorded ledger error, not a crash; never build the CUDA image while another
heavy job runs (one-heavy-job host rule). GPU becomes genuinely worth it in
M2, when the self-improvement loop fires hundreds of walk-forward trials.

## The honest framing (why the baselines exist)

Every published TSFM eval says the same thing: naive/EWMA/HAR are the real
opponents. If Kronos can't beat EWMA(0.94) on *our* walk-forward, Kronos
gets demoted to feature-generator — that's not a failure, that's the harness
working. Same gate for Chronos and LightGBM.
