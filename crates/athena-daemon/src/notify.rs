//! Signal notifier — Athena's alert channel is JARVIS's existing Signal
//! account (`signal-cli` HTTP JSON-RPC 2.0, container-internal).
//!
//! Flood rules ported verbatim from the turn-done plugin (born from the
//! 2026-11-21 flood: 962 texts in 3m35s):
//!   1. COOLDOWN claimed (state written) BEFORE any send, under an
//!      exclusive-create lock so duplicate processes cannot double-send.
//!   2. QUIET HOURS (00:00–05:00 owner-local) never send.
//!   3. DRY-RUN BY DEFAULT: without the `notify.live` file this only logs
//!      what it WOULD send. Touch the file = live; delete it = instant kill.
//!   4. FAIL TOWARD SILENCE: every error is logged, never retried in a loop.
//!   5. AUDIT: every attempt/send/skip lands in data/notify.log.

use chrono::{Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOCK_STALE_MS: u64 = 30_000;

fn d_endpoint() -> String {
    "http://signal-cli:8080".into()
}
fn d_pairing() -> String {
    "/run/pairing/signal-approved.json".into()
}
fn d_live() -> String {
    "/app/data/notify.live".into()
}
fn d_log() -> String {
    "/app/data/notify.log".into()
}
fn d_tz() -> String {
    "America/New_York".into()
}
fn d_cooldown() -> u64 {
    600
}
fn d_quiet_end() -> u8 {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_endpoint")]
    pub endpoint: String,
    /// Explicit owner Signal UUID. Empty = resolve from pairing-file anchor.
    #[serde(default)]
    pub recipient: String,
    #[serde(default = "d_pairing")]
    pub pairing_file: String,
    #[serde(default = "d_cooldown")]
    pub cooldown_secs: u64,
    #[serde(default)]
    pub quiet_start: u8,
    #[serde(default = "d_quiet_end")]
    pub quiet_end: u8,
    #[serde(default = "d_tz")]
    pub timezone: String,
    #[serde(default = "d_live")]
    pub live_path: String,
    #[serde(default = "d_log")]
    pub log_path: String,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: d_endpoint(),
            recipient: String::new(),
            pairing_file: d_pairing(),
            cooldown_secs: d_cooldown(),
            quiet_start: 0,
            quiet_end: d_quiet_end(),
            timezone: d_tz(),
            live_path: d_live(),
            log_path: d_log(),
        }
    }
}

impl NotifyConfig {
    /// Missing file = defaults (disabled). Partial files fill defaults.
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => serde_yaml::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn log_line(cfg: &NotifyConfig, kind: &str, msg: &str) {
    let line = format!("{} {} {}", Utc::now().to_rfc3339(), kind, msg);
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.log_path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{line}")
        });
    println!("[notify] {line}");
}

fn rpc(cfg: &NotifyConfig, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": format!("{method}_{}", Utc::now().timestamp_millis()),
    });
    let url = format!("{}/api/v1/rpc", cfg.endpoint);
    let resp = ureq::post(&url)
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(10))
        .send_json(body)
        .map_err(|e| format!("{method}: {e}"))?;
    let v: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("{method}: parse: {e}"))?;
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format!("{method}: {err}"));
        }
    }
    Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && s.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn local_hour(cfg: &NotifyConfig) -> Result<u8, String> {
    let tz: chrono_tz::Tz = cfg
        .timezone
        .parse()
        .map_err(|e| format!("bad timezone '{}': {e}", cfg.timezone))?;
    Ok(Utc::now().with_timezone(&tz).hour() as u8)
}

fn in_quiet(hour: u8, cfg: &NotifyConfig) -> bool {
    let (s, e) = (cfg.quiet_start, cfg.quiet_end);
    if s == e {
        return false;
    }
    if s < e {
        hour >= s && hour < e
    } else {
        hour >= s || hour < e
    }
}

