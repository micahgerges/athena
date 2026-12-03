//! Per-job LLM access (v2).
//!
//! Policy (owner, RESTART.md): every job runs on an LLM **to start** — a
//! strong model, to prove the job is autonomous and intelligent — and is
//! then engineered down to the lowest model that preserves the behavior.
//! Which model runs which job lives in `config/models.yaml`, UI-managed.
//!
//! Provider policy: free cloud only (the standing brain rule). Keys come
//! from the UI-managed key store, never from code.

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
