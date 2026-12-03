//! TRASH — the "keep every reasoned rejection" job box.
//!
//! Contract (RESTART.md): every strategy, trade, idea, fix or candidate
//! rejected **for a good reason** lands here as an [`athena_core::Rejection`]
//! — the *why* is mandatory, the record is append-only, and everything is
//! queryable through `/api/trash`.
//!
//! Why it exists: when the self-improvement loop (STRATEGIES) is mature
//! enough to learn from history, this is the dataset — what was turned down
//! and why, not just what survived.

/// What this box stores: one reasoned rejection.
pub type Record = athena_core::Rejection;
