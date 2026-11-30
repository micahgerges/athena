# research/ — Python sidecar (M1)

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
docker compose --profile research run --rm research python -m athena_research selftest
docker compose --profile research run --rm research python -m athena_research download \
    --pair BTC/USD --since 2021-01-01
docker compose --profile research run --rm research python -m athena_research bench
docker compose --profile research run --rm research python -m athena_research ledger --tail 20
```

## The honest framing (why the baselines exist)

Every published TSFM eval says the same thing: naive/EWMA/HAR are the real
opponents. If Kronos can't beat EWMA(0.94) on *our* walk-forward, Kronos
gets demoted to feature-generator — that's not a failure, that's the harness
working. Same gate for Chronos and LightGBM.
