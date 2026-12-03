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

/// Mirror judged rows (`assessed_*`) from the python hunter's journal
/// into the v2 queue and TRASH. Append-only source + byte offset = each
/// row mirrored exactly once; an unchanged file costs nothing per tick.
/// Safety rows stay out — TRASH is for judgment rejections with reasons.
fn mirror_judgments(app: &App) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let src = app.data_dir.join("copy/candidates.jsonl");
    let state_path = app.data_dir.join("v2/mirror.json");
    let meta = match fs::metadata(&src) {
        Ok(m) => m,
        Err(_) => return String::new(),
    };
    let mut offset: u64 = fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("offset").and_then(|o| o.as_u64()))
        .unwrap_or(0);
    if meta.len() < offset {
        offset = 0; // file replaced → resync from the top
    }
    if meta.len() == offset {
        return String::new(); // nothing new — the common per-tick path
    }
    let mut f = match fs::File::open(&src) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    // only COMPLETE lines — a trailing partial waits for its newline
    let complete = match text.rfind('\n') {
        Some(i) => &text[..=i],
        None => return String::new(),
    };
    let consumed = complete.len() as u64;

    let mut queued = 0usize;
    let mut trashed = 0usize;
    for line in complete.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if !status.starts_with("assessed_") {
            continue;
        }
        let mint = row.get("mint").and_then(|v| v.as_str()).unwrap_or("");
        if mint.is_empty() {
            continue;
        }
        let symbol = row
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or(mint)
            .to_string();
        let ts = row.get("ts_unix").and_then(|v| v.as_i64()).unwrap_or(0);
        let found_at = chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now);
        let reasons = row
            .pointer("/assessment/reasons")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        let fomo = row
            .get("fomo_board_rank")
            .map(|v| !v.is_null())
            .unwrap_or(false);

        match status {
            "assessed_take" | "assessed_watch" => {
                let state = if status == "assessed_take" {
                    athena_core::CandidateState::Qualified
                } else {
                    athena_core::CandidateState::New
                };
                let mut all = app.candidates.write().unwrap();
                if all.iter().any(|c| c.id == mint) {
                    continue; // one queue row per mint (re-assesss don't stack)
                }
                all.push(Candidate {
                    id: mint.to_string(),
                    category: "crypto".into(),
                    subcategory: Some("memecoins".into()),
                    symbol,
                    name: row
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    source_ids: if fomo {
                        vec!["fomo-family".to_string()]
                    } else {
                        vec![]
                    },
                    summary: if reasons.is_empty() {
                        status.to_string()
                    } else {
                        reasons.clone()
                    },
                    state,
                    found_at,
                });
                queued += 1;
            }
            "assessed_reject" => {
                let rej = Rejection {
                    id: format!("cand-{mint}-{ts}"),
                    kind: RejectionKind::Candidate,
                    subject_id: symbol,
                    reason: if reasons.is_empty() {
                        "assessed reject (no reasons given)".to_string()
                    } else {
                        reasons
                    },
                    decided_by: "scout-assess".into(),
                    ts: found_at,
                };
                if app.trash.record(&rej).is_ok() {
                    trashed += 1;
                }
            }
            _ => {}
        }
    }

    // persist the new offset — only complete bytes were consumed
    if let Some(parent) = state_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(
        &state_path,
        json!({ "offset": offset + consumed }).to_string(),
    );

    match (queued, trashed) {
        (0, 0) => String::new(),
        (q, t) => {
            let mut s = String::new();
            if q > 0 {
                s.push_str(&format!(" · +{q} queued"));
            }
            if t > 0 {
                s.push_str(&format!(" · +{t} trashed"));
            }
            s
        }
    }
}

