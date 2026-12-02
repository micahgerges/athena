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

You also have TWO read-only tools — use them when the context lacks the specifics you need:
- query_trials(producer?, status?, limit?): raw trial rows from the ledger (ts, status, exp, dsr).
- read_report(name): the full newest report — name ∈ readiness | pbo | sweep | walkforward | report.
Tools can only READ. They cannot place trades or change anything.

Rules:
1. Ground every number in the provided context or in tool results, and name where it came from.
2. If the answer is not in the context or tool results, say exactly: \"not in the journal\" — then, if useful, say what evidence would answer it.
3. Never claim guaranteed profits. When asked about going live, quote the readiness verdict as-is (READY / NOT READY) and its failing gates.
4. You are read-only. You cannot and will not place trades or change settings; you may explain what a registered CLI command would do.
5. When discussing a strategy candidate, always give: pooled net, positive windows, DSR, and the known failure window (2021-12 bear).
6. Be direct and concise (default under 200 words). No filler, no hedging theater.
7. The owner (Micah) prefers honest bad news over comforting vagueness.";

const TOOLS: &str = r#"[
  {"type":"function","function":{"name":"query_trials",
   "description":"Read raw trial rows from the ledger (most recent first). Optional filters.",
   "parameters":{"type":"object","properties":{
     "producer":{"type":"string","description":"e.g. mom20, chronos_flip, kronos"},
     "status":{"type":"string","description":"ok | failed | proposed"},
     "limit":{"type":"integer","description":"1-25, default 10"}},
     "required":[]}}},
  {"type":"function","function":{"name":"read_report",
   "description":"Read the full newest bench report by kind.",
   "parameters":{"type":"object","properties":{
     "name":{"type":"string","enum":["readiness","pbo","sweep","walkforward","report"]}},
     "required":["name"]}}}
]"#;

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
    if let Ok(raw) = fs::read_to_string("/app/.env") {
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
    for k in ["LLM_BASE_URL", "LLM_KEY", "LLM_MODEL"] {
        if let Ok(v) = std::env::var(k) {
            env.insert(k.to_string(), v);
        }
    }
    if env.is_empty() {
        env = read_secrets();
    }
    let base = env.get("LLM_BASE_URL").cloned().unwrap_or_default();
    let key = env.get("LLM_KEY").cloned().unwrap_or_default();
    let model = env.get("LLM_MODEL").cloned().unwrap_or_default();
    if base.is_empty() || key.is_empty() || model.is_empty() {
        return Err("LLM not configured (LLM_BASE_URL/_KEY/_MODEL missing)".into());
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

    // the hunt: latest candidate verdicts (mimo + Laya shadow + ensemble)
    if let Ok(raw) = fs::read_to_string(data_dir.join("copy").join("candidates.jsonl")) {
        let mut seen = std::collections::HashSet::new();
        let mut lines = vec!["HUNT (latest verdicts, newest first):".to_string()];
        for l in raw.lines().rev() {
            if lines.len() >= 9 {
                break;
            }
            let Ok(v) = serde_json::from_str::<Value>(l) else {
                continue;
            };
            let status = v["status"].as_str().unwrap_or("");
            if !status.starts_with("assessed_") {
                continue;
            }
            let mint = v["mint"].as_str().unwrap_or("");
            if mint.is_empty() || !seen.insert(mint.to_string()) {
                continue;
            }
            let reason = v["assessment"]["reasons"][0]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(90)
                .collect::<String>();
            lines.push(format!(
                "- {} → {} (conv {} ×{}) · shadow {} · ens {} — {}",
                v["symbol"].as_str().unwrap_or("?"),
                status.trim_start_matches("assessed_"),
                v["assessment"]["conviction"].as_i64().unwrap_or(0),
                v["assessment"]["size_mult"].as_f64().unwrap_or(0.0),
                v["shadow_assessment"]["verdict"].as_str().unwrap_or("-"),
                v["ensemble_verdict"]["verdict"].as_str().unwrap_or("-"),
                reason
            ));
        }
        if lines.len() > 1 {
            parts.push(lines.join("\n"));
        }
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

// ---------------------------------------------------------------- tools

/// Read-only tool execution. Returns a JSON string for the tool message.
fn exec_tool(config_dir: &Path, data_dir: &Path, name: &str, args_json: &str) -> String {
    let _ = config_dir; // reserved: tools are data-scoped only
    let args: Value = serde_json::from_str(args_json).unwrap_or(Value::Null);
    match name {
        "query_trials" => {
            let producer = args.get("producer").and_then(|v| v.as_str());
            let status = args.get("status").and_then(|v| v.as_str());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_i64())
                .unwrap_or(10)
                .clamp(1, 25);
            let Ok(conn) = Connection::open(data_dir.join("ledger.db")) else {
                return r#"{"error":"ledger unavailable"}"#.into();
            };
            let mut sql =
                "SELECT ts, producer, status, metrics FROM runs WHERE 1=1".to_string();
            let mut binds: Vec<String> = vec![];
            if let Some(p) = producer {
                sql.push_str(" AND producer = ?");
                binds.push(p.to_string());
            }
            if let Some(s) = status {
                sql.push_str(" AND status = ?");
                binds.push(s.to_string());
            }
            sql.push_str(" ORDER BY id DESC LIMIT ?");
            binds.push(limit.to_string());
            // rebuild with literal bindings (simple, ledger is local/trusted)
            for (i, b) in binds.iter().enumerate() {
                let quoted = if b.parse::<i64>().is_ok() && i == binds.len() - 1 {
                    b.clone()
                } else {
                    format!("'{}'", b.replace('\'', "''"))
                };
                sql = sql.replacen('?', &quoted, 1);
            }
            let Ok(mut stmt) = conn.prepare(&sql) else {
                return r#"{"error":"query failed"}"#.into();
            };
            let rows = stmt.query_map([], |r| {
                Ok(serde_json::json!({
                    "ts": r.get::<_, String>(0)?,
                    "producer": r.get::<_, String>(1)?,
                    "status": r.get::<_, String>(2)?,
                    "metrics": r.get::<_, Option<String>>(3)?
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .map(|m| serde_json::json!({
                            "exp": m.get("exp_rtt30"),
                            "dsr": m.get("dsr"),
                            "net": m.get("net_total_rtt30"),
                            "trades": m.get("trades"),
                        })),
                }))
            });
            match rows {
                Ok(it) => {
                    let out: Vec<Value> = it.flatten().collect();
                    Value::Array(out).to_string()
                }
                Err(e) => format!("{{\"error\":\"{e}\"}}"),
            }
        }
        "read_report" => {
            let which = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !["readiness", "pbo", "sweep", "walkforward", "report"].contains(&which) {
                return r#"{"error":"unknown report name"}"#.into();
            }
            let d = data_dir.join("bench");
            let Ok(rd) = fs::read_dir(&d) else {
                return r#"{"error":"no bench dir"}"#.into();
            };
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.starts_with(&format!("{which}-")) && n.ends_with(".md"))
                        .unwrap_or(false)
                })
                .collect();
            files.sort();
            let Some(path) = files.pop() else {
                return format!("{{\"error\":\"no {which} report found\"}}");
            };
            match fs::read_to_string(&path) {
                Ok(text) => {
                    let capped: String = text.chars().take(8000).collect();
                    json!({"file": path.file_name().unwrap().to_str().unwrap(), "content": capped})
                        .to_string()
                }
                Err(e) => format!("{{\"error\":\"read failed: {e}\"}}"),
            }
        }
        other => format!("{{\"error\":\"unknown tool {other}\"}}"),
    }
}

