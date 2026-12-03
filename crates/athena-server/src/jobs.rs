//! The four job loops — one process, four boxes, nothing in between
//! (RESTART.md). Each loop ticks on its own interval, honors its pause
//! flag, and writes honest status the API serves at `/api/jobs`.
//!
//! The brains (LLM loops, source fetchers, decision engine, execution)
//! attach to these loops next; the skeleton's job is to be truthful about
//! what each box is doing *right now*.

use athena_core::config::{CategoryTree, SourceRegistry};
use athena_core::{CandidateState, JobState, JobStatus};
use athena_trash::TrashLog;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub struct JobRuntime {
    pub jobs: Arc<RwLock<HashMap<String, JobStatus>>>,
    pub controls: Arc<HashMap<String, Arc<AtomicBool>>>,
    pub candidates: Arc<RwLock<Vec<athena_core::Candidate>>>,
    pub trash: TrashLog,
    pub config_dir: PathBuf,
    pub interval: Duration,
}

impl JobRuntime {
    /// Share the API state's registries — the loops and the routes see
    /// exactly the same maps.
    pub fn from_state(state: &athena_api::ApiState, interval: Duration) -> Self {
        Self {
            jobs: Arc::clone(&state.jobs),
            controls: Arc::clone(&state.controls),
            candidates: Arc::clone(&state.candidates),
            trash: state.trash.clone(),
            config_dir: state.config_dir.clone(),
            interval,
        }
    }

    pub fn spawn_all(self: &Arc<Self>) {
        for id in athena_api::JOB_IDS {
            set_status(self, id, JobState::Running, "starting", true);
            let rt = Arc::clone(self);
            tokio::spawn(async move { run_loop(rt, id).await });
        }
    }
}

fn set_status(rt: &JobRuntime, id: &str, state: JobState, detail: &str, touch_run: bool) {
    if let Ok(mut jobs) = rt.jobs.write() {
        if let Some(st) = jobs.get_mut(id) {
            st.state = state;
            st.detail = detail.to_string();
            if touch_run {
                st.last_run = Some(chrono::Utc::now());
            }
        }
    }
}

async fn run_loop(rt: Arc<JobRuntime>, id: &'static str) {
    loop {
        if rt.controls.get(id).map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            // Paused: stay visibly stopped, keep last_run as the last tick.
            set_status(&rt, id, JobState::Stopped, "paused", false);
            tokio::time::sleep(rt.interval).await;
            continue;
        }
        let (state, detail) = tick(&rt, id);
        // Re-check: a pause during the tick must not be clobbered.
        if !rt.controls.get(id).map(|f| f.load(Ordering::SeqCst)).unwrap_or(false) {
            set_status(&rt, id, state, &detail, true);
        }
        tokio::time::sleep(rt.interval).await;
    }
}

