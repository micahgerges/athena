//! The API — v2's only door (RESTART.md).
//!
//! The UI is a client of this API; jobs are too. Everything the owner
//! manages (rules, variables, models, keys, sources, toggles) goes through
//! here, so "manageable from the UI" is a property of the system, not of
//! individual screens.
//!
//! Auth (v1's session pattern) plugs in before any non-localhost exposure —
//! the v2 daemon binds 127.0.0.1 until then.

use axum::{
    extract::{Json, Path as AxPath, Query, State},
    http::StatusCode,
    routing::{get, post},
    Router,
};
use athena_core::config::{CategoryTree, ModelAssignments, SourceRegistry};
use athena_core::{Candidate, JobState, JobStatus, Rejection, RejectionKind};
use athena_trash::TrashLog;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

/// The four job boxes, in pipeline order.
pub const JOB_IDS: [&str; 4] = ["scout", "trade", "strategies", "trash"];

#[derive(Clone)]
pub struct ApiState {
    pub config_dir: PathBuf,
    /// Live job status, written by the job loops, read by `/api/jobs`.
    pub jobs: Arc<RwLock<HashMap<String, JobStatus>>>,
    /// Pause flags — one per job; the loops check them every tick.
    pub controls: Arc<HashMap<String, Arc<AtomicBool>>>,
    /// Qualified candidates queued for trade.
    pub candidates: Arc<RwLock<Vec<Candidate>>>,
    pub candidates_path: PathBuf,
    pub trash: TrashLog,
}

impl ApiState {
    pub fn new(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        let mut jobs = HashMap::new();
        let mut controls = HashMap::new();
        for id in JOB_IDS {
            jobs.insert(
                id.to_string(),
                JobStatus {
                    id: id.to_string(),
                    state: JobState::Stopped,
                    detail: "not started".into(),
                    last_run: None,
                },
            );
            controls.insert(id.to_string(), Arc::new(AtomicBool::new(false)));
        }
        let v2 = data_dir.join("v2");
        let candidates_path = v2.join("candidates.jsonl");
        // Restart-safe: rehydrate whatever the last run queued.
        let candidates = load_jsonl(&candidates_path);
        Self {
            config_dir,
            jobs: Arc::new(RwLock::new(jobs)),
            controls: Arc::new(controls),
            candidates: Arc::new(RwLock::new(candidates)),
            candidates_path,
            trash: TrashLog::new(v2.join("trash.jsonl")),
        }
    }
}

fn load_jsonl<T: for<'de> serde::Deserialize<'de>>(path: &PathBuf) -> Vec<T> {
    std::fs::read_to_string(path)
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
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())
}

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

fn internal(err: String) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err)
}

fn not_found(msg: String) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, msg)
}

fn now_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos}")
}

/// The v2 route table.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/health", get(get_health))
        .route("/api/categories", get(get_categories).put(put_categories))
        .route("/api/sources", get(get_sources).put(put_sources))
        .route("/api/models", get(get_models).put(put_models))
        .route("/api/jobs", get(get_jobs))
        .route("/api/jobs/{id}/pause", post(pause_job))
        .route("/api/jobs/{id}/resume", post(resume_job))
        .route("/api/trash", get(get_trash).post(post_trash))
        .route("/api/candidates", get(get_candidates).post(post_candidate))
        .with_state(state)
}

// ------------------------------------------------------------------ health

async fn get_health(State(_s): State<ApiState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "service": "athena-v2" }))
}

// ------------------------------------------------------------- categories

async fn get_categories(State(s): State<ApiState>) -> ApiResult<CategoryTree> {
    CategoryTree::load(&s.config_dir.join("categories.yaml"))
        .map(Json)
        .map_err(internal)
}

