//! ANALYSIS / TRADE — the "read the data like English and make the actual
//! trade" job box.
//!
//! Contract (RESTART.md):
//!
//! - **In:** qualified [`athena_core::Candidate`]s from SCOUT, rules and
//!   datapoints (UI-managed — the current models count as datapoints), and
//!   approved strategies from STRATEGIES.
//! - **Decides:** how much, which timeframe, how long to hold, when to close
//!   — everything about the actual trade, including execution.
//! - **Out:** [`athena_core::OrderIntent`]s — each one through
//!   `athena_risk::RiskGate` before any venue sees it. The gate may shrink
//!   an intent; nothing may widen it. `risk.yaml` is owner-owned and is
//!   never written from here.
//!
//! Category-agnostic by design: stocks and crypto take the same path; only
//! the venue adapter and which strategies apply differ.
//!
//! (Only contract-level aliases so far — the decision engine lands with the
//! v2 daemon swap. The `athena-risk` dependency in Cargo.toml is the
//! contract: this box cannot compile without the gate.)

/// What this box emits: the intent the gate judges.
pub type Intent = athena_core::OrderIntent;
/// The gate itself, re-exported: nothing trade-side may outlive this import.
pub use athena_risk::RiskGate as Gate;