/// One tick per box — honest current truth, no theatre.
fn tick(rt: &JobRuntime, id: &str) -> (JobState, String) {
    match id {
        // SCOUT: read the toggles it's allowed to search + enabled sources.
        // Fetchers port from social.py/lse.py next — the loop reacts to
        // config NOW so toggles are provably live.
        "scout" => {
            let tree = CategoryTree::load(&rt.config_dir.join("categories.yaml"));
            let sources = SourceRegistry::load(&rt.config_dir.join("sources.yaml"));
            match (tree, sources) {
                (Ok(tree), Ok(sources)) => {
                    let targets = athena_scout::enabled_targets(&tree);
                    let listed = targets
                        .iter()
                        .map(|(c, s)| match s {
                            Some(sub) => format!("{c}/{sub}"),
                            None => c.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let n = sources.enabled().count();
                    (
                        JobState::Running,
                        format!("search targets: [{listed}] · {n} sources enabled · fetchers porting next"),
                    )
                }
                (Err(e), _) | (_, Err(e)) => (JobState::Error, format!("config: {e}")),
            }
        }
        // TRADE: the queue it would decide on.
        "trade" => {
            let q = rt
                .candidates
                .read()
                .map(|all| {
                    all.iter()
                        .filter(|c| c.state == CandidateState::Qualified)
                        .count()
                })
                .unwrap_or(0);
            (
                JobState::Running,
                format!("{q} qualified candidates queued · decision engine next"),
            )
        }
        // STRATEGIES: the test matrix hasn't been wired yet — say so.
        "strategies" => (
            JobState::Running,
            "idle · test matrix + self-improvement loop next (python island: research/)".into(),
        ),
        // TRASH: its own log length is the honest heartbeat.
        "trash" => match rt.trash.count() {
            Ok(n) => (JobState::Running, format!("{n} rejections logged")),
            Err(e) => (JobState::Error, e),
        },
        _ => (JobState::Error, format!("unknown job `{id}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use athena_api::ApiState;

    fn state(name: &str) -> ApiState {
        let dir = std::env::temp_dir().join(format!("athena-jobs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(
            dir.join("config/categories.yaml"),
            "categories:\n  - id: crypto\n    name: Crypto\n    enabled: true\n    subcategories:\n      - id: pairs\n        name: Pairs\n        enabled: true\n      - id: memecoins\n        name: Memecoins\n        enabled: false\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("config/sources.yaml"),
            "sources:\n  - id: fomo-family\n    name: FOMO\n    kind: api\n    enabled: true\n",
        )
        .unwrap();
        ApiState::new(dir.join("config"), dir.join("data"))
    }

    #[test]
    fn scout_tick_reacts_to_the_toggles() {
        let rt = JobRuntime::from_state(&state("scout"), Duration::from_secs(1));
        let (st, detail) = tick(&rt, "scout");
        assert_eq!(st, JobState::Running);
        // enabled subcategory shows; disabled one doesn't
        assert!(detail.contains("crypto/pairs"));
        assert!(!detail.contains("memecoins"));
        assert!(detail.contains("1 sources enabled"));
    }

    #[test]
    fn trade_tick_counts_only_qualified_candidates() {
        let rt = JobRuntime::from_state(&state("trade"), Duration::from_secs(1));
        let (st, detail) = tick(&rt, "trade");
        assert_eq!(st, JobState::Running);
        assert!(detail.starts_with("0 qualified"));

        rt.candidates.write().unwrap().push(athena_core::Candidate {
            id: "c1".into(),
            category: "crypto".into(),
            subcategory: Some("pairs".into()),
            symbol: "BTC/USD".into(),
            name: String::new(),
            source_ids: vec![],
            summary: String::new(),
            state: CandidateState::Qualified,
            found_at: chrono::Utc::now(),
        });
        rt.candidates.write().unwrap().push(athena_core::Candidate {
            id: "c2".into(),
            category: "crypto".into(),
            subcategory: Some("pairs".into()),
            symbol: "ETH/USD".into(),
            name: String::new(),
            source_ids: vec![],
            summary: String::new(),
            state: CandidateState::New,
            found_at: chrono::Utc::now(),
        });
        let (_, detail) = tick(&rt, "trade");
        assert!(detail.starts_with("1 qualified"));
    }

    #[test]
    fn trash_tick_reports_its_log_length() {
        let rt = JobRuntime::from_state(&state("trash"), Duration::from_secs(1));
        let (st, detail) = tick(&rt, "trash");
        assert_eq!(st, JobState::Running);
        assert!(detail.contains("0 rejections"));
    }

    #[test]
    fn missing_config_surfaces_as_error_not_panic() {
        let dir = std::env::temp_dir().join(format!("athena-jobs-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = ApiState::new(dir.join("config"), dir.join("data")); // no files
        let rt = JobRuntime::from_state(&s, Duration::from_secs(1));
        let (st, detail) = tick(&rt, "scout");
        assert_eq!(st, JobState::Error);
        assert!(detail.contains("config:"));
    }
}
