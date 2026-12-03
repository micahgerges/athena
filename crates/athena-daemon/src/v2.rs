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
