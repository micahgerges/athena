use super::*;

/// API keys the Settings page may manage — an ALLOWLIST so the POST
/// can never write an arbitrary filename anywhere.
pub const SETTINGS_KEYS: [&str; 7] = [
    "FOMOAPI_KEY",
    "LSE_API_KEY",
    "HELIUS_API_KEY",
    "LLM_BASE_URL",
    "LLM_KEY",
    "LLM_MODEL",
    "FOMO_HANDLE",
];

/// Values shown IN FULL (not last-4) — they aren't credentials: a
/// username and non-secret brain config.
const CLEAR_KEYS: [&str; 3] = ["FOMO_HANDLE", "LLM_MODEL", "LLM_BASE_URL"];

pub fn keys_store(app: &App) -> PathBuf {
    app.data_dir.join("api_keys.json")
}

pub fn load_keys(app: &App) -> serde_json::Value {
    fs::read_to_string(keys_store(app))
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Effective key + source: the Settings store OVERRIDES env (a key
/// entered in the UI must take effect; Clear falls back to env/.env).
pub fn effective_key(name: &str, store: &serde_json::Value) -> (String, &'static str) {
    if let Some(s) = store.get(name).and_then(|x| x.as_str()) {
        if !s.is_empty() {
            return (s.to_string(), "settings");
        }
    }
    if let Ok(v) = std::env::var(name) {
        if !v.is_empty() {
            return (v, "env");
        }
    }
    if let Ok(raw) = fs::read_to_string("/app/.env") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix(&format!("{name}=")) {
                let v = rest.trim().trim_matches('"');
                if !v.is_empty() {
                    return (v.to_string(), ".env");
                }
            }
        }
    }
    (String::new(), "")
}

/// Presence + last-4 + source only — full values never leave the server.
pub async fn h_settings_get(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let keys = load_keys(&app);
    let out: serde_json::Map<String, serde_json::Value> = SETTINGS_KEYS
        .iter()
        .map(|k| {
            let (mut v, mut src) = effective_key(k, &keys);
            // the fomo handle also has a config-file home (agent.yaml) —
            // surface it so the UI shows what's ACTUALLY pulling follows
            if v.is_empty() && *k == "FOMO_HANDLE" {
                if let Ok(raw) = fs::read_to_string(app.config_dir.join("agent.yaml")) {
                    if let Ok(y) = serde_yaml::from_str::<serde_yaml::Value>(&raw) {
                        let h = y
                            .get("fomo")
                            .and_then(|f| f.get("handle"))
                            .and_then(|x| x.as_str());
                        if let Some(h) = h {
                            if !h.is_empty() {
                                v = h.to_string();
                                src = "agent.yaml";
                            }
                        }
                    }
                }
            }
            let set = !v.is_empty();
            let hint = if !set {
                String::new()
            } else if CLEAR_KEYS.contains(k) {
                v.clone()
            } else if v.len() > 4 {
                format!("••••{}", &v[v.len() - 4..])
            } else {
                "••••".into()
            };
            ((*k).to_string(), json!({ "set": set, "hint": hint, "src": src }))
        })
        .collect();
    ctl_ok(json!({ "keys": out }))
}

pub async fn h_settings_post(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let name = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
    if !SETTINGS_KEYS.contains(&name) {
        return (StatusCode::BAD_REQUEST, "unknown key").into_response();
    }
    let value = body
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut keys = load_keys(&app);
    if value.is_empty() {
        keys.as_object_mut().map(|m| m.remove(name));
    } else {
        keys[name] = json!(value);
    }
    let payload = serde_json::to_string_pretty(&keys).unwrap_or_else(|_| "{}".into());
    if let Err(e) = fs::write(keys_store(&app), payload) {
        return (StatusCode::CONFLICT, format!("write failed: {e}")).into_response();
    }
    // name + action only — never the value
    println!(
        "[settings] key {name} {}",
        if value.is_empty() { "cleared" } else { "updated" }
    );
    ctl_ok(json!({ "ok": true, "key": name, "set": !value.is_empty() }))
}
