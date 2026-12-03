//! Per-job LLM access (v2).
//!
//! Policy (owner, revised 2026-12-03 — RESTART.md § LLM policy): the job
//! loops are deterministic; a model is invoked ONLY at a judgment point
//! (`scout-assess`, `trade-decide`, `exit-review`, `reflect`, `chat`).
//! Cost is treated like risk: every point carries `daily_budget` —
//! **unset/0 = no calls (fail closed)** — and every call is persisted for
//! audit AND counted against that budget. Enforcement lands with
//! `complete()`.
//!
//! Within the judgment points the original plan stands: strong model to
//! start, then engineered down to the cheapest model that keeps the
//! behavior. Provider policy: free cloud only. Keys come from the
//! UI-managed key store, never from code.

use athena_core::config::{JobModel, ModelAssignments};

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("no model configured for job `{0}` — set it in the UI (config/models.yaml)")]
    NotConfigured(String),
    #[error("provider `{provider}` for job `{job}`: {message}")]
    Provider { job: String, provider: String, message: String },
    #[error("transport for job `{job}`: {message}")]
    Transport { job: String, message: String },
}

/// A client bound to one job's assigned model.
#[derive(Debug, Clone)]
pub struct Client {
    pub job: String,
    pub model: JobModel,
}

impl Client {
    /// Bind to a job's assignment (per-job override, else default).
    /// Errors when nothing is configured — the job must not silently fall
    /// back to some hardcoded model.
    pub fn for_job(job: &str, assignments: &ModelAssignments) -> Result<Self, LlmError> {
        let model = assignments.for_job(job).clone();
        if model.model.trim().is_empty() {
            return Err(LlmError::NotConfigured(job.to_string()));
        }
        Ok(Self {
            job: job.to_string(),
            model,
        })
    }
}

// `complete()` gets wired when the v2 job loops land — deliberately not
// stubbed as a fake-success function.
