//! Shared LLM client for Athena's call sites.
//!
//! Philosophy (owner,2026-12-03): **a model either has a job in the code
//! or it doesn't — that shouldn't be config, it should be code.** There
//! is nothing to configure until there's something real: when a call
//! site gets an LLM, its job, model and daily budget are hardwired
//! together there, every call is persisted for audit and counted, and
//! spend fails closed (no wiring = no calls). Until then this crate is
//! just the shape those call sites will share.
//!
//! Provider policy: free cloud only. Keys come from the UI-managed key
//! store, never from code.

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("provider `{provider}` for job `{job}`: {message}")]
    Provider {
        job: String,
        provider: String,
        message: String,
    },
    #[error("transport for job `{job}`: {message}")]
    Transport { job: String, message: String },
}

/// A call site's bound client: the job is a code fact, not a lookup.
#[derive(Debug, Clone)]
pub struct Client {
    pub job: String,
    pub model: String,
}

impl Client {
    pub fn new(job: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            job: job.into(),
            model: model.into(),
        }
    }
}

// `complete()` gets wired when the first hardwired call site lands —
// deliberately not stubbed as a fake-success function.
