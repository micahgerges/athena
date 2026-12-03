//! Athena daemon CLI — status / pause / resume / kill / heartbeat / serve.
//!
//! `serve` runs the web dashboard + heartbeat in one process (the M0.5
//! observability surface). The decision engine (M2) will subscribe to the
//! same kill/pause flags these controls manage.

mod bars;
mod chat;
mod notify;
mod paper;
mod poller;
mod scout;
mod summary;

use anyhow::{bail, Context, Result};
use athena_journal::Journal;
use athena_risk::{KillSwitch, RiskConfig, RiskState};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use clap::{Parser, Subcommand};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DASHBOARD_PAGE: &str = include_str!("dashboard.html");
const CHART_LIB: &str = include_str!("vendor/lightweight-charts.standalone.production.js");
const KLINE_LIB: &str = include_str!("vendor/klinecharts.min.js");

#[derive(Parser)]
#[command(
    name = "athena",
    about = "Athena trading harness — controls, status, dashboard",
    version
)]
struct Cli {
    /// Config directory (risk.yaml etc.)
    #[arg(long, global = true, env = "CONFIG_DIR", default_value = "/app/config")]
    config_dir: PathBuf,
    /// State directory (state.json, KILL flag, state.db) — THE brain
    #[arg(long, global = true, env = "DATA_DIR", default_value = "/app/data")]
    data_dir: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print harness state (kill, pause, limits, journal).
    Status,
    /// Pause all new risk-taking (kill switch untouched).
    Pause {
        #[arg(long, default_value = "manual pause")]
        reason: String,
    },
    /// Clear the pause flag (does NOT re-arm the kill switch).
    Resume,
    /// Trip (default) or re-arm the kill switch. Re-arm is human-only.
    Kill {
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        rearm: bool,
    },
    /// Run the heartbeat loop only (no dashboard): persist state, journal.
    Heartbeat {
        #[arg(long, default_value_t = 30)]
        interval: u64,
    },
    /// Serve the web dashboard + heartbeat (the M0.5 observability surface).
    Serve {
        #[arg(long, default_value = "127.0.0.1:7788")]
        bind: String,
        #[arg(long, default_value_t = 30)]
        interval: u64,
    },
    /// Send a test notification (dry-run unless data/notify.live exists),
    /// or toggle LIVE mode with body {"live": bool} (settings switch).
    Notify {
        #[arg(long)]
        message: String,
        #[arg(long, default_value = "test")]
        kind: String,
    },
    /// Fetch public OHLC bars (keyless Kraken) into data/bars.db.
    FetchBars {
        #[arg(long)]
        pair: String,
        #[arg(long, default_value_t = 60)]
        interval: u32,
    },
    /// Evaluate the paper engine once (--force ignores the new-bar gate).
    PaperTick {
        #[arg(long)]
        force: bool,
    },
    /// Build/send the daily summary (the heartbeat schedules it at 09:00 NY).
    Summary {
        /// Print the summary without sending
        #[arg(long)]
        print: bool,
        /// Send immediately, skipping quiet hours + cooldown (test path)
        #[arg(long)]
        send_now: bool,
    },
    /// Poll tracked wallets once via Helius (the heartbeat polls on interval).
    CopyPoll,
}

struct Ctx {
    config: RiskConfig,
    state_path: PathBuf,
    state: RiskState,
    kill: KillSwitch,
    journal: Journal,
    notify: notify::NotifyConfig,
}

fn load_ctx(config_dir: &Path, data_dir: &Path) -> Result<Ctx> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;

    let config = RiskConfig::load(&config_dir.join("risk.yaml")).context("loading config/risk.yaml")?;
    let notify_cfg = notify::NotifyConfig::load(&config_dir.join("notifications.yaml"));

    let state_path = data_dir.join("state.json");
    let state = if state_path.exists() {
        RiskState::load(&state_path).context("loading data/state.json")?
    } else {
        let fresh = RiskState {
            day: Utc::now().date_naive(),
            daily_pnl: 0.0,
            hwm_equity: 0.0,
            stake_funded: 0.0,
            paused: false,
            updated_at: Utc::now(),
        };
        fresh.save(&state_path)?;
        fresh
    };

    let kill = KillSwitch::new(data_dir);
    let journal = Journal::open(&data_dir.join("state.db"))?;
    Ok(Ctx {
        config,
        state_path,
        state,
        kill,
        journal,
        notify: notify_cfg,
    })
}

fn save_state(ctx: &mut Ctx) -> Result<()> {
    ctx.state.updated_at = Utc::now();
    ctx.state.save(&ctx.state_path)?;
    Ok(())
}

fn print_status(ctx: &Ctx) {
    let kill_line = match ctx.kill.tripped() {
        Some(k) => format!("TRIPPED — \"{}\" at {}", k.reason, k.tripped_at.to_rfc3339()),
        None => "armed (no trip)".into(),
    };
    println!("athena status @ {}", Utc::now().to_rfc3339());
    println!("  kill switch : {}", kill_line);
    println!(
        "  paused      : {}",
        if ctx.state.paused { "YES — no new risk" } else { "no" }
    );
    println!("  hwm equity  : {:.2}", ctx.state.hwm_equity);
    println!("  daily pnl   : {:.2}", ctx.state.daily_pnl);
    println!(
        "  limits      : risk/trade {:.2}% · asset cap {:.0}% · daily {:.0}% · drawdown kill {:.0}% · personal stop {:.0}% · min order {:.0}",
        ctx.config.risk_per_trade_frac * 100.0,
        ctx.config.per_asset_cap_frac * 100.0,
        ctx.config.daily_loss_limit_frac * 100.0,
        ctx.config.drawdown_kill_frac * 100.0,
        ctx.config.personal_stop_frac * 100.0,
        ctx.config.min_order_notional,
    );
    match ctx.journal.count() {
        Ok(n) => println!("  journal     : {} events", n),
        Err(e) => println!("  journal     : ERROR {e}"),
    }
}

