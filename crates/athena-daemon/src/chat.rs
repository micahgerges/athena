//! Interactive chat — read-only analyst over the journal.
//!
//! Sessions persist to data/chat/<id>.jsonl (part of the brain: they back up
//! and travel with the USB). Every turn: bounded context (roster, ledger
//! stats, distilled rules, open hypotheses, newest report summaries, system
//! state) + last 12 turns → simurg (opencode-go / mimo). The chat surface
//! has NO write path to trading state — controls stay behind the explicit
//! token-gated buttons (fence is architectural, not just prompt-deep).

use athena_risk::{KillSwitch, RiskState};
use chrono::Utc;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const SYSTEM_PROMPT: &str = "You are Athena — the analyst of a self-improving crypto trading research harness. \
You see a bounded context: model roster, trial-ledger statistics, distilled rules, open hypotheses, \
newest backtest/walk-forward/PBO/readiness report summaries, and current system state (kill switch, pause).

Rules:
1. Ground every number in the provided context and name the report it came from.
2. If the answer is not in the context, say exactly: \"not in the journal\" — then, if useful, say what evidence would answer it.
3. Never claim guaranteed profits. When asked about going live, quote the readiness verdict as-is (READY / NOT READY) and its failing gates.
4. You are read-only. You cannot and will not place trades or change settings; you may explain what a registered CLI command would do.
5. When discussing a strategy candidate, always give: pooled net, positive windows, DSR, and the known failure window (2021-12 bear).
6. Be direct and concise (default under 200 words). No filler, no hedging theater.
7. The owner (Micah) prefers honest bad news over comforting vagueness.";

const MAX_HISTORY: usize = 12;
const MAX_CONTEXT: usize = 22_000;

fn chat_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("chat")
}