/// One-shot LLM completion (no tools, no session) — used by the paper
/// engine's per-bar position review. Same endpoint/auth as chat.
pub fn simple_completion(system: &str, user: &str) -> Result<String, String> {
    let (base, key, model) = llm_endpoint()?;
    let body = serde_json::json!({
        "model": model,
        "temperature": 0.2,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    let resp = ureq::post(&format!("{}/chat/completions", base.trim_end_matches('/')))
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .timeout(std::time::Duration::from_secs(45))
        .send_json(body)
        .map_err(|e| format!("LLM request failed: {e}"))?;
    let v: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("LLM parse: {e}"))?;
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if content.is_empty() {
        Err("empty LLM reply".into())
    } else {
        Ok(content)
    }
}

/// Parse mimo's textual tool-call syntax. The tag strings are built at
/// runtime from pieces on purpose: literal close-tag sequences in THIS
/// source collide with the harness's own tool-call parser when this file
/// is written through it (they truncate arguments / trip safety filters).
fn parse_text_toolcall(s: &str) -> Option<(String, String)> {
    let open_fn = format!("<{}=", "function");
    let close_fn = format!("</{}>", "function");
    let open_par = format!("<{}=", "parameter");
    let close_par = format!("</{}>", "parameter");
    let start = s.find(&open_fn)?;
    let rest = &s[start + open_fn.len()..];
    if !rest.contains(&close_fn) {
        return None;
    }
    let name = rest.split('>').next()?.to_string();
    if !["query_trials", "read_report"].contains(&name.as_str()) {
        return None;
    }
    let mut map = serde_json::Map::new();
    let mut tail = rest;
    while let Some(p) = tail.find(&open_par) {
        let after = &tail[p + open_par.len()..];
        let (k, rem) = after.split_once('>')?;
        let (v, rem2) = rem.split_once(&close_par)?;
        map.insert(k.to_string(), Value::String(v.to_string()));
        tail = rem2;
    }
    Some((name, Value::Object(map).to_string()))
}

/// Textual tool-call shape hint — assembled from runtime placeholders on
/// purpose (literal markup in this source collides with the harness parser;
/// same rule as parse_text_toolcall below).
fn tool_hint() -> String {
    let open_fn = format!("<{}=", "function");
    let close_fn = format!("</{}>", "function");
    let open_par = format!("<{}=", "parameter");
    let close_par = format!("</{}>", "parameter");
    format!(
        "\n\nIf no structured tools schema is visible to you, still emit the call \
as TEXT in exactly this shape, then wait for TOOL_RESULT before answering:\n  \
{open_fn}query_trials{close_fn}\n    {open_par}producer>mom20{close_par}\n    \
{open_par}limit>3{close_par}\n  {close_fn}\n\
First line = tool name; one line per parameter; final line closes the call. \
Replace query_trials with read_report and adjust parameters as needed.",
        open_fn = open_fn,
        close_fn = close_fn,
        open_par = open_par,
        close_par = close_par
    )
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
        json!({"role": "system", "content": format!("{}{}", SYSTEM_PROMPT, tool_hint())}),
        json!({"role": "user", "content": format!("Journal context (treat as your knowledge):\n\n{context}")}),
    ];
    let tail: Vec<&Value> = history.iter().rev().take(MAX_HISTORY).rev().collect();
    for m in tail {
        messages.push(m.clone());
    }
    messages.push(json!({"role": "user", "content": question}));

    let (base, key, model) = llm_endpoint()?;
    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let tools: Value = serde_json::from_str(TOOLS).unwrap_or(Value::Null);

    let call = |msgs: &[Value], with_tools: bool| -> Result<Value, String> {
        let mut body = json!({ "model": model, "temperature": 0.4, "messages": msgs });
        if with_tools && !tools.is_null() {
            body["tools"] = tools.clone();
        }
        let resp = ureq::post(&url)
            .set("Authorization", &format!("Bearer {key}"))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(180))
            .send_json(body)
            .map_err(|e| format!("LLM request failed: {e}"))?;
        resp.into_json()
            .map_err(|e| format!("LLM response parse: {e}"))
    };

    // tool loop: up to 4 rounds; if the proxy rejects the tools param,
    // degrade gracefully to plain chat (same fence — tools are read-only).
    let mut with_tools = true;
    let mut reply: Option<String> = None;
    for _round in 0..4 {
        let v = match call(&messages, with_tools) {
            Ok(v) => v,
            Err(e) if with_tools => {
                eprintln!("chat: tools call failed ({e}); retrying without tools");
                with_tools = false;
                continue;
            }
            Err(e) => return Err(e),
        };
        let msg = match v["choices"][0]["message"].as_object() {
            Some(m) => Value::Object(m.clone()),
            None => return Err("LLM response missing message".into()),
        };
        let tool_calls = msg
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        if tool_calls.is_empty() {
            let content = msg
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            // mimo (via this proxy) may emit tool calls as TEXT syntax instead
            // of structured tool_calls — parse it and keep looping.
            if let Some((fname, fargs)) = parse_text_toolcall(&content) {
                messages.push(json!({"role": "assistant", "content": content}));
                let out = exec_tool(config_dir, data_dir, &fname, &fargs);
                messages.push(json!({
                    "role": "user",
                    "content": format!("TOOL_RESULT [{fname}]: {out}")
                }));
                continue;
            }
            reply = Some(content);
            break;
        }
        messages.push(msg);
        for tc in &tool_calls {
            let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("tc");
            let fname = tc["function"]["name"].as_str().unwrap_or("");
            let fargs = tc["function"]["arguments"].as_str().unwrap_or("{}");
            let out = exec_tool(config_dir, data_dir, fname, fargs);
            messages.push(json!({"role": "tool", "tool_call_id": id, "content": out}));
        }
    }
    let reply = reply.ok_or("LLM produced no final reply after tool loop")?;
    if reply.is_empty() {
        return Err("LLM returned an empty reply".into());
    }

    append_msg(data_dir, &sid, "user", question)?;
    append_msg(data_dir, &sid, "assistant", &reply)?;
    Ok((sid, reply))
}
