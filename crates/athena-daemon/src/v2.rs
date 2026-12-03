//! v2 API surface — UI-manageable config + the four job boxes
//! (RESTART.md). Mounted inside the existing router so every route here
//! inherits `auth_gate`, the session store, and the LAN setup for free —
//! the owner's correction, verbatim: *"you don't have to rewrite v1, you
//! can just change the stuff i wanted to be different."*

use super::*;
use axum::extract::Path as AxPath;

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

fn internal(err: String) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err)
}

fn not_found(msg: String) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, msg)
}

/// Read a JSONL file, skipping corrupt lines — one bad line never hides
/// the records after it (used for the candidate queue rehydration).
pub(crate) fn load_jsonl<T: for<'de> serde::Deserialize<'de>>(path: &PathBuf) -> Vec<T> {
    fs::read_to_string(path)
        .map(|raw| {
            raw.lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str::<T>(l).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn append_jsonl<T: serde::Serialize>(path: &PathBuf, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    use std::io::Write;
    writeln!(f, "{line}").map_err(|e| e.to_string())
}

fn now_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos}")
}

// ------------------------------------------------------------- categories

pub async fn get_categories(State(app): State<Arc<App>>) -> ApiResult<CategoryTree> {
    CategoryTree::load(&app.config_dir.join("categories.yaml"))
        .map(Json)
        .map_err(internal)
}

pub async fn put_categories(
    State(app): State<Arc<App>>,
    Json(tree): Json<CategoryTree>,
) -> ApiResult<CategoryTree> {
    tree.save(&app.config_dir.join("categories.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(tree))
}

// ---------------------------------------------------------------- sources

pub async fn get_sources(State(app): State<Arc<App>>) -> ApiResult<SourceRegistry> {
    SourceRegistry::load(&app.config_dir.join("sources.yaml"))
        .map(Json)
        .map_err(internal)
}

pub async fn put_sources(
    State(app): State<Arc<App>>,
    Json(reg): Json<SourceRegistry>,
) -> ApiResult<SourceRegistry> {
    reg.save(&app.config_dir.join("sources.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(reg))
}

// ------------------------------------------------------------------ scout

/// The hunter's last pass summary (scout_last.txt → stripped/truncated),
/// shared by the scout job detail and `/api/scout`.
pub(crate) fn last_pass(app: &App) -> Option<String> {
    let raw = fs::read_to_string(app.data_dir.join("scout_last.txt")).ok()?;
    let l = raw.trim();
    let l = l.strip_prefix("SCOUT ").unwrap_or(l);
    if l.is_empty() {
        return None;
    }
    let cut: String = l.chars().take(140).collect();
    Some(if l.chars().count() > 140 {
        format!("{cut}…")
    } else {
        cut.to_string()
    })
}

#[derive(serde::Deserialize)]
pub struct ScoutQuery {
    #[serde(default)]
    page: Option<u64>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    q: Option<String>,
    /// take | watch | reject | safety (empty = all)
    #[serde(default)]
    group: Option<String>,
}

/// The full hunter journal — every row, newest first, paginated and
/// searchable (owner: "split it into pages since theres thousands and
/// make it searchable"). Same table format the Hunter tab always had.
pub async fn get_scout(
    State(app): State<Arc<App>>,
    Query(q): Query<ScoutQuery>,
) -> ApiResult<serde_json::Value> {
    let raw = fs::read_to_string(app.data_dir.join("copy/candidates.jsonl")).unwrap_or_default();
    let mut counts = [0u64; 4]; // take, watch, reject, safety
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let needle = q.q.as_deref().unwrap_or("").trim().to_lowercase();
    let group = q.group.as_deref().unwrap_or("");

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let status = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
        if status.is_empty() {
            continue;
        }
        match status {
            "assessed_take" => counts[0] += 1,
            "assessed_watch" => counts[1] += 1,
            "assessed_reject" => counts[2] += 1,
            s if s.starts_with("safety_") => counts[3] += 1,
            _ => {}
        }
        let in_group = match group {
            "take" => status == "assessed_take",
            "watch" => status == "assessed_watch",
            "reject" => status == "assessed_reject",
            "safety" => status.starts_with("safety_"),
            _ => true,
        };
        if !in_group {
            continue;
        }
        if !needle.is_empty() {
            let mut hay = String::new();
            for k in ["symbol", "name", "mint", "status"] {
                if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
                    hay.push_str(&s.to_lowercase());
                    hay.push(' ');
                }
            }
            if let Some(arr) = v.pointer("/assessment/reasons").and_then(|r| r.as_array()) {
                for r in arr {
                    if let Some(s) = r.as_str() {
                        hay.push_str(&s.to_lowercase());
                        hay.push(' ');
                    }
                }
            }
            if !hay.contains(&needle) {
                continue;
            }
        }
        rows.push(v);
    }

    rows.sort_by_key(|v| {
        std::cmp::Reverse(v.get("ts_unix").and_then(|t| t.as_i64()).unwrap_or(0))
    });

    let size = q.size.unwrap_or(50).clamp(1, 500);
    let total = rows.len() as u64;
    let pages = total.max(1).div_ceil(size);
    let page = q.page.unwrap_or(1).clamp(1, pages);
    let start = (((page - 1) * size) as usize).min(rows.len());
    let end = (start + size as usize).min(rows.len());

    let slim: Vec<serde_json::Value> = rows[start..end]
        .iter()
        .map(|v| {
            json!({
                "ts": v.get("ts_unix"),
                "symbol": v.get("symbol").and_then(|x| x.as_str()).unwrap_or("?"),
                "mint": v.get("mint").and_then(|x| x.as_str()).unwrap_or(""),
                "status": v.get("status").and_then(|x| x.as_str()).unwrap_or(""),
                "verdict": v.pointer("/assessment/verdict"),
                "conviction": v.pointer("/assessment/conviction"),
                "size_mult": v.pointer("/assessment/size_mult"),
                "reasons": v.pointer("/assessment/reasons").cloned().unwrap_or(json!([])),
            })
        })
        .collect();

    Ok(Json(json!({
        "counts": {
            "take": counts[0], "watch": counts[1],
            "reject": counts[2], "safety": counts[3],
        },
        "total": total, "page": page, "size": size, "pages": pages,
        "rows": slim,
        "schedule": scout::schedule_note(&app.config_dir, &app.data_dir),
        "last_pass": last_pass(&app),
    })))
}

// ------------------------------------------------------------------- risk

/// The owner's risk envelope (config/risk.yaml) — read-only view of the
/// absolute limits the gate enforces.
pub async fn get_risk(State(app): State<Arc<App>>) -> ApiResult<RiskConfig> {
    RiskConfig::load(&app.config_dir.join("risk.yaml"))
        .map(Json)
        .map_err(|e| internal(e.to_string()))
}

/// Owner edit of the risk envelope. The anti-reward-hacking rule stands:
/// the SELF-IMPROVEMENT LOOP may never write this file — this endpoint
/// is behind the owner's auth and is the UI face of hand-editing it.
/// Values are swapped LINE-BY-LINE so the file's rule-carrying comments
/// survive every save (a serde round-trip would strip them).
pub async fn put_risk(
    State(app): State<Arc<App>>,
    Json(rc): Json<RiskConfig>,
) -> ApiResult<RiskConfig> {
    let fracs = [
        rc.risk_per_trade_frac,
        rc.max_spot_exposure_frac,
        rc.per_asset_cap_frac,
        rc.daily_loss_limit_frac,
        rc.drawdown_kill_frac,
        rc.personal_stop_frac,
    ];
    if fracs.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0) {
        return Err((StatusCode::BAD_REQUEST, "fractions must be between 0 and 1".into()));
    }
    if !rc.min_order_notional.is_finite() || rc.min_order_notional < 0.0 {
        return Err((StatusCode::BAD_REQUEST, "min order must be >= 0".into()));
    }
    let path = app.config_dir.join("risk.yaml");
    let raw = fs::read_to_string(&path).map_err(|e| internal(e.to_string()))?;
    let updates = [
        ("risk_per_trade_frac", rc.risk_per_trade_frac),
        ("max_spot_exposure_frac", rc.max_spot_exposure_frac),
        ("per_asset_cap_frac", rc.per_asset_cap_frac),
        ("daily_loss_limit_frac", rc.daily_loss_limit_frac),
        ("drawdown_kill_frac", rc.drawdown_kill_frac),
        ("personal_stop_frac", rc.personal_stop_frac),
        ("min_order_notional", rc.min_order_notional),
    ];
    let mut lines: Vec<String> = raw.lines().map(|l| l.to_string()).collect();
    for (key, val) in updates {
        let prefix = format!("{key}:");
        let hit = lines.iter_mut().find(|l| {
            let t = l.trim_start();
            !t.starts_with('#') && t.starts_with(&prefix)
        });
        let Some(line) = hit else {
            return Err((StatusCode::CONFLICT, format!("risk.yaml is missing `{key}`")));
        };
        let indent = line.len() - line.trim_start().len();
        let head = line[..indent].to_string();
        let v = if val.fract() == 0.0 {
            format!("{val:.1}") // keep YAML floats looking like floats
        } else {
            format!("{val}")
        };
        *line = format!("{head}{key}: {v}");
    }
    let new_raw = lines.join("\n") + "\n";
    let tmp = path.with_extension("yaml.tmp");
    fs::write(&tmp, &new_raw).map_err(|e| internal(e.to_string()))?;
    fs::rename(&tmp, &path).map_err(|e| internal(e.to_string()))?;
    println!("[settings] risk envelope updated (owner)");
    Ok(Json(rc))
}

// ---------------------------------------------------------------- follows

/// Who the owner follows (social.py's7-day cache) — the Intel tab's
/// "Traders I follow" table. Missing cache = honest empty state.
pub async fn get_follows(State(app): State<Arc<App>>) -> ApiResult<serde_json::Value> {
    let raw = fs::read_to_string(app.data_dir.join("copy/follows.json")).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    Ok(Json(json!({
        "fetched_at": v.get("fetched_at").cloned().unwrap_or(Value::Null),
        "count": v.get("count").cloned().unwrap_or(Value::Null),
        "complete": v.get("complete").cloned().unwrap_or(Value::Null),
        "followers": v.get("followers").cloned().unwrap_or(json!([])),
    })))
}

// ----------------------------------------------------------------- models

pub async fn get_models(State(app): State<Arc<App>>) -> ApiResult<ModelAssignments> {
    ModelAssignments::load(&app.config_dir.join("models.yaml"))
        .map(Json)
        .map_err(internal)
}

pub async fn put_models(
    State(app): State<Arc<App>>,
    Json(m): Json<ModelAssignments>,
) -> ApiResult<ModelAssignments> {
    m.save(&app.config_dir.join("models.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(m))
}

// ------------------------------------------------------------------- jobs

/// The four job boxes, in pipeline order.
pub async fn get_jobs(State(app): State<Arc<App>>) -> ApiResult<Vec<JobStatus>> {
    let jobs = app.jobs.read().unwrap();
    Ok(Json(
        jobs::JOB_IDS
            .iter()
            .filter_map(|id| jobs.get(*id).cloned())
            .collect(),
    ))
}

pub async fn pause_job(
    State(app): State<Arc<App>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<JobStatus> {
    let flag = app
        .controls
        .get(&id)
        .ok_or_else(|| not_found(format!("unknown job `{id}`")))?;
    flag.store(true, Ordering::SeqCst);
    let mut jobs = app.jobs.write().unwrap();
    let st = jobs
        .get_mut(&id)
        .ok_or_else(|| internal(format!("job `{id}` has no status entry")))?;
    st.state = JobState::Stopped;
    st.detail = "paused".into();
    Ok(Json(st.clone()))
}

pub async fn resume_job(
    State(app): State<Arc<App>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<JobStatus> {
    let flag = app
        .controls
        .get(&id)
        .ok_or_else(|| not_found(format!("unknown job `{id}`")))?;
    flag.store(false, Ordering::SeqCst);
    let mut jobs = app.jobs.write().unwrap();
    let st = jobs
        .get_mut(&id)
        .ok_or_else(|| internal(format!("job `{id}` has no status entry")))?;
    st.state = JobState::Running;
    st.detail = "resumed — next tick takes over".into();
    Ok(Json(st.clone()))
}

// ------------------------------------------------------------------ trash

#[derive(serde::Deserialize)]
pub struct TrashQuery {
    kind: Option<RejectionKind>,
}

pub async fn get_trash(
    State(app): State<Arc<App>>,
    Query(q): Query<TrashQuery>,
) -> ApiResult<Vec<Rejection>> {
    let rows = match q.kind {
        Some(kind) => app.trash.list_kind(kind).map_err(internal)?,
        None => app.trash.list().map_err(internal)?,
    };
    Ok(Json(rows))
}

pub async fn post_trash(
    State(app): State<Arc<App>>,
    Json(mut r): Json<Rejection>,
) -> ApiResult<Rejection> {
    if r.id.trim().is_empty() {
        r.id = now_id("rej");
    }
    r.ts = Utc::now(); // receipt time — the log is append-only truth
    app.trash.record(&r).map_err(internal)?;
    Ok(Json(r))
}

// ------------------------------------------------------------- candidates

pub async fn get_candidates(State(app): State<Arc<App>>) -> ApiResult<Vec<Candidate>> {
    Ok(Json(app.candidates.read().unwrap().clone()))
}

pub async fn post_candidate(
    State(app): State<Arc<App>>,
    Json(mut c): Json<Candidate>,
) -> ApiResult<Candidate> {
    if c.id.trim().is_empty() {
        c.id = now_id("cand");
    }
    if c.found_at.timestamp() == 0 {
        c.found_at = Utc::now();
    }
    let mut all = app.candidates.write().unwrap();
    all.push(c.clone());
    // Persist inside the write lock: one writer, no interleaved appends.
    append_jsonl(&app.candidates_path, &c).map_err(internal)?;
    Ok(Json(c))
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
pub(crate) fn test_app(name: &str) -> Arc<App> {
    let dir = std::env::temp_dir().join(format!("athena-v2-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let config = dir.join("config");
    let data = dir.join("data");
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    Arc::new(build_app(config, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use athena_core::CandidateState;

    fn with_categories(app: &App) {
        fs::write(
            app.config_dir.join("categories.yaml"),
            "categories:\n  - id: stocks\n    name: Stocks\n    enabled: true\n",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn categories_get_and_put_round_trip() {
        let app = test_app("cats");
        with_categories(&app);
        let Json(tree) = get_categories(State(app.clone())).await.unwrap();
        assert_eq!(tree.categories[0].id, "stocks");

        let mut tree = tree;
        tree.categories[0].enabled = false;
        let Json(_) = put_categories(State(app.clone()), Json(tree)).await.unwrap();
        let Json(reloaded) = get_categories(State(app)).await.unwrap();
        assert!(!reloaded.categories[0].enabled);
    }

    #[tokio::test]
    async fn jobs_lists_the_four_boxes_in_pipeline_order() {
        let app = test_app("jobs");
        let Json(rows) = get_jobs(State(app)).await.unwrap();
        let ids: Vec<&str> = rows.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, vec!["scout", "trade", "strategies", "trash"]);
        assert!(rows.iter().all(|j| j.state == JobState::Stopped));
    }

    #[tokio::test]
    async fn pause_and_resume_flip_flag_and_status() {
        let app = test_app("pause");
        let Json(paused) = pause_job(State(app.clone()), AxPath("scout".into()))
            .await
            .unwrap();
        assert_eq!(paused.state, JobState::Stopped);
        assert!(app.controls["scout"].load(Ordering::SeqCst));

        let Json(back) = resume_job(State(app.clone()), AxPath("scout".into()))
            .await
            .unwrap();
        assert_eq!(back.state, JobState::Running);
        assert!(!app.controls["scout"].load(Ordering::SeqCst));

        let err = pause_job(State(app), AxPath("nope".into())).await;
        assert_eq!(err.unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn trash_post_get_and_kind_filter() {
        let app = test_app("trash");
        let rejection = Rejection {
            id: String::new(),
            kind: RejectionKind::Strategy,
            subject_id: "mom20-flip".into(),
            reason: "negative expectancy in10/12 walk-forward windows".into(),
            decided_by: "strategies".into(),
            ts: Utc::now(),
        };
        let Json(saved) = post_trash(State(app.clone()), Json(rejection)).await.unwrap();
        assert!(!saved.id.is_empty());

        let Json(all) = get_trash(State(app.clone()), Query(TrashQuery { kind: None }))
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].reason.contains("walk-forward"));

        let Json(other) = get_trash(
            State(app),
            Query(TrashQuery {
                kind: Some(RejectionKind::Candidate),
            }),
        )
        .await
        .unwrap();
        assert!(other.is_empty());
    }

    fn write_journal(app: &App) {
        fs::create_dir_all(app.data_dir.join("copy")).unwrap();
        let rows = [
            r#"{"status":"assessed_take","mint":"M1","symbol":"AAA","ts_unix":100,"assessment":{"verdict":"take","conviction":7,"size_mult":1.2,"reasons":["solid volume"]}}"#,
            r#"{"status":"assessed_watch","mint":"M2","symbol":"BBB","ts_unix":200,"assessment":{"verdict":"watch","conviction":4,"size_mult":0.8,"reasons":["thin liquidity"]}}"#,
            r#"{"status":"safety_fail","mint":"M3","symbol":"CCC","ts_unix":300}"#,
            r#"{"status":"assessed_reject","mint":"M4","symbol":"DDD","ts_unix":400,"assessment":{"verdict":"reject","conviction":2,"size_mult":0,"reasons":["no edge"]}}"#,
            "{not json", // corrupt line: skipped, never fatal
        ];
        fs::write(
            app.data_dir.join("copy/candidates.jsonl"),
            format!("{}\n", rows.join("\n")),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn scout_endpoint_counts_sorts_pages_and_searches() {
        let app = test_app("scoutapi");
        write_journal(&app);
        let q = |page: Option<u64>, size: Option<u64>, q: Option<&str>, group: Option<&str>| ScoutQuery {
            page,
            size,
            q: q.map(str::to_string),
            group: group.map(str::to_string),
        };

        // full listing: global counts, newest first, schedule present
        let Json(s) = get_scout(State(app.clone()), Query(q(None, None, None, None)))
            .await
            .unwrap();
        assert_eq!(s["counts"]["take"], 1);
        assert_eq!(s["counts"]["watch"], 1);
        assert_eq!(s["counts"]["reject"], 1);
        assert_eq!(s["counts"]["safety"], 1);
        assert_eq!(s["total"], 4);
        assert_eq!(s["rows"][0]["symbol"], "DDD"); // ts400 newest first
        assert_eq!(s["schedule"], "no agent.yaml");
        assert!(s["last_pass"].is_null());

        // pagination: size2 → pages of2, newest page first, end clamps
        let Json(p1) = get_scout(State(app.clone()), Query(q(Some(1), Some(2), None, None)))
            .await
            .unwrap();
        assert_eq!(p1["rows"].as_array().unwrap().len(), 2);
        assert_eq!(p1["rows"][0]["symbol"], "DDD");
        assert_eq!(p1["pages"], 2);
        let Json(p2) = get_scout(State(app.clone()), Query(q(Some(2), Some(2), None, None)))
            .await
            .unwrap();
        assert_eq!(p2["rows"][1]["symbol"], "AAA");
        let Json(p9) = get_scout(State(app.clone()), Query(q(Some(9), Some(2), None, None)))
            .await
            .unwrap();
        assert_eq!(p9["page"], 2);

        // group filter
        let Json(take) = get_scout(State(app.clone()), Query(q(None, None, None, Some("take"))))
            .await
            .unwrap();
        assert_eq!(take["total"], 1);
        assert_eq!(take["rows"][0]["symbol"], "AAA");

        // search: symbol (case-insensitive) and assessment reasons
        let Json(by_sym) = get_scout(State(app.clone()), Query(q(None, None, Some("ddd"), None)))
            .await
            .unwrap();
        assert_eq!(by_sym["total"], 1);
        let Json(by_why) = get_scout(State(app.clone()), Query(q(None, None, Some("liquidity"), None)))
            .await
            .unwrap();
        assert_eq!(by_why["total"], 1);
        assert_eq!(by_why["rows"][0]["symbol"], "BBB");

        // no match: empty rows, counts stay global
        let Json(none) = get_scout(State(app.clone()), Query(q(None, None, Some("zzzz"), None)))
            .await
            .unwrap();
        assert_eq!(none["total"], 0);
        assert_eq!(none["counts"]["take"], 1);
    }

    fn write_risk(app: &App) {
        fs::write(
            app.config_dir.join("risk.yaml"),
            "# Athena risk limits — OWNER-EDITED ONLY.\n\
             # anti-reward-hacking: the agent cannot move its own goalposts.\n\
             risk_per_trade_frac: 0.005\n\
             max_spot_exposure_frac: 0.5\n\
             per_asset_cap_frac: 0.2\n\
             daily_loss_limit_frac: 0.03\n\
             drawdown_kill_frac: 0.15\n\
             personal_stop_frac: 0.5\n\
             min_order_notional: 5.0\n",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn risk_get_put_preserves_comments_and_validates() {
        let app = test_app("risk");
        write_risk(&app);

        let Json(rc) = get_risk(State(app.clone())).await.unwrap();
        assert!((rc.risk_per_trade_frac - 0.005).abs() < 1e-12);
        assert_eq!(rc.min_order_notional, 5.0);

        // PUT a new value → line-swapped, rule-carrying comments intact
        let mut new = rc.clone();
        new.risk_per_trade_frac = 0.01;
        let Json(_) = put_risk(State(app.clone()), Json(new)).await.unwrap();
        let raw = fs::read_to_string(app.config_dir.join("risk.yaml")).unwrap();
        assert!(raw.contains("anti-reward-hacking"), "comments must survive: {raw}");
        assert!(raw.contains("risk_per_trade_frac: 0.01"), "raw: {raw}");
        let Json(back) = get_risk(State(app.clone())).await.unwrap();
        assert!((back.risk_per_trade_frac - 0.01).abs() < 1e-12);
        assert!((back.min_order_notional - 5.0).abs() < 1e-12);

        // fat-finger guard: a fraction above1 is refused…
        let mut bad = back.clone();
        bad.max_spot_exposure_frac = 2.0;
        let err = put_risk(State(app.clone()), Json(bad)).await;
        assert_eq!(err.unwrap_err().0, StatusCode::BAD_REQUEST);
        // …and the file keeps its last good value
        let Json(unchanged) = get_risk(State(app)).await.unwrap();
        assert!((unchanged.risk_per_trade_frac - 0.01).abs() < 1e-12);
    }

    #[tokio::test]
    async fn candidates_post_get_and_survive_restart() {
        let app = test_app("cand");
        let cand = Candidate {
            id: String::new(),
            category: "crypto".into(),
            subcategory: Some("memecoins".into()),
            symbol: "SOMECOIN".into(),
            name: "Some Coin".into(),
            source_ids: vec!["fomo-family".into()],
            summary: "trending among follows; passed rug checks".into(),
            state: CandidateState::Qualified,
            found_at: Utc::now(),
        };
        let Json(saved) = post_candidate(State(app.clone()), Json(cand)).await.unwrap();
        assert!(!saved.id.is_empty());
        let Json(all) = get_candidates(State(app.clone())).await.unwrap();
        assert_eq!(all.len(), 1);

        // "restart": a fresh App over the same dirs rehydrates the queue
        let reloaded = build_app(app.config_dir.clone(), app.data_dir.clone());
        assert_eq!(reloaded.candidates.read().unwrap().len(), 1);
        assert_eq!(reloaded.candidates.read().unwrap()[0].symbol, "SOMECOIN");
    }
}