/// Fire-and-forget alert; notify::send logs everything itself and the flood
/// rules (cooldown/quiet/dry-run) live there. Never fails the caller.
fn notify_async(cfg: notify::NotifyConfig, kind: &str, message: String) {
    let kind = kind.to_string();
    tokio::spawn(async move {
        let res = tokio::task::spawn_blocking(move || notify::send(&cfg, &kind, &message)).await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => println!("[notify] skipped: {e}"),
            Err(e) => println!("[notify] join error: {e}"),
        }
    });
}

// ---------------------------------------------------------------------------
// Dashboard (axum)
// ---------------------------------------------------------------------------

struct App {
    config_dir: PathBuf,
    data_dir: PathBuf,
    token: Option<String>,
    /// browser sessions from POST /api/login (id → created instant)
    sessions: Mutex<HashMap<String, Instant>>,
    /// login brute-force throttle
    login_fails: Mutex<LoginFails>,
}

#[derive(Default)]
struct LoginFails {
    fails: u32,
    until: Option<Instant>,
}

/// Controls need a token: env var wins, else root .env. No token = GETs
/// work, POSTs are locked (fail closed, never open controls on a LAN).
fn resolve_token() -> Option<String> {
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
fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);

/// Random-seeded session id (RandomState is OS-seeded per process).
fn new_session_id(app: &App) -> String {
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

fn session_ok(app: &App, id: &str) -> bool {
    let Ok(mut map) = app.sessions.lock() else {
        return false; // poisoned lock = fail closed
    };
    let now = Instant::now();
    map.retain(|_, t| now.duration_since(*t) < SESSION_TTL);
    map.contains_key(id)
}

fn sessions_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("sessions.json")
}

