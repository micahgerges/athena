use super::*;

/// Controls need a token: env var wins, else root .env. No token = GETs
/// work, POSTs are locked (fail closed, never open controls on a LAN).
pub fn resolve_token() -> Option<String> {
    if let Ok(v) = fs::read_to_string("/app/.env") {
        for line in v.lines() {
            if let Some(rest) = line.strip_prefix("DASHBOARD_TOKEN=") {
                let t = rest.trim().trim_matches('"').to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
    }
    std::env::var("DASHBOARD_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
}

/// constant-time compare for key checks (no early-out on content)
pub fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);

/// Random-seeded session id (RandomState is OS-seeded per process).
pub fn new_session_id(app: &App) -> String {
    use std::hash::{BuildHasher, Hash, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    app.token.as_deref().unwrap_or("").hash(&mut h);
    nanos.hash(&mut h);
    std::process::id().hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn session_ok(app: &App, id: &str) -> bool {
    let Ok(mut map) = app.sessions.lock() else {
        return false; // poisoned lock = fail closed
    };
    let now = Instant::now();
    map.retain(|_, t| now.duration_since(*t) < SESSION_TTL);
    map.contains_key(id)
}

pub fn sessions_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("sessions.json")
}

/// Sessions survive restarts/deploys: an in-memory-only map logged
/// every open tab out on each deploy — the owner's prompt loop.
pub fn load_sessions(data_dir: &std::path::Path) -> HashMap<String, Instant> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string(sessions_path(data_dir)) else {
        return out;
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, u64>>(&raw) else {
        return out;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for (id, ts) in map {
        let age = now.saturating_sub(ts);
        if age < SESSION_TTL.as_secs() {
            out.insert(id, Instant::now() - Duration::from_secs(age));
        }
    }
    out
}

pub fn persist_sessions(app: &App) {
    let Ok(map) = app.sessions.lock() else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let out: HashMap<String, u64> = map
        .iter()
        .map(|(id, t)| (id.clone(), now.saturating_sub(t.elapsed().as_secs())))
        .collect();
    if let Ok(json) = serde_json::to_string(&out) {
        let _ = fs::write(sessions_path(&app.data_dir), json);
    }
}

pub fn cookie_session(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("athena_session=").map(str::to_string))
}

/// Any request counts as authed with: a live session cookie (browser
/// login), a valid x-athena-token header (scripts/curl), or no key
/// configured at all (open dev mode).
pub fn authed(app: &App, headers: &HeaderMap) -> bool {
    if app.token.is_none() {
        return true;
    }
    if let Some(got) = headers.get("x-athena-token").and_then(|v| v.to_str().ok()) {
        if let Some(exp) = app.token.as_deref() {
            if !got.is_empty() && ct_eq(got, exp) {
                return true;
            }
        }
    }
    if let Some(id) = cookie_session(headers) {
        return session_ok(app, &id);
    }
    false
}

/// Control POSTs — fail closed: no key configured = FORBIDDEN (unchanged
/// from the original LAN policy), otherwise header OR session cookie.
pub fn authorize(app: &App, headers: &HeaderMap) -> Result<(), StatusCode> {
    let expected = app.token.as_ref().ok_or(StatusCode::FORBIDDEN)?;
    if let Some(got) = headers.get("x-athena-token").and_then(|v| v.to_str().ok()) {
        if ct_eq(got, expected) {
            return Ok(());
        }
    }
    if let Some(id) = cookie_session(headers) {
        if session_ok(app, &id) {
            return Ok(());
        }
    }
    Err(StatusCode::UNAUTHORIZED)
}


/// POST /api/login {token} → HttpOnly session cookie (the login page).
/// Throttled:5 consecutive failures →30s lockout.
pub async fn h_login(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    {
        let mut f = app.login_fails.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = f.until {
            if Instant::now() < t {
                return (StatusCode::TOO_MANY_REQUESTS, "too many attempts — wait").into_response();
            }
            f.fails = 0;
            f.until = None;
        }
    }
    let provided = body.get("token").and_then(|v| v.as_str()).unwrap_or("");
    let ok = match app.token.as_deref() {
        Some(exp) => ct_eq(provided, exp),
        None => true, // no key configured = open mode
    };
    if !ok {
        let mut f = app.login_fails.lock().unwrap_or_else(|e| e.into_inner());
        f.fails += 1;
        if f.fails >= 5 {
            f.until = Some(Instant::now() + Duration::from_secs(30));
            f.fails = 0;
        }
        return (StatusCode::UNAUTHORIZED, "wrong key").into_response();
    }
    app.login_fails
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .fails = 0;
    let id = new_session_id(&app);
    app.sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), Instant::now());
    persist_sessions(&app);   // survive restarts/deploys
    // Secure only behind TLS (Cloudflare sets x-forwarded-proto) — plain
    // LAN http must still work
    let secure = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) == Some("https");
    let cookie = format!(
        "athena_session={id}; Path=/; HttpOnly; SameSite=Lax{}",
        if secure { "; Secure" } else { "" }
    );
    println!("[auth] dashboard login ok");
    ([(axum::http::header::SET_COOKIE, cookie)], ctl_ok(json!({ "ok": true }))).into_response()
}

/// POST /api/logout → revokes the session + clears the cookie.
pub async fn h_logout(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Some(id) = cookie_session(&headers) {
        app.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        persist_sessions(&app);
        println!("[auth] dashboard logout");
    }
    let cookie = "athena_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0";
    (
        [(axum::http::header::SET_COOKIE, cookie)],
        ctl_ok(json!({ "ok": true })),
    )
        .into_response()
}

/// GET /api/auth — public probe for the login page.
pub async fn h_auth(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    Json(json!({ "authed": authed(&app, &headers) }))
}

/// Blanket gate: every /api/* needs auth except login/logout/probe.
/// The app shell (/) and vendor assets stay public (the login page
/// needs them); they contain no data.
pub async fn auth_gate(
    State(app): State<Arc<App>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    let open = !path.starts_with("/api/")
        || path == "/api/login"
        || path == "/api/logout"
        || path == "/api/auth";
    if open || authed(&app, req.headers()) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "auth required").into_response()
    }
}
