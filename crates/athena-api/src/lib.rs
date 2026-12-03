//! The API — v2's only door (RESTART.md).
//!
//! The UI is a client of this API; jobs are too. Everything the owner
//! manages (rules, variables, models, keys, sources, toggles) goes through
//! here, so "manageable from the UI" is a property of the system, not of
//! individual screens.
//!
//! Auth (v1's session pattern) plugs in before the v2 daemon swap — the
//! routes below are the surface, not yet a live server.

use axum::{
    extract::{Json, State},
    http::StatusCode,
    routing::get,
    Router,
};
use athena_core::config::{CategoryTree, ModelAssignments, SourceRegistry};
use athena_core::{JobState, JobStatus};
use std::path::PathBuf;

#[derive(Clone)]
pub struct ApiState {
    pub config_dir: PathBuf,
}

type ApiResult<T> = Result<Json<T>, (StatusCode, String)>;

fn internal(err: String) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err)
}

/// The v2 route table.
pub fn router(config_dir: PathBuf) -> Router {
    Router::new()
        .route("/api/categories", get(get_categories).put(put_categories))
        .route("/api/sources", get(get_sources).put(put_sources))
        .route("/api/models", get(get_models).put(put_models))
        .route("/api/jobs", get(get_jobs))
        .with_state(ApiState { config_dir })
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

/// Status of the four job boxes. Stubs until the v2 daemon wires them.
async fn get_jobs(State(_s): State<ApiState>) -> ApiResult<Vec<JobStatus>> {
    let ids = ["scout", "trade", "strategies", "trash"];
    Ok(Json(
        ids.iter()
            .map(|id| JobStatus {
                id: (*id).to_string(),
                state: JobState::Stopped,
                detail: "v2 wiring in progress".to_string(),
                last_run: None,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One dir per test — parallel tests sharing a dir would race on the
    /// fixture write (the failure this replaced).
    fn fixture(name: &str) -> ApiState {
        let dir = std::env::temp_dir().join(format!("athena-api-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("categories.yaml"),
            "categories:\n  - id: stocks\n    name: Stocks\n    enabled: true\n",
        )
        .unwrap();
        ApiState { config_dir: dir }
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
    }
}