/// Atomic cooldown claim: lock via exclusive create; state written BEFORE the
/// send (a failed send is consumed — fail toward silence, never toward spam).
fn claim_cooldown(cfg: &NotifyConfig) -> bool {
    let state_path = Path::new(&cfg.log_path).with_file_name("notify.state");
    let lock_path = Path::new(&cfg.log_path).with_file_name("notify.lock");
    let read_last = || -> u64 {
        fs::read_to_string(&state_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.get("last_sent_at").and_then(|t| t.as_u64()))
            .unwrap_or(0)
    };
    let window_ms = cfg.cooldown_secs.saturating_mul(1000);
    if now_ms().saturating_sub(read_last()) < window_ms {
        return false;
    }
    for _ in 0..2 {
        match fs::OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut f) => {
                use std::io::Write;
                let _ = writeln!(f, "{}", now_ms());
                let last = read_last();
                if now_ms().saturating_sub(last) < window_ms {
                    let _ = fs::remove_file(&lock_path);
                    return false;
                }
                let state = serde_json::json!({ "last_sent_at": now_ms() });
                let _ = fs::write(&state_path, state.to_string());
                let _ = fs::remove_file(&lock_path);
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Stale lock from a crashed holder? Break it and retry once.
                let stale = fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|d| d.as_millis() as u64 >= LOCK_STALE_MS)
                    .unwrap_or(false);
                if stale {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                return false; // someone is sending right now
            }
            Err(_) => return false,
        }
    }
    false
}