async fn put_categories(
    State(s): State<ApiState>,
    Json(tree): Json<CategoryTree>,
) -> ApiResult<CategoryTree> {
    tree.save(&s.config_dir.join("categories.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(tree))
}

// ----------------------------------------------------------------- sources

async fn get_sources(State(s): State<ApiState>) -> ApiResult<SourceRegistry> {
    SourceRegistry::load(&s.config_dir.join("sources.yaml"))
        .map(Json)
        .map_err(internal)
}

async fn put_sources(
    State(s): State<ApiState>,
    Json(reg): Json<SourceRegistry>,
) -> ApiResult<SourceRegistry> {
    reg.save(&s.config_dir.join("sources.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(reg))
}

// ------------------------------------------------------------------ models

async fn get_models(State(s): State<ApiState>) -> ApiResult<ModelAssignments> {
    ModelAssignments::load(&s.config_dir.join("models.yaml"))
        .map(Json)
        .map_err(internal)
}

async fn put_models(
    State(s): State<ApiState>,
    Json(m): Json<ModelAssignments>,
) -> ApiResult<ModelAssignments> {
    m.save(&s.config_dir.join("models.yaml"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(Json(m))
}

// -------------------------------------------------------------------- jobs

/// Status of the four job boxes, in pipeline order.
async fn get_jobs(State(s): State<ApiState>) -> ApiResult<Vec<JobStatus>> {
    let jobs = s.jobs.read().unwrap();
    Ok(Json(
        JOB_IDS
            .iter()
            .filter_map(|id| jobs.get(*id).cloned())
            .collect(),
    ))
}

async fn pause_job(
    State(s): State<ApiState>,
    AxPath(id): AxPath<String>,
) -> ApiResult<JobStatus> {
    let flag = s
        .controls
        .get(&id)
        .ok_or_else(|| not_found(format!("unknown job `{id}`")))?;
    flag.store(true, Ordering::SeqCst);
    let mut jobs = s.jobs.write().unwrap();
    let st = jobs
        .get_mut(&id)
        .ok_or_else(|| internal(format!("job `{id}` has no status entry")))?;
    st.state = JobState::Stopped;
    st.detail = "paused".into();
    Ok(Json(st.clone()))
}

async fn resume_job(
    State(s): State<ApiState>,
    AxPath(id): AxPath<String>,
) -> ApiResult<JobStatus> {
    let flag = s
        .controls
        .get(&id)
        .ok_or_else(|| not_found(format!("unknown job `{id}`")))?;
    flag.store(false, Ordering::SeqCst);
    let mut jobs = s.jobs.write().unwrap();
    let st = jobs
        .get_mut(&id)
        .ok_or_else(|| internal(format!("job `{id}` has no status entry")))?;
    st.state = JobState::Running;
    st.detail = "resumed — next tick takes over".into();
    Ok(Json(st.clone()))
}

// ------------------------------------------------------------------- trash

#[derive(Deserialize)]
struct TrashQuery {
    kind: Option<RejectionKind>,
}

async fn get_trash(
    State(s): State<ApiState>,
    Query(q): Query<TrashQuery>,
) -> ApiResult<Vec<Rejection>> {
    let rows = match q.kind {
        Some(kind) => s.trash.list_kind(kind).map_err(internal)?,
        None => s.trash.list().map_err(internal)?,
    };
    Ok(Json(rows))
}

async fn post_trash(State(s): State<ApiState>, Json(mut r): Json<Rejection>) -> ApiResult<Rejection> {
    if r.id.trim().is_empty() {
        r.id = now_id("rej");
    }
    r.ts = chrono::Utc::now(); // receipt time — the log is append-only truth
    s.trash.record(&r).map_err(internal)?;
    Ok(Json(r))
}

// -------------------------------------------------------------- candidates

async fn get_candidates(State(s): State<ApiState>) -> ApiResult<Vec<Candidate>> {
    Ok(Json(s.candidates.read().unwrap().clone()))
}

async fn post_candidate(
    State(s): State<ApiState>,
    Json(mut c): Json<Candidate>,
) -> ApiResult<Candidate> {
    if c.id.trim().is_empty() {
        c.id = now_id("cand");
    }
    if c.found_at.timestamp() == 0 {
        c.found_at = chrono::Utc::now();
    }
    let mut all = s.candidates.write().unwrap();
    all.push(c.clone());
    // Persist inside the write lock: one writer, no interleaved appends.
    append_jsonl(&s.candidates_path, &c).map_err(internal)?;
    Ok(Json(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One dir per test — parallel tests sharing a dir would race on the
    /// fixture write (the failure this replaced).
    fn fixture(name: &str) -> ApiState {
        let dir = std::env::temp_dir().join(format!("athena-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(
            dir.join("config/categories.yaml"),
            "categories:\n  - id: stocks\n    name: Stocks\n    enabled: true\n",
        )
        .unwrap();
        ApiState::new(dir.join("config"), dir.join("data"))
    }

    #[tokio::test]
    async fn categories_get_serves_yaml_as_json() {
        let Json(tree) = get_categories(State(fixture("get"))).await.unwrap();
        assert_eq!(tree.categories[0].id, "stocks");
    }

    #[tokio::test]
    async fn categories_put_round_trips_through_disk() {
        let s = fixture("put");
        let mut tree = CategoryTree::load(&s.config_dir.join("categories.yaml")).unwrap();
        tree.categories[0].enabled = false;
        let Json(_) = put_categories(State(s.clone()), Json(tree)).await.unwrap();
        let reloaded = CategoryTree::load(&s.config_dir.join("categories.yaml")).unwrap();
        assert!(!reloaded.categories[0].enabled);
    }

    #[tokio::test]
    async fn jobs_lists_the_four_boxes() {
        let Json(jobs) = get_jobs(State(fixture("jobs"))).await.unwrap();
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, vec!["scout", "trade", "strategies", "trash"]);
        assert!(jobs.iter().all(|j| j.state == JobState::Stopped));
    }

    #[tokio::test]
    async fn pause_and_resume_flip_the_flag_and_status() {
        let s = fixture("pause");
        let Json(paused) = pause_job(State(s.clone()), AxPath("scout".into()))
            .await
            .unwrap();
        assert_eq!(paused.state, JobState::Stopped);
        assert!(s.controls["scout"].load(Ordering::SeqCst));
        assert_eq!(paused.detail, "paused");

        let Json(back) = resume_job(State(s.clone()), AxPath("scout".into()))
            .await
            .unwrap();
        assert_eq!(back.state, JobState::Running);
        assert!(!s.controls["scout"].load(Ordering::SeqCst));

        let err = pause_job(State(s), AxPath("nope".into())).await;
        assert_eq!(err.unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn trash_post_then_get_round_trips_with_the_reason() {
        let s = fixture("trash");
        let rejection = Rejection {
            id: String::new(), // server fills it
            kind: RejectionKind::Strategy,
            subject_id: "mom20-flip".into(),
            reason: "negative expectancy in10/12 walk-forward windows".into(),
            decided_by: "strategies".into(),
            ts: chrono::Utc::now(),
        };
        let Json(saved) = post_trash(State(s.clone()), Json(rejection)).await.unwrap();
        assert!(!saved.id.is_empty());

        let Json(all) = get_trash(State(s.clone()), Query(TrashQuery { kind: None }))
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].reason.contains("walk-forward"));

        let Json(strats) = get_trash(
            State(s.clone()),
            Query(TrashQuery {
                kind: Some(RejectionKind::Strategy),
            }),
        )
        .await
        .unwrap();
        assert_eq!(strats.len(), 1);
        let Json(other) = get_trash(
            State(s),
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
        let s = fixture("cand");
        let cand = Candidate {
            id: String::new(),
            category: "crypto".into(),
            subcategory: Some("memecoins".into()),
            symbol: "SOMECOIN".into(),
            name: "Some Coin".into(),
            source_ids: vec!["fomo-family".into()],
            summary: "trending among follows; passed rug checks".into(),
            state: athena_core::CandidateState::Qualified,
            found_at: chrono::Utc::now(),
        };
        let Json(saved) = post_candidate(State(s.clone()), Json(cand)).await.unwrap();
        assert!(!saved.id.is_empty());

        let Json(all) = get_candidates(State(s.clone())).await.unwrap();
        assert_eq!(all.len(), 1);

        // "restart": a fresh state over the same dirs rehydrates the queue
        let reloaded = ApiState::new(s.config_dir.clone(), s.config_dir.parent().unwrap().join("data"));
        let rows = reloaded.candidates.read().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol, "SOMECOIN");
    }
}
