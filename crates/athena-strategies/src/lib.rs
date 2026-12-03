//! STRATEGIES — the "find, test, tune, self-improve" job box.
//!
//! Contract (RESTART.md):
//!
//! - **In:** UI-manageable datapoints + autonomous searching for candidate
//!   strategies; market data for testing.
//! - **Does:** test as many strategies in parallel as possible — backtests,
//!   forward tests, walk-forward tests, one-variable-at-a-time tests — then
//!   optimize and tune. Self-improvement loop for Athena as a whole:
//!   hypothesis → test → correction → new prompt → repeat.
//! - **Out:** [`athena_core::StrategyRecord`]s — approved ones go to
//!   ANALYSIS/TRADE; rejected ones are tagged `Rejected` WITH the reason
//!   in `notes` (the rejection philosophy: tagged in-place, no separate
//!   trash).
//!
//! Python island policy: the heavy test math (backtest / walk-forward /
//! sweeps) lives in `research/` Python because the pandas ecosystem is
//! legitimately better at it — invoked as a *tool by this box*, never as a
//! free-running process the way v1 did.
//!
//! Hard limits: this box may NEVER write `config/risk.yaml` or
//! `config/memecoin_rules.yaml` (owner-owned — anti-reward-hacking).

/// What this box emits: a strategy's record as it moves through testing.
pub type Record = athena_core::StrategyRecord;