fn resolve_account(cfg: &NotifyConfig) -> Result<String, String> {
    let r = rpc(cfg, "listAccounts", serde_json::json!({}))?;
    let first = if r.is_array() {
        r.as_array().and_then(|a| a.first()).cloned()
    } else {
        Some(r)
    }
    .ok_or_else(|| "listAccounts: empty".to_string())?;
    let id = first
        .get("aci")
        .or_else(|| first.get("id"))
        .or_else(|| first.get("uuid"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| first.as_str().map(|s| s.to_string()))
        .ok_or("listAccounts: no account id")?;
    Ok(id)
}

fn resolve_recipient(cfg: &NotifyConfig) -> Result<String, String> {
    // 1) explicit config
    if !cfg.recipient.trim().is_empty() {
        return Ok(cfg.recipient.trim().to_string());
    }
    // 2) the pairing gate's approved-owner record — same anchor hermes' DM
    //    thread and turn-done use (newest approved_at wins).
    if let Ok(raw) = fs::read_to_string(&cfg.pairing_file) {
        if let Ok(map) = serde_json::from_str::<HashMap<String, serde_json::Value>>(&raw) {
            let mut ids: Vec<(String, u64)> = map
                .iter()
                .filter(|(k, _)| is_uuid(k))
                .map(|(k, v)| {
                    let t = v
                        .get("approved_at")
                        .and_then(|a| a.as_u64())
                        .unwrap_or(0);
                    (k.clone(), t)
                })
                .collect();
            ids.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
            if let Some((id, _)) = ids.into_iter().next() {
                return Ok(id);
            }
        }
    }
    // 3) fallback: ONLY when exactly one registered contact exists —
    //    never blind-pick (proven rule from turn-done).
    let account = resolve_account(cfg)?;
    let c = rpc(
        cfg,
        "listContacts",
        serde_json::json!({ "account": account, "allRecipients": true }),
    )?;
    let list: Vec<serde_json::Value> = if let Some(arr) = c.as_array() {
        arr.clone()
    } else {
        c.get("contacts")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let ids: Vec<String> = list
        .iter()
        .filter(|x| x.get("unregistered").and_then(|u| u.as_bool()) == Some(false))
        .filter_map(|x| {
            x.get("uuid")
                .or_else(|| x.get("serviceId"))
                .or_else(|| x.get("number"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    match ids.len() {
        1 => Ok(ids.into_iter().next().unwrap()),
        n => Err(format!("recipient ambiguous ({n} candidates) — set notifications.yaml recipient")),
    }
}

/// Send one alert. Ok(()) = delivered or intentionally skipped/dry-run.
/// Err = logged reason; callers log, never retry-spam.
pub fn send(cfg: &NotifyConfig, kind: &str, message: &str) -> Result<(), String> {
    send_gated(cfg, kind, message, true)
}

/// Test/forced path: skips quiet hours + cooldown (still requires enabled
/// and the live file). Used by `athena summary --send-now`.
pub fn send_forced(cfg: &NotifyConfig, kind: &str, message: &str) -> Result<(), String> {
    send_gated(cfg, kind, message, false)
}

fn send_gated(
    cfg: &NotifyConfig,
    kind: &str,
    message: &str,
    apply_rules: bool,
) -> Result<(), String> {
    let flat = message.replace('\n', " · ");
    if !cfg.enabled {
        log_line(cfg, "SKIP_DISABLED", &format!("kind={kind} msg={flat}"));
        return Err("notifications disabled in config/notifications.yaml".into());
    }
    // Critical kinds (kill switch, halts) bypass quiet hours AND cooldown —
    // the one event that SHOULD wake the owner at 3am. Everything else keeps
    // the full flood-rule battery (unless explicitly forced for testing).
    let critical = kind == "kill" || kind == "halt";
    if apply_rules && !critical {
        let hour = local_hour(cfg)?;
        if in_quiet(hour, cfg) {
            log_line(
                cfg,
                "SKIP_QUIET",
                &format!("kind={kind} hour={hour} quiet={}-{}", cfg.quiet_start, cfg.quiet_end),
            );
            return Err(format!("quiet hours ({hour:02}:00)"));
        }
        if !claim_cooldown(cfg) {
            log_line(cfg, "SKIP_COOLDOWN", &format!("kind={kind}"));
            return Err("cooldown active".into());
        }
    } else if critical {
        log_line(cfg, "CRITICAL_BYPASS", &format!("kind={kind}"));
    } else {
        log_line(cfg, "FORCED", &format!("kind={kind} (test path)"));
    }
    if !Path::new(&cfg.live_path).exists() {
        log_line(cfg, "DRY_SEND", &format!("kind={kind} msg={flat}"));
        return Ok(()); // dry-run: no network touched, no account resolved
    }
    let account = resolve_account(cfg)?;
    let recipient = resolve_recipient(cfg)?;
    let r = rpc(
        cfg,
        "send",
        serde_json::json!({
            "account": account,
            "recipient": [recipient],
            "message": message,
        }),
    )?;
    let ts = r.get("timestamp").and_then(|t| t.as_u64()).unwrap_or(0);
    log_line(cfg, "SEND", &format!("kind={kind} signal_ts={ts} msg={flat}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> NotifyConfig {
        NotifyConfig::default()
    }

    #[test]
    fn quiet_hours_wrap_and_plain() {
        let mut c = cfg();
        c.quiet_start = 0;
        c.quiet_end = 5;
        assert!(in_quiet(0, &c) && in_quiet(3, &c) && !in_quiet(5, &c) && !in_quiet(12, &c));
        c.quiet_start = 22;
        c.quiet_end = 6;
        assert!(in_quiet(23, &c) && in_quiet(2, &c) && !in_quiet(12, &c) && !in_quiet(21, &c));
        c.quiet_start = 5;
        c.quiet_end = 5;
        assert!(!in_quiet(5, &c), "equal start/end = no quiet window");
    }

    #[test]
    fn uuid_validator() {
        assert!(is_uuid("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid(""));
    }

    #[test]
    fn disabled_config_never_touches_network() {
        let mut c = cfg();
        c.enabled = false;
        c.log_path = std::env::temp_dir()
            .join(format!("athena-notify-test-{}.log", std::process::id()))
            .display()
            .to_string();
        let err = send(&c, "test", "should not send").unwrap_err();
        assert!(err.contains("disabled"));
        let _ = fs::remove_file(&c.log_path);
    }

    #[test]
    fn missing_config_file_loads_disabled_default() {
        let c = NotifyConfig::load(Path::new("/nonexistent/notifications.yaml"));
        assert!(!c.enabled);
        assert_eq!(c.cooldown_secs, 600);
        assert_eq!(c.quiet_end, 5);
    }
}