/// Sessions survive restarts/deploys: an in-memory-only map logged
/// every open tab out on each deploy — the owner's prompt loop.
fn load_sessions(data_dir: &std::path::Path) -> HashMap<String, Instant> {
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

fn persist_sessions(app: &App) {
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

fn cookie_session(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("athena_session=").map(str::to_string))
}

/// Any request counts as authed with: a live session cookie (browser
/// login), a valid x-athena-token header (scripts/curl), or no key
/// configured at all (open dev mode).
fn authed(app: &App, headers: &HeaderMap) -> bool {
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
fn authorize(app: &App, headers: &HeaderMap) -> Result<(), StatusCode> {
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

fn ctx_of(app: &App) -> Result<Ctx, StatusCode> {
    load_ctx(&app.config_dir, &app.data_dir).map_err(|e| {
        eprintln!("request ctx error: {e:#}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

async fn h_index() -> Html<&'static str> {
    Html(DASHBOARD_PAGE)
}

/// Newest readiness verdict + PBO values, parsed from report files
/// (the dashboard's "is it ready / is it overfit" headline).
fn bench_verdicts(data_dir: &Path) -> serde_json::Value {
    let mut readiness = json!({"verdict": Value::Null, "candidate": Value::Null});
    let mut pbo: Vec<serde_json::Value> = Vec::new();
    let d = data_dir.join("bench");
    let newest = |prefix: &str| -> Option<PathBuf> {
        let rd = fs::read_dir(&d).ok()?;
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with(prefix) && n.ends_with(".md"))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        files.pop()
    };
    if let Some(path) = newest("readiness-") {
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("## OVERALL: ") {
                    readiness["verdict"] = json!(v.trim());
                }
                if let Some(v) = line.strip_prefix("**CANDIDATE: ") {
                    readiness["candidate"] = json!(v.trim_end_matches('*'));
                }
            }
        }
    }
    if let Some(path) = newest("pbo-") {
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                // - **BTC/USDT**: PBO = **0.3582** over ...
                let parts: Vec<&str> = line.split("**").collect();
                if line.starts_with("- **") && parts.len() >= 4 {
                    let pair = parts[1].replace("/USDT", "");
                    if let Ok(v) = parts[3].parse::<f64>() {
                        pbo.push(json!({"pair": pair, "pbo": format!("{v:.2}")}));
                    }
                }
            }
        }
    }
    json!({"readiness": readiness, "pbo": pbo})
}

/// Chart tabs = configured chart pairs ∪ every paper config's pair ∪ every
/// OPEN position's pair — owner (2026-12-01): "each open trade should be
/// its own tab"; the chart follows the book, not a hand-maintained list.
/// Returns (pairs, pair_labels) — labels map mint → coin name ("Huss")
/// so the UI shows names, not base58.
fn chart_tab_pairs(app: &App) -> (Vec<String>, serde_json::Map<String, Value>) {
    let mut pairs: Vec<String> = bars::ChartCfg::load(&app.config_dir).pairs;
    let mut labels = serde_json::Map::new();
    let pf = paper::PaperFile::load_with_universe(&app.config_dir, &app.data_dir);
    for c in &pf.configs {
        if !pairs.contains(&c.pair) {
            pairs.push(c.pair.clone());
        }
        if !c.label.is_empty() {
            labels.insert(c.pair.clone(), Value::String(c.label.clone()));
        }
    }
    if let Ok(store) = paper::PaperStore::open(&app.data_dir) {
        for o in store.open_positions() {
            if let Some(p) = o.get("pair").and_then(|v| v.as_str()) {
                if !pairs.iter().any(|x| x == p) {
                    pairs.push(p.to_string());
                }
            }
        }
    }
    (pairs, labels)
}

async fn h_status(State(app): State<Arc<App>>) -> impl IntoResponse {
    let ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let notify_live = Path::new(&ctx.notify.live_path).exists();
    let (pairs, pair_labels) = chart_tab_pairs(&app);
    let tv_symbols = serde_json::to_value(bars::ChartCfg::load(&app.config_dir).tv_symbols)
        .unwrap_or(Value::Object(serde_json::Map::new()));
    let body = json!({
        "ts": Utc::now().to_rfc3339(),
        "kill": ctx.kill.tripped(),
        "paused": ctx.state.paused,
        "hwm_equity": ctx.state.hwm_equity,
        "daily_pnl": ctx.state.daily_pnl,
        "stake_funded": ctx.state.stake_funded,
        "limits": {
            "risk_per_trade_frac": ctx.config.risk_per_trade_frac,
            "max_spot_exposure_frac": ctx.config.max_spot_exposure_frac,
            "per_asset_cap_frac": ctx.config.per_asset_cap_frac,
            "daily_loss_limit_frac": ctx.config.daily_loss_limit_frac,
            "drawdown_kill_frac": ctx.config.drawdown_kill_frac,
            "personal_stop_frac": ctx.config.personal_stop_frac,
            "min_order_notional": ctx.config.min_order_notional,
        },
        "journal_events": ctx.journal.count().unwrap_or(0),
        "notify": { "enabled": ctx.notify.enabled, "live": notify_live },
        "chart": {
            "pairs": pairs,
            "pair_labels": pair_labels,
            "tv_symbols": tv_symbols,
            "interval_minutes": bars::ChartCfg::load(&app.config_dir).interval_minutes,
        },
        "verdicts": bench_verdicts(&app.data_dir),
        "controls_locked": app.token.is_none(),
    });
    Json(body).into_response()
}

async fn h_events(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let limit: u32 = q
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    match ctx.journal.recent(limit) {
        Ok(rows) => {
            let out: Vec<_> = rows
                .iter()
                .map(|r| {
                    let payload = serde_json::from_str::<serde_json::Value>(&r.payload)
                        .unwrap_or_else(|_| json!(r.payload));
                    json!({ "id": r.id, "ts": r.ts, "kind": r.kind,
                            "correlation_id": r.correlation_id, "payload": payload })
                })
                .collect();
            Json(out).into_response()
        }
        Err(e) => {
            eprintln!("events error: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn ctl_ok(extra: serde_json::Value) -> axum::response::Response {
    Json(extra).into_response()
}

async fn h_pause(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let mut ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("dashboard")
        .to_string();
    ctx.state.paused = true;
    if let Err(e) = save_state(&mut ctx) {
        eprintln!("pause save error: {e:#}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(e) = ctx.journal.append("pause", "dashboard", &json!({ "reason": reason })) {
        eprintln!("pause journal error: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    ctl_ok(json!({ "ok": true, "paused": true }))
}

async fn h_resume(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(_body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let mut ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    if ctx.kill.tripped().is_some() {
        return (StatusCode::CONFLICT, "kill switch is tripped — re-arm first")
            .into_response();
    }
    ctx.state.paused = false;
    if let Err(e) = save_state(&mut ctx) {
        eprintln!("resume save error: {e:#}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let _ = ctx.journal.append("resume", "dashboard", &json!({ "actor": "dashboard" }));
    ctl_ok(json!({ "ok": true, "paused": false }))
}

async fn h_kill(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let mut ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("dashboard kill")
        .to_string();
    match ctx.kill.trip(&reason) {
        Ok(rec) => {
            ctx.state.paused = true;
            let _ = save_state(&mut ctx);
            let _ = ctx.journal.append("kill_trip", "dashboard", &rec);
            notify_async(
                ctx.notify.clone(),
                "kill",
                format!("ATHENA KILL SWITCH — \"{reason}\" — check the dashboard."),
            );
            ctl_ok(json!({ "ok": true, "tripped": rec }))
        }
        Err(e) => {
            eprintln!("kill trip error: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn h_rearm(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(_body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let prev = ctx.kill.tripped();
    if let Err(e) = ctx.kill.rearm() {
        eprintln!("rearm error: {e}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let _ = ctx
        .journal
        .append("kill_rearm", "dashboard", &json!({ "previous": prev }));
    ctl_ok(json!({ "ok": true, "rearmed": true }))
}

async fn h_bars(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let Some(pair) = q.get("pair").filter(|p| !p.is_empty()).cloned() else {
        return (StatusCode::BAD_REQUEST, "pair query param required").into_response();
    };
    let interval: u32 = q.get("interval").and_then(|s| s.parse().ok()).unwrap_or(60);
    let limit: u32 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(300).clamp(10, 2000);
    let out = bars::BarStore::open(&app.data_dir.join("bars.db"))
        .and_then(|store| store.recent(&pair, interval, limit));
    match out {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => {
            eprintln!("bars error: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

async fn h_chart_lib() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        CHART_LIB,
    )
}

/// KLineChart (Apache-2.0) — the "pro tools" engine: drawing toolbar +
/// indicators for ALL coins, no license gate.
async fn h_kline_lib() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        KLINE_LIB,
    )
}

// ---------------------------------------------------------------- producers

#[derive(serde::Deserialize)]
struct ProducerEntry {
    id: String,
    role: String,
    purpose: String,
    status: String,
}

#[derive(serde::Deserialize)]
struct ProducersFile {
    producers: Vec<ProducerEntry>,
}

struct LedgerStats {
    runs: u32,
    last_run: String,
    last_status: String,
    latest: Option<serde_json::Value>,
    best_dsr: Option<f64>,
}

fn roster_row(
    id: &str,
    role: &str,
    purpose: &str,
    status: &str,
    stats: &HashMap<String, LedgerStats>,
) -> serde_json::Value {
    let s = stats.get(id);
    let latest = s.and_then(|x| x.latest.as_ref());
    json!({
        "id": id,
        "role": role,
        "purpose": purpose,
        "status": status,
        "runs": s.map(|x| x.runs).unwrap_or(0),
        "last_run": s.map(|x| x.last_run.clone()).unwrap_or_default(),
        "last_status": s.map(|x| x.last_status.clone()).unwrap_or_default(),
        "best_dsr": s.and_then(|x| x.best_dsr),
        "latest": latest.map(|v| json!({
            "accuracy": v.get("accuracy").and_then(|x| x.as_f64()),
            "ic": v.get("ic").and_then(|x| x.as_f64()),
            "edge": v.get("edge_vs_base").and_then(|x| x.as_f64()),
            "exp_rtt30": v.get("exp_rtt30").and_then(|x| x.as_f64()),
            "dsr": v.get("dsr").and_then(|x| x.as_f64()),
            "trades": v.get("trades").and_then(|x| x.as_i64()),
            "win_rate": v.get("win_rate").and_then(|x| x.as_f64()),
        })),
    })
}

/// Roster (config) + live trial stats (data/ledger.db) — the dashboard's
/// "what's running, what for, how's it doing" panel.
async fn h_producers(State(app): State<Arc<App>>) -> impl IntoResponse {
    let roster: Vec<ProducerEntry> = fs::read_to_string(app.config_dir.join("producers.yaml"))
        .ok()
        .and_then(|raw| serde_yaml::from_str::<ProducersFile>(&raw).ok())
        .map(|f| f.producers)
        .unwrap_or_default();

    let mut stats: HashMap<String, LedgerStats> = HashMap::new();
    let ledger_path = app.data_dir.join("ledger.db");
    if ledger_path.exists() {
        if let Ok(conn) = rusqlite::Connection::open(&ledger_path) {
            if let Ok(mut stmt) =
                conn.prepare("SELECT producer, ts, status, metrics FROM runs ORDER BY id DESC")
            {
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                });
                if let Ok(rows) = rows {
                    for (prod, ts, status, mjson) in rows.flatten() {
                        let e = stats.entry(prod).or_insert_with(|| LedgerStats {
                            runs: 0,
                            last_run: String::new(),
                            last_status: String::new(),
                            latest: None,
                            best_dsr: None,
                        });
                        e.runs += 1;
                        if e.last_run.is_empty() {
                            e.last_run = ts;
                            e.last_status = status;
                        }
                        if let Some(j) = mjson {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&j) {
                                if e.latest.is_none() {
                                    e.latest = Some(v.clone());
                                }
                                if let Some(d) = v.get("dsr").and_then(|x| x.as_f64()) {
                                    if e.best_dsr.map(|b| d > b).unwrap_or(true) {
                                        e.best_dsr = Some(d);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // runtime brains first: mimo is an AI instance but never a ledger
    // producer — it lives here so the Models tab lists EVERY model
    let mut out: Vec<serde_json::Value> = vec![json!({
        "id": "mimo",
        "role": "llm",
        "purpose": "System 2 brain (via simurg proxy, glm-5.3-flash upstream) — Ask Athena chat · nightly reflection · memecoin prose assessor · exit review · typed world-knowledge read that feeds Laya",
        "status": "active",
        "runs": "—",
        "best_dsr": Value::Null,
        "latest": Value::Null,
        "last_run": "",
        "last_status": "",
    })];
    out.extend(roster.iter().map(|e| {
        roster_row(&e.id, &e.role, &e.purpose, &e.status, &stats)
    }));
    for id in stats.keys() {
        if !roster.iter().any(|r| r.id == *id) {
            out.push(roster_row(
                id,
                "—",
                "ledger trial not present in config/producers.yaml",
                "unlisted",
                &stats,
            ));
        }
    }
    Json(out).into_response()
}

// ---------------------------------------------------------------- paper/chat

async fn h_paper(State(app): State<Arc<App>>) -> impl IntoResponse {
    let pf = paper::PaperFile::load_with_universe(&app.config_dir, &app.data_dir);
    Json(paper::status_payload(&app.data_dir, &pf))
}

/// The Hunter feed: latest verdict per candidate + status counts
/// (dashboard section — the autonomous hunt, made visible).
async fn h_hunter(State(app): State<Arc<App>>) -> impl IntoResponse {
    let raw = fs::read_to_string(app.data_dir.join("copy").join("candidates.jsonl"))
        .unwrap_or_default();
    let mut counts: HashMap<String, u64> = HashMap::new();
    let mut seen: HashMap<String, Value> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for line in raw.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let status = v
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        if status.is_empty() {
            continue;
        }
        *counts.entry(status.clone()).or_default() += 1;
        if !status.starts_with("assessed_") {
            continue;
        }
        let mint = match v.get("mint").and_then(|m| m.as_str()) {
            Some(m) => m.to_string(),
            None => continue,
        };
        if seen.contains_key(&mint) {
            continue; // newest verdict per mint wins (lines are newest-first)
        }
        seen.insert(
            mint.clone(),
            json!({
                "ts": v.get("ts"),
                "symbol": v.get("symbol"),
                "mint": mint,
                "verdict": status.trim_start_matches("assessed_"),
                "conviction": v.get("assessment").and_then(|a| a.get("conviction")),
                "size_mult": v.get("assessment").and_then(|a| a.get("size_mult")),
                "reasons": v.get("assessment").and_then(|a| a.get("reasons")),
                "rank": v.get("fomo_board_rank"),
            }),
        );
        order.push(mint);
    }
    let verdicts: Vec<Value> = order
        .into_iter()
        .filter_map(|m| seen.remove(&m))
        .take(15)
        .collect();
    Json(json!({ "counts": counts, "verdicts": verdicts }))
}

async fn h_copy(State(app): State<Arc<App>>) -> impl IntoResponse {
    let mut out = json!({
        "fetched_at": Value::Null, "total": 0,
        "traders": Value::Null, "mirror": Value::Null,
    });
    if let Ok(raw) = fs::read_to_string(app.data_dir.join("copy/traders.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            out["fetched_at"] = v["fetched_at"].clone();
            out["total"] = json!(v["traders"].as_array().map(|a| a.len()).unwrap_or(0));
            let top: Vec<Value> = v["traders"]
                .as_array()
                .map(|a| a.iter().take(10).cloned().collect())
                .unwrap_or_default();
            out["traders"] = Value::Array(top);
        }
    }
    if let Ok(rd) = fs::read_dir(app.data_dir.join("copy")) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("mirror-") && n.ends_with(".md"))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        if let Some(p) = files.pop() {
            if let Ok(t) = fs::read_to_string(&p) {
                let head: String = t.lines().take(12).collect::<Vec<_>>().join("\n");
                out["mirror"] = json!({
                    "file": p.file_name().unwrap().to_str().unwrap(),
                    "head": head,
                });
            }
        }
    }
    Json(out)
}

async fn h_chat_sessions(State(app): State<Arc<App>>) -> impl IntoResponse {
    Json(serde_json::Value::Array(chat::list_sessions(&app.data_dir)))
}

async fn h_chat_messages(
    State(app): State<Arc<App>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let Some(id) = q.get("id") else {
        return (StatusCode::BAD_REQUEST, "id query param required").into_response();
    };
    match chat::load_messages(&app.data_dir, id) {
        Ok(msgs) => Json(serde_json::Value::Array(msgs)).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn h_chat(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let sid = body
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let msg = body.get("message").and_then(|v| v.as_str()).unwrap_or("");
    match chat::complete(&app.config_dir, &app.data_dir, sid, msg) {
        Ok((session_id, reply)) => {
            Json(json!({"session_id": session_id, "reply": reply})).into_response()
        }
        Err(e) => {
            let code = if e.contains("LLM") { StatusCode::BAD_GATEWAY } else { StatusCode::BAD_REQUEST };
            (code, e).into_response()
        }
    }
}

async fn h_notify(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = authorize(&app, &headers) {
        return e.into_response();
    }
    let ctx = match ctx_of(&app) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    // toggle LIVE alerts: existence of notify.live = live (settings switch)
    if let Some(live) = body.get("live").and_then(|v| v.as_bool()) {
        let p = std::path::Path::new(&ctx.notify.live_path);
        if live {
            if let Err(e) = std::fs::write(p, "set by dashboard") {
                return (StatusCode::CONFLICT, format!("set live: {e}")).into_response();
            }
            return ctl_ok(json!({ "ok": true, "live": true }));
        }
        match std::fs::remove_file(p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return (StatusCode::CONFLICT, format!("clear live: {e}")).into_response(),
        }
        return ctl_ok(json!({ "ok": true, "live": false }));
    }
    let message = body
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("Athena dashboard test")
        .to_string();
    let cfg = ctx.notify.clone();
    let res = tokio::task::spawn_blocking(move || notify::send(&cfg, "test", &message)).await;
    match res {
        Ok(Ok(())) => ctl_ok(json!({ "ok": true, "dry_run_or_sent": true })),
        Ok(Err(e)) => (StatusCode::CONFLICT, format!("skipped: {e}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// API keys the Settings page may manage — an ALLOWLIST so the POST
/// can never write an arbitrary filename anywhere.
const SETTINGS_KEYS: [&str; 3] = ["FOMOAPI_KEY", "LSE_API_KEY", "HELIUS_API_KEY"];

fn keys_store(app: &App) -> PathBuf {
    app.data_dir.join("api_keys.json")
}

fn load_keys(app: &App) -> serde_json::Value {
    fs::read_to_string(keys_store(app))
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Effective key + source: the Settings store OVERRIDES env (a key
/// entered in the UI must take effect; Clear falls back to env/.env).
fn effective_key(name: &str, store: &serde_json::Value) -> (String, &'static str) {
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
async fn h_settings_get(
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
            let (v, src) = effective_key(k, &keys);
            let set = !v.is_empty();
            let hint = if !set {
                String::new()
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

async fn h_settings_post(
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

/// POST /api/login {token} → HttpOnly session cookie (the login page).
/// Throttled:5 consecutive failures →30s lockout.
async fn h_login(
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
async fn h_logout(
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
async fn h_auth(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    Json(json!({ "authed": authed(&app, &headers) }))
}

/// Blanket gate: every /api/* needs auth except login/logout/probe.
/// The app shell (/) and vendor assets stay public (the login page
/// needs them); they contain no data.
async fn auth_gate(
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

/// Strategies library (Settings-free user content): stored on the data
/// volume so it survives browsers/deploys. GET lists, POST adds or
/// {delete: id} removes — behind the auth gate + authorize on writes.
fn strategies_path(app: &App) -> PathBuf {
    app.data_dir.join("strategies.json")
}

fn load_strategies(app: &App) -> Vec<serde_json::Value> {
    fs::read_to_string(strategies_path(app))
        .ok()
        .and_then(|r| serde_json::from_str::<Vec<serde_json::Value>>(&r).ok())
        .unwrap_or_default()
}

fn short_url_label(url: &str) -> String {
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

async fn h_strategies(
    State(app): State<Arc<App>>,
) -> Json<Vec<serde_json::Value>> {
    Json(load_strategies(&app))
}

async fn h_strategies_post(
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

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(h_index))
        .route("/api/status", get(h_status))
        .route("/api/events", get(h_events))
        .route("/api/pause", post(h_pause))
        .route("/api/resume", post(h_resume))
        .route("/api/kill", post(h_kill))
        .route("/api/rearm", post(h_rearm))
        .route("/api/notify", post(h_notify))
        .route("/api/settings", get(h_settings_get).post(h_settings_post))
        .route("/api/strategies", get(h_strategies).post(h_strategies_post))
        .route("/api/bars", get(h_bars))
        .route("/api/producers", get(h_producers))
        .route("/api/paper", get(h_paper))
        .route("/api/copy", get(h_copy))
        .route("/api/hunter", get(h_hunter))
        .route("/api/chat/sessions", get(h_chat_sessions))
        .route("/api/chat/messages", get(h_chat_messages))
        .route("/api/chat", post(h_chat))
        .route("/api/login", post(h_login))
        .route("/api/logout", post(h_logout))
        .route("/api/auth", get(h_auth))
        .route("/vendor/lightweight-charts.js", get(h_chart_lib))
        .route("/vendor/klinecharts.js", get(h_kline_lib))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            auth_gate,
        ))
        .with_state(app)
}

async fn run_heartbeat(app: Arc<App>, interval: u64) {
    let mut tick = tokio::time::interval(Duration::from_secs(interval.max(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let a = app.clone();
        let out = tokio::task::spawn_blocking(move || -> Result<(bool, bool), String> {
            let ctx = load_ctx(&a.config_dir, &a.data_dir).map_err(|e| format!("{e:#}"))?;
            let killed = ctx.kill.tripped().is_some();
            let paused = ctx.state.paused;
            let payload = json!({
                "ts": Utc::now().to_rfc3339(),
                "kill_tripped": killed,
                "paused": paused,
                "hwm_equity": ctx.state.hwm_equity,
            });
            ctx.journal
                .append("heartbeat", "sys", &payload)
                .map_err(|e| e.to_string())?;

            // paper engine: evaluate on each NEW bar (live feed, simulated
            // fills, shared kill switch + pause flag with the real system).
            // Execution bridge FIRST: scout takes → queued universe entries,
            // then Gecko hourly bars for every tracked meme (fresh price),
            // then the ordinary tick (gate approves/verdicts entries).
            let pf = paper::PaperFile::load_with_universe(&a.config_dir, &a.data_dir);
            for ev in paper::process_takes(&a.data_dir, &pf) {
                println!("[exec] {ev}");
                let _ = ctx.journal.append("exec", "bridge", &json!({ "event": ev }));
                // a FRESH take = the hunt found something → text the owner
                // (kind "trade": quiet hours + cooldown apply, like fills)
                if ev.starts_with("exec_take") {
                    let ncfg = notify::NotifyConfig::load(
                        &a.config_dir.join("notifications.yaml"),
                    );
                    let msg = format!("HUNT: {ev}");
                    std::thread::spawn(move || {
                        if let Err(e) = notify::send(&ncfg, "trade", &msg) {
                            eprintln!("[exec] notify skipped: {e}");
                        }
                    });
                }
            }
            for ev in paper::refresh_meme_bars(&a.data_dir) {
                println!("[exec] {ev}");
                let _ = ctx.journal.append("exec", "bridge", &json!({ "event": ev }));
            }
            if pf.enabled {
                match RiskConfig::load(&a.config_dir.join("risk.yaml")) {
                    Ok(rc) => match paper::tick(&a.data_dir, &pf, &rc, ctx.state.paused, false) {
                        Ok(outcome) => {
                            for ev in outcome.events {
                                println!("[paper] {ev}");
                                let _ = ctx
                                    .journal
                                    .append("paper", "engine", &json!({ "event": ev }));
                            }
                            // fills/closes → Signal (kind "trade": quiet
                            // hours + cooldown apply; fire-and-forget so a
                            // dead signal-cli never stalls the heartbeat)
                            for al in outcome.alerts {
                                println!("[trade] {al}");
                                let _ = ctx
                                    .journal
                                    .append("trade", "engine", &json!({ "event": al }));
                                let ncfg = notify::NotifyConfig::load(
                                    &a.config_dir.join("notifications.yaml"),
                                );
                                std::thread::spawn(move || {
                                    if let Err(e) = notify::send(&ncfg, "trade", &al) {
                                        eprintln!("[trade] notify skipped: {e}");
                                    }
                                });
                            }
                        }
                        Err(e) => {
                            eprintln!("paper tick: {e}");
                            let _ = ctx.journal.append(
                                "paper_error",
                                "engine",
                                &json!({ "error": e }),
                            );
                        }
                    },
                    Err(e) => eprintln!("paper risk.yaml: {e}"),
                }
            }

            // daily summary → Signal (09:00 owner-local; flood rules apply,
            // date flag written only after a successful send)
            if summary::maybe_send(&a.config_dir, &a.data_dir) {
                println!("[summary] daily summary sent");
                let _ = ctx.journal.append("summary", "engine", &json!({ "sent": true }));
            }

            // Helius wallet poller (read-only observation; interval-gated,
            // restart-safe cursors) → signals.jsonl + journal events
            for ev in poller::maybe_tick(&a.config_dir, &a.data_dir) {
                println!("[poller] {ev}");
                let _ = ctx.journal.append("copy_signal", "poller", &json!({ "event": ev }));
            }

            // Scout agent (detached thread — the hunt must never stall this
            // heartbeat; its SCOUT lines are journaled by the thread itself)
            for ev in scout::maybe_tick(&a.config_dir, &a.data_dir) {
                println!("[scout] {ev}");
                let _ = ctx.journal.append("scout", "agent", &json!({ "event": ev }));
            }
            Ok((killed, paused))
        })
        .await;
        match out {
            Ok(Ok((killed, paused))) => {
                let f = if killed { "KILL" } else if paused { "PAUSE" } else { "ok" };
                println!("[{f}] heartbeat");
            }
            Ok(Err(e)) => eprintln!("heartbeat error: {e}"),
            Err(e) => eprintln!("heartbeat join error: {e}"),
        }
    }
}

// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Cmd::Status => {
            let ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            print_status(&ctx);
        }
        Cmd::Pause { reason } => {
            let mut ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            ctx.state.paused = true;
            save_state(&mut ctx)?;
            ctx.journal
                .append("pause", "ctl", &json!({ "reason": reason, "actor": "cli" }))?;
            println!("PAUSED — no new risk will be taken. Reason: {reason}");
        }
        Cmd::Resume => {
            let mut ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            if ctx.kill.tripped().is_some() {
                bail!("kill switch is tripped — re-arm it first (athena kill --rearm)");
            }
            ctx.state.paused = false;
            save_state(&mut ctx)?;
            ctx.journal.append("resume", "ctl", &json!({ "actor": "cli" }))?;
            println!("RESUMED.");
        }
        Cmd::Kill { reason, rearm } => {
            let mut ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            if rearm {
                let prev = ctx.kill.tripped();
                ctx.kill.rearm()?;
                ctx.journal
                    .append("kill_rearm", "ctl", &json!({ "actor": "cli", "previous": prev }))?;
                println!("KILL SWITCH RE-ARMED (human action recorded).");
            } else {
                let reason = reason.unwrap_or_else(|| "manual kill".into());
                let rec = ctx.kill.trip(&reason)?;
                ctx.state.paused = true;
                save_state(&mut ctx)?;
                ctx.journal.append("kill_trip", "ctl", &rec)?;
                notify_async(
                    ctx.notify.clone(),
                    "kill",
                    format!("ATHENA KILL SWITCH — \"{reason}\""),
                );
                println!("KILL SWITCH TRIPPED — \"{reason}\". New risk is impossible until");
                println!("--rearm; flatten positions via executor/operator.");
            }
        }
        Cmd::Heartbeat { interval } => {
            let rt = tokio::runtime::Runtime::new()?;
            let app = Arc::new(App {
                config_dir: cli.config_dir.clone(),
                data_dir: cli.data_dir.clone(),
                token: resolve_token(),
                sessions: Mutex::new(load_sessions(&cli.data_dir)),
                login_fails: Mutex::default(),
            });
            rt.block_on(async move {
                println!("athena heartbeat every {interval}s (no dashboard)");
                run_heartbeat(app, interval).await;
            });
        }
        Cmd::Serve { bind, interval } => {
            let app = Arc::new(App {
                config_dir: cli.config_dir.clone(),
                data_dir: cli.data_dir.clone(),
                token: resolve_token(),
                sessions: Mutex::new(load_sessions(&cli.data_dir)),
                login_fails: Mutex::default(),
            });
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                {
                    let a = app.clone();
                    tokio::spawn(async move { run_heartbeat(a, interval).await });
                }
                {
                    // Chart feed: fetch bars for configured pairs immediately,
                    // then refresh every 5 minutes (Kraken public OHLC).
                    let a = app.clone();
                    tokio::spawn(async move {
                        let cfg = bars::ChartCfg::load(&a.config_dir);
                        loop {
                            for pair in cfg.pairs.clone() {
                                let a2 = a.clone();
                                let iv = cfg.interval_minutes;
                                let p = pair.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    bars::fetch_and_store(&a2.data_dir, &p, iv)
                                })
                                .await;
                                match res {
                                    Ok(Ok(n)) => println!("[bars] {pair}@{iv}min → {n} rows"),
                                    Ok(Err(e)) => eprintln!("[bars] {pair}: {e}"),
                                    Err(e) => eprintln!("[bars] join: {e}"),
                                }
                            }
                            tokio::time::sleep(Duration::from_secs(300)).await;
                        }
                    });
                }
                let listener = tokio::net::TcpListener::bind(&bind)
                    .await
                    .with_context(|| format!("binding dashboard on {bind}"))?;
                println!("athena dashboard: http://{bind}/  (controls {})",
                    if app.token.is_some() { "enabled (token)" } else { "LOCKED — set DASHBOARD_TOKEN" });
                axum::serve(listener, router(app)).await?;
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Cmd::Notify { message, kind } => {
            let ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            match notify::send(&ctx.notify, &kind, &message) {
                Ok(()) => println!("notify: ok (sent or dry-run — see data/notify.log)"),
                Err(e) => {
                    println!("notify: skipped — {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::FetchBars { pair, interval } => {
            let n = bars::fetch_and_store(&cli.data_dir, &pair, interval)
                .map_err(|e| anyhow::anyhow!(e))?;
            let total = bars::BarStore::open(&cli.data_dir.join("bars.db"))
                .map_err(|e| anyhow::anyhow!(e))?
                .count()
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("stored {n} bars for {pair}@{interval}min → {}/bars.db (total {total})", cli.data_dir.display());
        }
        Cmd::PaperTick { force } => {
            let ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            let pf = paper::PaperFile::load_with_universe(&cli.config_dir, &cli.data_dir);
            if !pf.enabled {
                println!("paper trading is disabled (config/paper.yaml → enabled: false)");
            }
            let outcome = paper::tick(&cli.data_dir, &pf, &ctx.config, ctx.state.paused, force)
                .map_err(|e| anyhow::anyhow!(e))?;
            if outcome.events.is_empty() {
                println!("paper: nothing to evaluate (no new bar / no qualifying signal)");
            }
            for ev in &outcome.events {
                ctx.journal.append("paper", "ctl", &json!({ "event": ev }))?;
                println!("{ev}");
            }
            for al in &outcome.alerts {
                ctx.journal.append("trade", "ctl", &json!({ "event": al }))?;
                println!("[trade] {al}");
            }
        }
        Cmd::CopyPoll => {
            let ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;
            match poller::poll_once(&cli.config_dir, &cli.data_dir) {
                Ok(events) if events.is_empty() => {
                    println!("poll: nothing new (no enabled wallets, or no new transactions)");
                }
                Ok(events) => {
                    for ev in &events {
                        ctx.journal.append("copy_signal", "ctl", &json!({ "event": ev }))?;
                        println!("{ev}");
                    }
                }
                Err(e) => {
                    println!("poll failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Summary { print, send_now } => {
            let today = Utc::now().date_naive().to_string();
            let msg = summary::build(&cli.config_dir, &cli.data_dir, &today);
            if print {
                println!("{msg}");
            } else if send_now {
                let cfg =
                    notify::NotifyConfig::load(&cli.config_dir.join("notifications.yaml"));
                notify::send_forced(&cfg, "summary", &msg).map_err(|e| anyhow::anyhow!(e))?;
                let _ = std::fs::write(cli.data_dir.join("summary.last"), &today);
                println!("summary sent (forced test path)");
            } else {
                println!("use --print to preview or --send-now to send now (heartbeat fires the real daily at 09:00 NY)");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn ct_eq_matches_only_exact() {
        assert!(ct_eq("abc123", "abc123"));
        assert!(!ct_eq("abc123", "abc124"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn cookie_session_parses_among_others() {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::COOKIE,
            "foo=1; athena_session=deadbeefcafe; b=2".parse().unwrap(),
        );
        assert_eq!(cookie_session(&h).as_deref(), Some("deadbeefcafe"));
        assert_eq!(cookie_session(&HeaderMap::new()), None);
        let mut h2 = HeaderMap::new();
        h2.insert(axum::http::header::COOKIE, "other=1".parse().unwrap());
        assert_eq!(cookie_session(&h2), None);
    }

    #[test]
    fn sessions_expire() {
        let app = App {
            config_dir: PathBuf::from("/tmp"),
            data_dir: PathBuf::from("/tmp"),
            token: Some("k".into()),
            sessions: Mutex::new(HashMap::new()),
            login_fails: Mutex::default(),
        };
        let id = new_session_id(&app);
        assert_eq!(id.len(), 16);
        app.sessions.lock().unwrap().insert(id.clone(), Instant::now());
        assert!(session_ok(&app, &id));
        assert!(!session_ok(&app, "0000000000000000"));
        // expired entry is pruned
        app.sessions
            .lock()
            .unwrap()
            .insert("old".into(), Instant::now() - SESSION_TTL - Duration::from_secs(1));
        assert!(!session_ok(&app, "old"));
        assert!(session_ok(&app, &id)); // live one survives pruning
    }
}
