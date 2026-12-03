use super::*;

/// Strategies library (Settings-free user content): stored on the data
/// volume so it survives browsers/deploys. GET lists, POST adds or
/// {delete: id} removes — behind the auth gate + authorize on writes.
pub fn strategies_path(app: &App) -> PathBuf {
    app.data_dir.join("strategies.json")
}

pub fn load_strategies(app: &App) -> Vec<serde_json::Value> {
    fs::read_to_string(strategies_path(app))
        .ok()
        .and_then(|r| serde_json::from_str::<Vec<serde_json::Value>>(&r).ok())
        .unwrap_or_default()
}

pub fn short_url_label(url: &str) -> String {
    let u = url.trim_start_matches("https://").trim_start_matches("http://");
    let host = u.split(['/', '?']).next().unwrap_or("link");
    match u.split_once('/') {
        Some((_, rest)) if !rest.is_empty() => format!(
            "{} / {}", host,
            rest.chars().take(44).collect::<String>()
        ),
        _ => host.to_string(),
    }
}

pub async fn h_strategies(
    State(app): State<Arc<App>>,
) -> Json<Vec<serde_json::Value>> {
    Json(load_strategies(&app))
}

pub async fn h_strategies_post(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let mut list = load_strategies(&app);
    // status workflow: {id, status} — idea → candidate → testing → proven → live
    if let (Some(id), Some(st)) = (
        body.get("id").and_then(|v| v.as_str()),
        body.get("status").and_then(|v| v.as_str()),
    ) {
        const ALLOWED: [&str; 5] = ["idea", "candidate", "testing", "proven", "live"];
        if !ALLOWED.contains(&st) {
            return (StatusCode::BAD_REQUEST, "bad status").into_response();
        }
        let found = list.iter_mut().find(|s| {
            s.get("id").and_then(|i| i.as_str()) == Some(id)
        });
        match found {
            Some(entry) => entry["status"] = json!(st),
            None => return (StatusCode::NOT_FOUND, "no such strategy").into_response(),
        }
        let payload = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into());
        if let Err(e) = fs::write(strategies_path(&app), payload) {
            return (StatusCode::CONFLICT, format!("write failed: {e}")).into_response();
        }
        return ctl_ok(json!({ "ok": true, "list": list }));
    }
    if let Some(id) = body.get("delete").and_then(|v| v.as_str()) {
        list.retain(|s| s.get("id").and_then(|i| i.as_str()) != Some(id));
    } else {
        let url = body
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(2000)
            .collect::<String>();
        let title = body
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(200)
            .collect::<String>();
        let notes = body
            .get("notes")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(4000)
            .collect::<String>();
        let tags: Vec<String> = body
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str())
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty() && t.len() <= 30)
                    .take(10)
                    .collect()
            })
            .unwrap_or_default();
        if url.is_empty() && title.is_empty() {
            return (StatusCode::BAD_REQUEST, "need a link or a title").into_response();
        }
        let now = Utc::now();
        let label = if title.is_empty() {
            short_url_label(&url)
        } else {
            title
        };
        list.insert(
            0,
            json!({
                "id": format!("{:x}", now.timestamp_millis()),
                "title": label,
                "url": url,
                "tags": tags,
                "notes": notes,
                "status": "idea",
                "created": now.to_rfc3339(),
            }),
        );
    }
    let payload = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into());
    if let Err(e) = fs::write(strategies_path(&app), payload) {
        return (StatusCode::CONFLICT, format!("write failed: {e}")).into_response();
    }
    ctl_ok(json!({ "ok": true, "list": list }))
}
