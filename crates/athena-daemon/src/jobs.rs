//! The four job loops — one process, four boxes, nothing in between
//! (RESTART.md). Each loop ticks on its own interval, honors its pause
//! flag, and writes honest status the API serves at `/api/jobs`.
//!
//! The brains (LLM loops, source fetchers, decision engine, execution)
//! attach to these loops next; the skeleton's job is to be truthful about
//! what each box is doing *right now*.

use super::*;

/// The four job boxes, in pipeline order.
pub(crate) const JOB_IDS: [&str; 4] = ["scout", "trade", "strategies", "trash"];

/// Spawn all four loops beside the heartbeat (serve mode only).
pub fn spawn_all(app: Arc<App>, interval_secs: u64) {
    let interval = Duration::from_secs(interval_secs.max(1));
    for id in JOB_IDS {
        set_status(&app, id, JobState::Running, "starting", true);
        let a = app.clone();
        tokio::spawn(async move { run_loop(a, id, interval).await });
    }
}

fn set_status(app: &App, id: &str, state: JobState, detail: &str, touch_run: bool) {
    if let Ok(mut jobs) = app.jobs.write() {
        if let Some(st) = jobs.get_mut(id) {
            st.state = state;
            st.detail = detail.to_string();
            if touch_run {
                st.last_run = Some(Utc::now());
            }
        }
    }
}

async fn run_loop(app: Arc<App>, id: &'static str, interval: Duration) {
    loop {
        if app
            .controls
            .get(id)
            .map(|f| f.load(Ordering::SeqCst))
            .unwrap_or(false)
        {
            // Paused: stay visibly stopped, keep last_run as the last tick.
            set_status(&app, id, JobState::Stopped, "paused", false);
            tokio::time::sleep(interval).await;
            continue;
        }
        let (state, detail) = tick(&app, id);
        // Re-check: a pause during the tick must not be clobbered.
        if !app
            .controls
            .get(id)
            .map(|f| f.load(Ordering::SeqCst))
            .unwrap_or(false)
        {
            set_status(&app, id, state, &detail, true);
        }
        tokio::time::sleep(interval).await;
    }
}

/// One tick per box — honest current truth, no theatre.
fn tick(app: &App, id: &str) -> (JobState, String) {
    match id {
        // SCOUT: read the toggles it's allowed to search + enabled sources.
        // Fetchers port from social.py/lse.py next — the loop reacts to
        // config NOW so toggles are provably live.
        "scout" => {
            let tree = CategoryTree::load(&app.config_dir.join("categories.yaml"));
            let sources = SourceRegistry::load(&app.config_dir.join("sources.yaml"));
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
            let q = app
                .candidates
                .read()
                .map(|all| {
                    all.iter()
                        .filter(|c| c.state == athena_core::CandidateState::Qualified)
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
        "trash" => match app.trash.count() {
            Ok(n) => (JobState::Running, format!("{n} rejections logged")),
            Err(e) => (JobState::Error, e),
        },
        _ => (JobState::Error, format!("unknown job `{id}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::test_app;
    use athena_core::CandidateState;

    #[test]
    fn scout_tick_reacts_to_the_toggles() {
        let app = test_app("scout");
        fs::write(
            app.config_dir.join("categories.yaml"),
            "categories:\n  - id: crypto\n    name: Crypto\n    enabled: true\n    subcategories:\n      - id: pairs\n        name: Pairs\n        enabled: true\n      - id: memecoins\n        name: Memecoins\n        enabled: false\n",
        )
        .unwrap();
        fs::write(
            app.config_dir.join("sources.yaml"),
            "sources:\n  - id: fomo-family\n    name: FOMO\n    kind: api\n    enabled: true\n",
        )
        .unwrap();
        let (st, detail) = tick(&app, "scout");
        assert_eq!(st, JobState::Running);
        // enabled subcategory shows; disabled one doesn't
        assert!(detail.contains("crypto/pairs"));
        assert!(!detail.contains("memecoins"));
        assert!(detail.contains("1 sources enabled"));
    }

    #[test]
    fn trade_tick_counts_only_qualified_candidates() {
        let app = test_app("trade");
        let (st, detail) = tick(&app, "trade");
        assert_eq!(st, JobState::Running);
        assert!(detail.starts_with("0 qualified"));

        let mk = |sym: &str, state: CandidateState| Candidate {
            id: sym.to_string(),
            category: "crypto".into(),
            subcategory: Some("pairs".into()),
            symbol: sym.to_string(),
            name: String::new(),
            source_ids: vec![],
            summary: String::new(),
            state,
            found_at: Utc::now(),
        };
        app.candidates.write().unwrap().push(mk("BTC/USD", CandidateState::Qualified));
        app.candidates.write().unwrap().push(mk("ETH/USD", CandidateState::New));
        let (_, detail) = tick(&app, "trade");
        assert!(detail.starts_with("1 qualified"));
    }

    #[test]
    fn trash_tick_reports_its_log_length() {
        let app = test_app("trashlog");
        let (st, detail) = tick(&app, "trash");
        assert_eq!(st, JobState::Running);
        assert!(detail.contains("0 rejections"));
    }

    #[test]
    fn missing_config_surfaces_as_error_not_panic() {
        let app = test_app("missing"); // test_app writes no config files
        let (st, detail) = tick(&app, "scout");
        assert_eq!(st, JobState::Error);
        assert!(detail.contains("config:"));
    }
}
