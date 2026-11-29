//! Athena core domain types.
//!
//! Everything that crosses a module boundary lives here, so the risk gate,
//! journal, and daemon all agree on one vocabulary.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Trading pair in canonical form, e.g. `"BTC/USDC"`.
pub type Pair = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

/// An OHLCV bar. The atomic unit of the data plane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bar {
    pub ts: DateTime<Utc>,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Output of a signal producer. Structured numbers only — no prose.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub producer_id: String,
    pub pair: Pair,
    /// Signed score in [-1, 1] (negative = bearish).
    pub value: f64,
    /// Producer's stated confidence in [0, 1]. Logged, never trusted alone.
    pub confidence: f64,
    pub horizon_secs: u64,
    pub ts: DateTime<Utc>,
    pub model_version: String,
}

/// An intent to trade. Produced by the decision engine, judged by the risk
/// gate, executed only after `RiskVerdict::Allow` (possibly at reduced size).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderIntent {
    /// Idempotency key — a retried intent must not double-fill.
    pub id: String,
    pub pair: Pair,
    pub side: Side,
    /// Desired notional in quote currency (USDC).
    pub notional: f64,
    /// |entry − stop| ÷ entry, i.e. the fraction of notional at risk if stopped.
    pub stop_distance_frac: f64,
    /// Human-readable justification (from producer(s) / LLM arbitration).
    pub reason: String,
    /// Spans signal → risk → order → fill in the journal.
    pub correlation_id: String,
    pub ts: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub pair: Pair,
    pub side: Side,
    pub qty: f64,
    pub entry_price: f64,
    /// Open notional in quote currency at entry.
    pub notional: f64,
    pub opened_ts: DateTime<Utc>,
}

/// Account snapshot. M0: seeded manually / from paper state.
/// M3+: reconciled against the exchange on every boot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountState {
    /// Mark-to-market equity in quote currency.
    pub equity: f64,
    /// Free cash in quote currency.
    pub cash: f64,
    pub open_positions: Vec<Position>,
    /// Total capital ever funded (the denominator of the personal stop line).
    pub stake_funded: f64,
    pub updated_at: DateTime<Utc>,
}

impl AccountState {
    /// Total notional currently open (spot exposure).
    pub fn spot_exposure(&self) -> f64 {
        self.open_positions.iter().map(|p| p.notional).sum()
    }

    /// Open notional for one pair.
    pub fn asset_exposure(&self, pair: &str) -> f64 {
        self.open_positions
            .iter()
            .filter(|p| p.pair == pair)
            .map(|p| p.notional)
            .sum()
    }
}
