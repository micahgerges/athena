//! Daily summary → Signal (one text per day at 09:00 owner-local).
//!
//! Non-critical kind: keeps the full flood rules (quiet hours + cooldown).
//! The date flag is written ONLY after a successful send, so a cooldown hit
//! at 9am retries on the next heartbeat instead of silently losing the day.

use crate::notify::{self, NotifyConfig};
use crate::paper::{self, PaperFile};
use athena_risk::{KillSwitch, RiskState};
use chrono::{Timelike, Utc};
use std::fs;
use std::path::Path;

/// First hour (America/New_York) at which the daily may go out.
const DAILY_HOUR_NY: u32 = 9;

fn ny_now() -> chrono::DateTime<chrono_tz::Tz> {
    Utc::now().with_timezone(&chrono_tz::America::New_York)
}

/// Pure scheduling decision (unit-tested).
fn should_send(hour: u32, today: &str, last_flag: &str) -> bool {
    hour >= DAILY_HOUR_NY && last_flag.trim() != today
}

fn newest_readiness_line(data_dir: &Path) -> String {
    let d = data_dir.join("bench");
    let Ok(rd) = fs::read_dir(&d) else {
        return "readiness: no report yet".into();
    };
    let mut files: Vec<std::path::PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("readiness-") && n.ends_with(".md"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let Some(path) = files.pop() else {
        return "readiness: no report yet".into();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return "readiness: report unreadable".into();
    };
    let candidate = text
        .lines()
        .find_map(|l| l.strip_prefix("**CANDIDATE: ").map(|s| s.trim_end_matches('*')))
        .unwrap_or("?")
        .to_string();
    let overall = text
        .lines()
        .find_map(|l| l.strip_prefix("## OVERALL: "))
        .unwrap_or("?")
        .to_string();
    format!("readiness: {overall} — candidate {candidate}")
}

fn trial_count(data_dir: &Path) -> u64 {
    let Ok(conn) = rusqlite::Connection::open(data_dir.join("ledger.db")) else {
        return 0;
    };
    conn.query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
        .unwrap_or(0)
}

pub fn build(config_dir: &Path, data_dir: &Path, today: &str) -> String {
    let pf = PaperFile::load(config_dir);
    let ps = paper::status_payload(data_dir, &pf);
    let open = ps["open"].as_array().map(|a| a.len()).unwrap_or(0);
    let closed = ps["recent_trades"].as_array().map(|a| a.len()).unwrap_or(0);
    let eq = ps["equity"].as_f64().unwrap_or(0.0);
    let start = ps["equity_start"].as_f64().unwrap_or(0.0);
    let dpnl = ps["daily_pnl"].as_f64().unwrap_or(0.0);
    let day_change = ps["day_change"].as_f64().unwrap_or(0.0);
    let meme_open = ps["open"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|o| o["cfg_id"].as_str().unwrap_or("").starts_with("meme-"))
                .count()
        })
        .unwrap_or(0);
    let kill = KillSwitch::new(data_dir).tripped();
    let paused = RiskState::load(&data_dir.join("state.json"))
        .map(|s| s.paused)
        .unwrap_or(false);
    let (sv_exit, sv_hold) = shadow_exit_tally(data_dir);

    vec![
        format!("ATHENA daily — {today}"),
        format!(
            "paper: eq {eq:.2} (start {start:.2}) · daily pnl {dpnl:+.2} · today {day_change:+.2} · open {open} ({meme_open} meme) · recent closed {closed}"
        ),
        format!(
            "shadow: {sv_exit} exit / {sv_hold} hold votes (advisory, Laya)"
        ),
        newest_readiness_line(data_dir),
        format!(
            "kill: {} · paused: {} · trials: {}",
            if kill.is_some() { "TRIPPED" } else { "armed" },
            paused,
            trial_count(data_dir)
        ),
    ]
    .join("\n")
}

/// Tally of journal'd shadow exit votes for the daily digest.
fn shadow_exit_tally(data_dir: &Path) -> (usize, usize) {
    let path = data_dir.join("copy").join("shadow_exits.jsonl");
    let Ok(raw) = fs::read_to_string(&path) else {
        return (0, 0);
    };
    let mut exit = 0usize;
    let mut hold = 0usize;
    for l in raw.lines() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
            match v.get("call").and_then(|c| c.as_str()) {
                Some("exit") => exit += 1,
                Some("hold") => hold += 1,
                _ => {}
            }
        }
    }
    (exit, hold)
}

/// Called from the heartbeat. Returns true when a send actually happened.
pub fn maybe_send(config_dir: &Path, data_dir: &Path) -> bool {
    let cfg = NotifyConfig::load(&config_dir.join("notifications.yaml"));
    if !cfg.enabled {
        return false;
    }
    let now = ny_now();
    let today = now.date_naive().to_string();
    let flag = data_dir.join("summary.last");
    let last = fs::read_to_string(&flag).unwrap_or_default();
    if !should_send(now.hour(), &today, &last) {
        return false;
    }
    let msg = build(config_dir, data_dir, &today);
    match notify::send(&cfg, "summary", &msg) {
        Ok(()) => {
            let _ = fs::write(&flag, &today);
            true
        }
        Err(e) => {
            // transient (cooldown etc.) — retried next heartbeat; flag untouched
            eprintln!("summary: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_gate() {
        assert!(!should_send(8, "2026-11-30", ""), "before 9am");
        assert!(!should_send(9, "2026-11-30", "2026-11-30"), "already sent today");
        assert!(should_send(9, "2026-11-30", ""), "first chance of the day");
        assert!(should_send(23, "2026-11-30", "2026-11-29"), "new day");
        assert!(!should_send(7, "2026-11-30", "2026-11-29"), "early morning, not yet");
    }
}
