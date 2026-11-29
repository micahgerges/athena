# research/ — Python sidecar (M1+)

Where Python earns its place:

1. **Model training/inference** — Kronos, Chronos-2, LightGBM, HMM regime,
   sentiment encoders. Served over localhost HTTP; Rust calls it through a
   narrow client. Never in the money path — restartable at any time.
2. **Research notebooks** — feature experiments, walk-forward harness, trial
   ledger math (Deflated Sharpe, PBO) where Python's ecosystem is unbeatable.
3. **Validation statistics** — the readiness score (DESIGN.md §7).

M0: intentionally empty. No dependencies installed, nothing to run yet.
