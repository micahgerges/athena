//! Scout scheduler: runs `python -m athena_research scout` on an interval in
//! a DETACHED thread. The hunt (rate-limited safety APIs + up to 3 LLM calls)
//! can take minutes — it must never stall the heartbeat's paper engine.
//!
//! Owner (2026-12-01): the robot hunts for coins itself — this is the hook
//! that gives the daemon its own researcher.

use athena_journal::Journal;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Hard ceiling for one hunt pass — past this the subprocess is killed
/// (a hung HTTP call must not leak threads forever).
const RUN_TIMEOUT: Duration = Duration::from_secs(900);

#[derive(Deserialize, Debug)]
struct AgentCfg {
    #[serde(default = "enabled_default")]
    enabled: bool,
    #[serde(default = "interval_default")]
    interval_secs: u64,
    /// fomo top-traders scorecard refresh (the Intel table) — the scout
    /// job runs it automatically (owner: "not something i have to
    /// manually run"). Default6h: the leaderboard moves slowly and the
    /// scrape should stay polite.
    #[serde(default = "copy_fetch_default")]
    copy_fetch_interval_secs: u64,
}

fn enabled_default() -> bool {
    true
}
fn interval_default() -> u64 {
    600
}
fn copy_fetch_default() -> u64 {
    21600
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_cfg(raw: &str) -> AgentCfg {
    serde_yaml::from_str(raw).unwrap_or(AgentCfg {
        enabled: enabled_default(),
        interval_secs: interval_default(),
        copy_fetch_interval_secs: copy_fetch_default(),
    })
}

/// Epoch state file (last run) — path-based so the hunt and the intel
/// refresh keep separate clocks.
fn load_epoch(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("last_epoch").and_then(|e| e.as_u64()))
        .unwrap_or(0)
}

fn save_epoch(path: &Path, last: u64) {
    let _ = fs::write(path, json!({ "last_epoch": last }).to_string());
}

fn load_state(data_dir: &Path) -> u64 {
    load_epoch(&data_dir.join("agent_state.json"))
}

fn save_state(data_dir: &Path, last: u64) {
    save_epoch(&data_dir.join("agent_state.json"), last);
}

fn due(now: u64, last: u64, interval: u64) -> bool {
    now.saturating_sub(last) >= interval.max(60)
}

/// Human-readable hunt schedule for the job panel: disabled / running /
/// next due. Same cfg+state+lock truth `maybe_tick` gates on.
pub fn schedule_note(config_dir: &Path, data_dir: &Path) -> String {
    if !config_dir.join("agent.yaml").exists() {
        return "no agent.yaml".into();
    }
    let cfg = match fs::read_to_string(config_dir.join("agent.yaml")) {
        Ok(raw) => parse_cfg(&raw),
        Err(_) => AgentCfg {
            enabled: enabled_default(),
            interval_secs: interval_default(),
            copy_fetch_interval_secs: copy_fetch_default(),
        },
    };
    if !cfg.enabled {
        return "hunt disabled (agent.yaml)".into();
    }
    if let Ok(md) = fs::metadata(data_dir.join("copy/.scout.lock")) {
        let fresh = md
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|d| d.as_secs() < 1000)
            .unwrap_or(false);
        if fresh {
            return "hunt pass running".into();
        }
    }
    let now = now_epoch();
    let last = load_state(data_dir);
    if due(now, last, cfg.interval_secs) {
        "hunt due".into()
    } else {
        let remain = cfg.interval_secs.max(60) - now.saturating_sub(last);
        format!("next hunt in {}m", (remain + 59) / 60)
    }
}

/// Intel refresh: the fomo top-traders scorecard (the Intel tab's main
/// table). Due-gated by `agent.yaml → copy_fetch_interval_secs` (6h) —
/// the SCOUT job owns it so nothing is ever fetched "by hand"
/// (owner: "make the intel tables live … not something i have to
/// manually run"). Marked BEFORE launch: a crash cannot cause a retry
/// storm, and the next due window is simply skipped forward.
pub fn maybe_refresh_intel(config_dir: &Path, data_dir: &Path) -> Vec<String> {
    let cfg = match fs::read_to_string(config_dir.join("agent.yaml")) {
        Ok(raw) => parse_cfg(&raw),
        Err(_) => AgentCfg {
            enabled: enabled_default(),
            interval_secs: interval_default(),
            copy_fetch_interval_secs: copy_fetch_default(),
        },
    };
    if !cfg.enabled {
        return vec![];
    }
    let state_path = data_dir.join("copy/.fetch_state.json");
    let now = now_epoch();
    if !intel_due(cfg.copy_fetch_interval_secs, load_epoch(&state_path), now) {
        return vec![];
    }
    save_epoch(&state_path, now);
    let dd = data_dir.to_path_buf();
    std::thread::spawn(move || run_copy_fetch(&dd));
    vec!["intel refresh launched (fomo top-traders scorecard)".into()]
}

fn intel_due(interval: u64, last: u64, now: u64) -> bool {
    now.saturating_sub(last) >= interval.max(600)
}

fn run_copy_fetch(data_dir: &Path) {
    let cmd = std::process::Command::new("python")
        .args(["-m", "athena_research", "copy"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let child = match cmd {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[intel] spawn failed: {e}");
            journal_error(data_dir, &format!("intel fetch failed: {e}"));
            return;
        }
    };
    let (ok, out, err) = wait_capture(child, Duration::from_secs(300));
    // the scorecard table → console (the hunt's own narration stays SCOUT-prefixed)
    for line in out.lines() {
        if !line.trim().is_empty() {
            println!("[intel] {line}");
        }
    }
    if !ok {
        let tail: String = err
            .lines()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        eprintln!("[intel] fetch failed: {tail}");
        journal_error(data_dir, &format!("intel fetch failed: {tail}"));
    }
}

/// Wait for a child up to `timeout` (killing it past that), then capture
/// stdout/stderr. Shared by the hunt pass and the intel refresh.
fn wait_capture(mut child: std::process::Child, timeout: Duration) -> (bool, String, String) {
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(_) => break None,
        }
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut stdout);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut stderr);
    }
    (status.map(|s| s.success()).unwrap_or(false), stdout, stderr)
}