fn valid_sid(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= 48
        && sid.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn read_secrets() -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if let Ok(raw) = fs::read_to_string("/app/secrets/.env") {
        for line in raw.lines() {
            if line.starts_with('#') || !line.contains('=') {
                continue;
            }
            let (k, v) = line.split_once('=').unwrap();
            out.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    out
}

fn llm_endpoint() -> Result<(String, String, String), String> {
    let mut env = std::collections::HashMap::new();
    for k in ["ATHENA_LLM_BASE_URL", "ATHENA_LLM_KEY", "ATHENA_LLM_MODEL"] {
        if let Ok(v) = std::env::var(k) {
            env.insert(k.to_string(), v);
        }
    }
    if env.is_empty() {
        env = read_secrets();
    }
    let base = env.get("ATHENA_LLM_BASE_URL").cloned().unwrap_or_default();
    let key = env.get("ATHENA_LLM_KEY").cloned().unwrap_or_default();
    let model = env.get("ATHENA_LLM_MODEL").cloned().unwrap_or_default();
    if base.is_empty() || key.is_empty() || model.is_empty() {
        return Err("LLM not configured (ATHENA_LLM_BASE_URL/_KEY/_MODEL missing)".into());
    }
    Ok((base, key, model))
}

// ---------------------------------------------------------------- context

fn ledger_stats(data_dir: &Path) -> Vec<Value> {
    let Ok(conn) = Connection::open(data_dir.join("ledger.db")) else {
        return vec![];
    };
    let Ok(mut stmt) =
        conn.prepare("SELECT producer, status, metrics FROM runs ORDER BY id DESC")
    else {
        return vec![];
    };
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .ok();
    let mut stats: std::collections::HashMap<String, Value> = Default::default();
    // Option<MappedRows> → rows → Results: flatten twice (option, then result)
    for (prod, status, metrics) in rows.into_iter().flatten().flatten() {
        let e = stats.entry(prod.clone()).or_insert_with(|| {
            json!({"runs": 0, "ok": 0, "failed": 0, "best_dsr": Value::Null, "latest_exp": Value::Null})
        });
        e["runs"] = json!(e["runs"].as_u64().unwrap_or(0) + 1);
        if status == "ok" {
            e["ok"] = json!(e["ok"].as_u64().unwrap_or(0) + 1);
        } else if status == "failed" {
            e["failed"] = json!(e["failed"].as_u64().unwrap_or(0) + 1);
        }
        if let Some(m) = metrics.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            if let Some(d) = m.get("dsr").and_then(|x| x.as_f64()) {
                let best = e["best_dsr"].as_f64().unwrap_or(-1.0);
                if d > best {
                    e["best_dsr"] = json!(d);
                }
            }
            if e["latest_exp"].is_null() {
                if let Some(x) = m.get("exp_rtt30") {
                    e["latest_exp"] = x.clone();
                }
            }
        }
    }
    let mut out: Vec<Value> = stats.into_iter().map(|(k, mut v)| {
        v["producer"] = json!(k);
        v
    }).collect();
    out.sort_by_key(|v| v["producer"].as_str().unwrap_or("").to_string());
    out
}

fn newest_report_lines(data_dir: &Path, prefix: &str, patterns: &[&str], cap: usize) -> Vec<String> {
    let d = data_dir.join("bench");
    let Ok(rd) = fs::read_dir(&d) else {
        return vec![];
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(&format!("{prefix}-")) && n.ends_with(".md"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let Some(path) = files.pop() else {
        return vec![];
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return vec![];
    };
    let mut out = vec![format!("### {} ###", path.file_name().unwrap().to_str().unwrap())];
    for line in text.lines() {
        if patterns.iter().any(|p| line.starts_with(p)) {
            out.push(line.to_string());
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

pub fn build_context(config_dir: &Path, data_dir: &Path) -> String {
    let mut parts: Vec<String> = vec![];

    // system state
    let kill = KillSwitch::new(data_dir).tripped();
    let paused = RiskState::load(&data_dir.join("state.json"))
        .map(|s| s.paused)
        .unwrap_or(false);
    parts.push(format!(
        "SYSTEM STATE: kill={} · paused={}",
        kill.as_ref().map(|k| format!("TRIPPED ({})", k.reason)).unwrap_or("armed".into()),
        paused
    ));

    // roster
    if let Ok(raw) = fs::read_to_string(config_dir.join("producers.yaml")) {
        if let Ok(v) = serde_yaml::from_str::<serde_yaml::Value>(&raw) {
            let mut lines = vec!["MODEL ROSTER:".to_string()];
            if let Some(list) = v.get("producers").and_then(|p| p.as_sequence()) {
                for p in list {
                    lines.push(format!(
                        "- {} [{}] ({}): {}",
                        p["id"].as_str().unwrap_or("?"),
                        p["status"].as_str().unwrap_or("?"),
                        p["role"].as_str().unwrap_or("?"),
                        p["purpose"].as_str().unwrap_or("")
                    ));
                }
            }
            parts.push(lines.join("\n"));
        }
    }

    // ledger stats
    let stats = ledger_stats(data_dir);
    if !stats.is_empty() {
        let lines: Vec<String> = stats
            .iter()
            .map(|s| {
                format!(
                    "- {}: {} runs ({} ok / {} failed) best_dsr={} latest_exp={}",
                    s["producer"],
                    s["runs"],
                    s["ok"],
                    s["failed"],
                    fmt(&s["best_dsr"]),
                    fmt(&s["latest_exp"])
                )
            })
            .collect();
        parts.push(format!("TRIAL LEDGER:\n{}", lines.join("\n")));
    }

    // distilled rules + hypotheses
    if let Ok(raw) = fs::read_to_string(data_dir.join("memory/rules.json")) {
        if let Ok(rules) = serde_json::from_str::<Vec<Value>>(&raw) {
            let lines: Vec<String> = rules
                .iter()
                .map(|r| {
                    format!(
                        "- ({}×) {}",
                        r["times_reinforced"], r["rule"].as_str().unwrap_or("")
                    )
                })
                .collect();
            parts.push(format!("DISTILLED RULES:\n{}", lines.join("\n")));
        }
    }
    if let Ok(raw) = fs::read_to_string(data_dir.join("memory/hypotheses.jsonl")) {
        let all: Vec<Value> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();
        let lines: Vec<String> = all
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(|h| {
                format!(
                    "- [{}] {}: {}",
                    h["status"], h["id"], h["statement"]
                )
            })
            .collect();
        if !lines.is_empty() {
            parts.push(format!("OPEN HYPOTHESES (proposed, untested):\n{}", lines.join("\n")));
        }
    }

    // newest reports (summaries only)
    let bench_patterns = [
        "## ", "**POOLED", "**windows positive", "**combos tested",
        "**positive-after-costs", "- **", "**CANDIDATE", "## OVERALL",
        "verdict:", "| G", "- **BTC", "- **ETH",
    ];
    let mut report_lines = vec!["LATEST REPORTS:".to_string()];
    for prefix in ["readiness", "pbo", "walkforward", "sweep", "report"] {
        report_lines.extend(newest_report_lines(data_dir, prefix, &bench_patterns, 40));
    }
    parts.push(report_lines.join("\n"));

    let ctx = parts.join("\n\n");
    if ctx.len() > MAX_CONTEXT {
        ctx[..MAX_CONTEXT].to_string()
    } else {
        ctx
    }
}

fn fmt(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::Number(n) => format!("{n}"),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------- sessions

fn sid_path(data_dir: &Path, sid: &str) -> Result<PathBuf, String> {
    if !valid_sid(sid) {
        return Err("invalid session id".into());
    }
    Ok(chat_dir(data_dir).join(format!("{sid}.jsonl")))
}

pub fn list_sessions(data_dir: &Path) -> Vec<Value> {
    let Ok(rd) = fs::read_dir(chat_dir(data_dir)) else {
        return vec![];
    };
    let mut out: Vec<Value> = vec![];
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let sid = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let (updated, preview) = match fs::read_to_string(&path) {
            Ok(text) => {
                let updated = text
                    .lines()
                    .last()
                    .and_then(|l| serde_json::from_str::<Value>(l).ok())
                    .and_then(|v| v["ts"].as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                let preview = text
                    .lines()
                    .find_map(|l| {
                        serde_json::from_str::<Value>(l).ok().filter(|v| v["role"] == "user")
                    })
                    .and_then(|v| v["content"].as_str().map(|s| s.chars().take(70).collect::<String>()))
                    .unwrap_or_default();
                (updated, preview)
            }
            Err(_) => (String::new(), String::new()),
        };
        out.push(json!({"id": sid, "updated": updated, "preview": preview}));
    }
    out.sort_by_key(|v| std::cmp::Reverse(v["updated"].as_str().unwrap_or("").to_string()));
    out
}

pub fn load_messages(data_dir: &Path, sid: &str) -> Result<Vec<Value>, String> {
    let path = sid_path(data_dir, sid)?;
    if !path.exists() {
        return Ok(vec![]);
    }
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect())
}

fn append_msg(data_dir: &Path, sid: &str, role: &str, content: &str) -> Result<(), String> {
    let dir = chat_dir(data_dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = sid_path(data_dir, sid)?;
    let row = json!({"ts": Utc::now().to_rfc3339(), "role": role, "content": content});
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{}", row.to_string()).map_err(|e| e.to_string())
}

/// One chat turn. Returns (session_id, reply). Nothing is persisted unless
/// the LLM call succeeds (clean retry on failure — fail toward silence).
pub fn complete(
    config_dir: &Path,
    data_dir: &Path,
    session_id: Option<String>,
    question: &str,
) -> Result<(String, String), String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("empty message".into());
    }
    if question.len() > 4000 {
        return Err("message too long (4000 chars max)".into());
    }
    let sid = match session_id {
        Some(s) if !s.is_empty() => {
            if !valid_sid(&s) {
                return Err("invalid session id".into());
            }
            s
        }
        _ => format!("s-{:x}", Utc::now().timestamp()),
    };

    let history = load_messages(data_dir, &sid)?;
    let context = build_context(config_dir, data_dir);

    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": SYSTEM_PROMPT}),
        json!({"role": "user", "content": format!("Journal context (treat as your knowledge):\n\n{context}")}),
    ];
    let tail: Vec<&Value> = history.iter().rev().take(MAX_HISTORY).rev().collect();
    for m in tail {
        messages.push(m.clone());
    }
    messages.push(json!({"role": "user", "content": question}));

    let (base, key, model) = llm_endpoint()?;
    let body = json!({
        "model": model,
        "temperature": 0.4,
        "messages": messages,
    });
    let resp = ureq::post(&format!("{}/chat/completions", base.trim_end_matches('/')))
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .timeout(std::time::Duration::from_secs(180))
        .send_json(body)
        .map_err(|e| format!("LLM request failed: {e}"))?;
    let v: Value = resp.into_json().map_err(|e| format!("LLM response parse: {e}"))?;
    let reply = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if reply.is_empty() {
        return Err("LLM returned an empty reply".into());
    }

    append_msg(data_dir, &sid, "user", question)?;
    append_msg(data_dir, &sid, "assistant", &reply)?;
    Ok((sid, reply))
}