/// One tick per box — honest current truth, no theatre.
fn tick(app: &App, id: &str) -> (JobState, String) {
    match id {
        // SCOUT: owns the hunt pass (same engine v1's heartbeat drove —
        // due+lock gated, detached python thread; the funnel itself stays
        // tested python, ported piece by piece) and mirrors judged rows
        // from the hunter's journal into the v2 queue and TRASH.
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
                    // launch management — no agent.yaml = nothing to run
                    if app.config_dir.join("agent.yaml").exists() {
                        for ev in scout::maybe_tick(&app.config_dir, &app.data_dir) {
                            println!("[scout] {ev}");
                        }
                        // the Intel tables refresh themselves too (6h)
                        for ev in scout::maybe_refresh_intel(&app.config_dir, &app.data_dir) {
                            println!("[intel] {ev}");
                        }
                    }
                    let mut detail = format!(
                        "targets: [{listed}] · {n} sources · {}",
                        scout::schedule_note(&app.config_dir, &app.data_dir)
                    );
                    if let Some(lp) = v2::last_pass(app) {
                        detail.push_str(&format!(" · {lp}"));
                    }
                    let m = mirror_judgments(app);
                    if !m.is_empty() {
                        detail.push_str(&m);
                    }
                    (JobState::Running, detail)
                }
                (Err(e), _) | (_, Err(e)) => (JobState::Error, format!("config: {e}")),
            }
        }
        // TRADE: the queue it would decide on — takes and the ones still
        // watching (v1's watch verdict: wait, re-assess, promote later).
        "trade" => {
            let (q, w) = app
                .candidates
                .read()
                .map(|all| {
                    (
                        all.iter()
                            .filter(|c| c.state == athena_core::CandidateState::Qualified)
                            .count(),
                        all.iter()
                            .filter(|c| c.state == athena_core::CandidateState::New)
                            .count(),
                    )
                })
                .unwrap_or((0, 0));
            (
                JobState::Running,
                format!("{q} qualified · {w} watching queued · decision engine next"),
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
        assert!(detail.contains("crypto/pairs"), "detail: {detail}");
        assert!(!detail.contains("memecoins"), "detail: {detail}");
        assert!(detail.contains("1 sources"), "detail: {detail}");
        assert!(detail.contains("no agent.yaml"), "detail: {detail}");
    }

    #[test]
    fn trade_tick_counts_only_qualified_candidates() {
        let app = test_app("trade");
        let (st, detail) = tick(&app, "trade");
        assert_eq!(st, JobState::Running);
        assert!(detail.starts_with("0 qualified"), "detail: {detail}");
        assert!(detail.contains("0 watching"), "detail: {detail}");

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
        assert!(detail.starts_with("1 qualified"), "detail: {detail}");
        assert!(detail.contains("1 watching"), "detail: {detail}");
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

    #[test]
    fn mirror_migrates_judged_rows_exactly_once() {
        let app = test_app("mirror");
        fs::create_dir_all(app.data_dir.join("copy")).unwrap();
        let take = r#"{"status":"assessed_take","mint":"MINT1","symbol":"AAA","name":"Aaa","ts_unix":1796000000,"fomo_board_rank":3,"assessment":{"reasons":["good volume"]}}"#;
        let rej = r#"{"status":"assessed_reject","mint":"MINT2","symbol":"BBB","ts_unix":1796000001,"assessment":{"reasons":["no edge","thin liquidity"]}}"#;
        let safety = r#"{"status":"safety_fail","mint":"MINT3"}"#; // stays out of trash
        fs::write(
            app.data_dir.join("copy/candidates.jsonl"),
            format!("{take}\n{rej}\n{safety}\n"),
        )
        .unwrap();

        let note = mirror_judgments(&app);
        assert!(note.contains("+1 queued"), "note: {note}");
        assert!(note.contains("+1 trashed"), "note: {note}");

        let c = app.candidates.read().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].state, athena_core::CandidateState::Qualified);
        assert_eq!(c[0].source_ids, vec!["fomo-family".to_string()]);
        assert!(c[0].summary.contains("good volume"));
        drop(c);
        let t = app.trash.list().unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, RejectionKind::Candidate);
        assert!(t[0].reason.contains("thin liquidity"));

        // nothing new → no note, no duplicates
        assert_eq!(mirror_judgments(&app), "");
        assert_eq!(app.candidates.read().unwrap().len(), 1);
        assert_eq!(app.trash.list().unwrap().len(), 1);

        // a trailing partial line waits for its newline, then lands
        use std::io::Write;
        let path = app.data_dir.join("copy/candidates.jsonl");
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(br#"{"status":"assessed_watch","mint":"MINT4","symbol":"CCC","ts_unix":1796000002}"#)
            .unwrap();
        assert_eq!(mirror_judgments(&app), ""); // incomplete → held back
        assert_eq!(app.candidates.read().unwrap().len(), 1);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(mirror_judgments(&app).contains("+1 queued"));
        assert_eq!(app.candidates.read().unwrap().len(), 2);
        assert_eq!(
            app.candidates.read().unwrap()[1].state,
            athena_core::CandidateState::New
        );
    }
}
