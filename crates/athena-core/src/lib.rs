//! Athena core domain types.
//!
//! Everything that crosses a module boundary lives here, so the risk gate,
//! journal, and daemon all agree on one vocabulary.
//!
//! v2 adds the pipeline contracts: what flows between the four job boxes
//! (scout → trade, strategies → trade, anything → trash) and the
//! UI-manageable config schema. See `RESTART.md`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub mod config;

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

// ---------------------------------------------------------------- pipeline
// v2 contracts: what flows between the job boxes. If it isn't one of these,
// it can't cross a box boundary — nothing slips in between.

/// Scout output: something found, and whether it's worth trading.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    /// Top-level category id (`stocks`, `crypto`, …) — only enabled
    /// categories are ever scouted.
    pub category: String,
    /// Subcategory id (`pairs`, `memecoins`, …), if the category has them.
    #[serde(default)]
    pub subcategory: Option<String>,
    /// `BTC/USD`, `NVDA`, a token mint — whatever the venue calls it.
    pub symbol: String,
    #[serde(default)]
    pub name: String,
    /// Which configured sources surfaced it (all equal — an LLM judged
    /// the data point, not the source's rank).
    #[serde(default)]
    pub source_ids: Vec<String>,
    /// The scout's research summary (memecoin criteria, stock context).
    #[serde(default)]
    pub summary: String,
    pub state: CandidateState,
    pub found_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateState {
    /// Found, not yet judged.
    New,
    /// Scout's verdict: worth trading → handed to ANALYSIS/TRADE.
    Qualified,
    /// Scout's verdict: not worth trading → TRASH with a reason.
    Rejected,
}

/// One reasoned rejection. The whole point of TRASH: keep the *why*, so a
/// future self-improvement loop can learn from what was turned down.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rejection {
    pub id: String,
    pub kind: RejectionKind,
    /// Id of the rejected thing (candidate / strategy / trade / idea / fix).
    pub subject_id: String,
    /// Why it was rejected — mandatory, human-readable.
    pub reason: String,
    /// Job (and model) that made the call.
    pub decided_by: String,
    pub ts: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectionKind {
    Strategy,
    Trade,
    Idea,
    Fix,
    Candidate,
}

/// A strategy as it moves through STRATEGIES: found → tested → tuned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyRecord {
    pub id: String,
    pub name: String,
    /// Where it came from (configured source id, or `autonomous` search).
    #[serde(default)]
    pub source: String,
    pub status: StrategyStatus,
    /// Test evidence / tuning notes.
    #[serde(default)]
    pub notes: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StrategyStatus {
    Idea,
    Candidate,
    Testing,
    Proven,
    Rejected,
    Live,
}

/// Runtime status of one job box — served by `/api/jobs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    /// `scout` | `trade` | `strategies` | `trash`
    pub id: String,
    pub state: JobState,
    #[serde(default)]
    pub detail: String,
    pub last_run: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Stopped,
    Running,
    Error,
}