/// Heartbeat hook. Returns immediate events only (launch/failure notes) —
/// the actual SCOUT lines are printed and journaled by the spawned thread.
pub fn maybe_tick(config_dir: &Path, data_dir: &Path) -> Vec<String> {
    let cfg = match fs::read_to_string(config_dir.join("agent.yaml")) {
        Ok(raw) => parse_cfg(&raw),
        Err(_) => AgentCfg {
            enabled: enabled_default(),
            interval_secs: interval_default(),
            copy_fetch_interval_secs: copy_fetch_default(),
        },
    };
    if !cfg.enabled {
        return vec![];
    }
    // python-side lock is authoritative — skip spawns while a pass (even a
    // manual one) is still running; it clears on exit or goes stale past
    // RUN_TIMEOUT
    if let Ok(md) = fs::metadata(data_dir.join("copy/.scout.lock")) {
        let fresh = md
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|d| d.as_secs() < 1000)
            .unwrap_or(false);
        if fresh {
            return vec![];
        }
    }
    let now = now_epoch();
    if !due(now, load_state(data_dir), cfg.interval_secs) {
        return vec![];
    }
    // mark BEFORE launching: a crash mid-run cannot cause a retry storm
    save_state(data_dir, now);

    let cd = config_dir.to_path_buf();
    let dd = data_dir.to_path_buf();
    std::thread::spawn(move || run_pass(&cd, &dd));
    vec!["hunt pass launched (scout → safety → LLM assess)".into()]
}

fn run_pass(config_dir: &Path, data_dir: &Path) {
    let cmd = std::process::Command::new("python")
        .args(["-m", "athena_research", "scout"])
        .args(["--config-dir", &config_dir.display().to_string()])
        .args(["--data-dir", &data_dir.display().to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();

    let child = match cmd {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[scout] spawn failed: {e}");
            journal_error(data_dir, &format!("spawn failed: {e}"));
            return;
        }
    };

    let (ok, stdout, stderr) = wait_capture(child, RUN_TIMEOUT);
    if !ok {
        let tail: String = stderr
            .lines()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        eprintln!("[scout] pass failed: {tail}");
        journal_error(data_dir, &format!("pass failed: {tail}"));
    }

    // SCOUT lines → console + journal (the hunt's own narration)
    let journal = Journal::open(&data_dir.join("state.db"));
    for line in stdout.lines().filter(|l| l.starts_with("SCOUT")) {
        println!("[scout] {line}");
        // the pass summary → file for the v2 job panel to show verbatim
        if line.starts_with("SCOUT pass:") {
            let _ = fs::write(data_dir.join("scout_last.txt"), line);
        }
        if let Ok(j) = &journal {
            let _ = j.append("scout", "agent", &json!({ "event": line }));
        }
    }
    // non-SCOUT python noise stays in the console only
    for line in stdout.lines().filter(|l| !l.starts_with("SCOUT")) {
        if !line.trim().is_empty() {
            println!("[scout:py] {line}");
        }
    }
}

fn journal_error(data_dir: &Path, msg: &str) {
    if let Ok(j) = Journal::open(&data_dir.join("state.db")) {
        let _ = j.append("scout_error", "agent", &json!({ "error": msg }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_defaults_when_missing_or_junk() {
        let c = parse_cfg("");
        assert!(c.enabled && c.interval_secs == 600 && c.copy_fetch_interval_secs == 21600);
        let c = parse_cfg(":::not yaml");
        assert!(c.enabled && c.interval_secs == 600 && c.copy_fetch_interval_secs == 21600);
        let c = parse_cfg("enabled: false\ninterval_secs: 120\ncopy_fetch_interval_secs: 600\n");
        assert!(!c.enabled && c.interval_secs == 120 && c.copy_fetch_interval_secs == 600);
    }

    #[test]
    fn intel_due_gate_and_floor() {
        assert!(intel_due(21600, 0, 100_000));        // never ran → due
        assert!(!intel_due(21600, 99_000, 100_000));  // fresh → not due
        assert!(!intel_due(21600, 100_000, 100_000)); // same second → not due
        assert!(intel_due(600, 0, 600));              // floor: interval hits it
        assert!(!intel_due(1, 999, 1_000));           // silly interval →600s floor
        assert!(intel_due(1, 0, 600));
    }

    #[test]
    fn due_gating_and_floor() {
        assert!(due(1000, 0, 600));       // never ran → due
        assert!(!due(1000, 900, 600));    // 100s ago → not due
        assert!(due(1000, 300, 600));     // 700s ago → due
        assert!(!due(1000, 999, 600));    // 1s ago → not due
        // interval floor: a silly small interval cannot spin the loop
        assert!(due(1000, 999, 1) == false); // 1s < 60s floor
        assert!(due(1000, 900, 1));           // 100s ≥ 60s floor
    }

    #[test]
    fn state_roundtrip() {
        let td = std::env::temp_dir().join(format!(
            "athena-scout-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&td).unwrap();
        assert_eq!(load_state(&td), 0);
        save_state(&td, 12345);
        assert_eq!(load_state(&td), 12345);
        let _ = fs::remove_dir_all(&td);
    }
}
