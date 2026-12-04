//! Paper trading — frozen configs on the LIVE feed, simulated fills.
//!
//! Option C (owner, 2026-11-30): paper runs NOW as an evidence generator
//! while the readiness bar stays hard-gated for real money (M4). Same math
//! as the research backtest (entry = signal bar close + round-trip costs,
//! exit = close[t+h] − costs, time-based) so paper results stay comparable
//! to walk-forward evidence — differences: real Kraken feed, live cadence,
//! and every intent goes through the REAL risk gate (shared kill switch
//! and pause flag with the live system).
//!
//! v1 = long-only, time-based exits (no hard stop; the gate sizes as if
//! `stop_distance_frac` from config to keep per-trade risk bounded).

use athena_risk::{KillSwitch, RiskConfig, RiskGate, RiskState};
use athena_core::{AccountState, OrderIntent, Side};
use crate::bars;
use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaperCfg {
    pub id: String,
    pub pair: String,
    #[serde(default = "d_producer")]
    pub producer: String,
    #[serde(default)]
    pub gate: String,
    pub horizon: usize,
    #[serde(default)]
    pub k: f64,
    #[serde(default = "d_pos_frac")]
    pub position_frac: f64,
    /// Stop distance used BOTH by the risk gate (sizing) and as the live
    /// stop-loss of the exit policy — one number, one truth.
    #[serde(default = "d_stop")]
    pub stop_distance_frac: f64,
    // ---- dynamic exit policy (defaults are provisional; every variant is
    //      a registered config and can be walk-forward-tested offline) ----
    #[serde(default = "d_tp")]
    pub tp: f64,
    #[serde(default = "d_trail_act")]
    pub trail_activate: f64,
    #[serde(default = "d_trail_pct")]
    pub trail_pct: f64,
    #[serde(default = "d_true")]
    pub signal_flip_exit: bool,
    /// The old fixed hold, DEMOTED to a disaster backstop.
    #[serde(default = "d_max_hold")]
    pub max_hold_h: i64,
    // ---- scout-born memecoin lane (execution bridge, 2026-12-01) ----
    /// "major" (default) | "meme" — memes are dropped from the universe on
    /// exit so re-entry only ever happens on a FRESH take verdict.
    #[serde(default = "d_kind_major")]
    pub kind: String,
    /// "signal" (producer decides entry) | "event" (a scout TAKE queued
    /// this entry) — event entries run the SAME risk gate, never around it.
    #[serde(default = "d_entry_signal")]
    pub entry_mode: String,
    /// event entries wait here until the gate approves them on the next bar.
    #[serde(default)]
    pub pending_entry: bool,
    /// LLM conviction shaper 0..=1 — scales size DOWN from position_frac;
    /// the gate's absolute cap still wins (it can only shrink further).
    #[serde(default = "d_one")]
    pub size_mult: f64,
    #[serde(default = "d_net_solana")]
    pub network: String,
    /// GeckoTerminal pool address (hourly bars source for memes).
    #[serde(default)]
    pub pool: String,
    /// Human name for the UI and journal ("Huss") — memes get it from the
    /// take row; empty = callers fall back to id/pair.
    #[serde(default)]
    pub label: String,
}

fn d_kind_major() -> String {
    "major".into()
}
fn d_entry_signal() -> String {
    "signal".into()
}
fn d_one() -> f64 {
    1.0
}
fn d_net_solana() -> String {
    "solana".into()
}

fn d_producer() -> String {
    "mom20".into()
}
fn d_pos_frac() -> f64 {
    0.25
}
fn d_stop() -> f64 {
    0.04
}
fn d_tp() -> f64 {
    0.08
}
fn d_trail_act() -> f64 {
    0.04
}
fn d_trail_pct() -> f64 {
    0.10
}
fn d_true() -> bool {
    true
}
fn d_max_hold() -> i64 {
    168
}

/// Memecoin lane knobs (execution bridge). OWNER-EDITABLE in paper.yaml.
#[derive(Debug, Clone, Deserialize)]
pub struct MemeCfg {
    #[serde(default = "m_max_open")]
    pub max_open: usize,
    #[serde(default = "m_frac")]
    pub position_frac: f64,
    #[serde(default = "m_stop")]
    pub stop_distance_frac: f64,
    #[serde(default = "m_tp")]
    pub tp: f64,
    #[serde(default = "m_trail_act")]
    pub trail_activate: f64,
    #[serde(default = "m_trail_pct")]
    pub trail_pct: f64,
    #[serde(default = "m_hold")]
    pub max_hold_h: i64,
    #[serde(default = "m_horizon")]
    pub horizon: usize,
    /// a TAKE older than this never enters (cooldown may re-judge it later)
    #[serde(default = "m_take_ttl")]
    pub take_ttl_secs: i64,
}

fn m_max_open() -> usize {
    5
}
fn m_frac() -> f64 {
    0.05
}
fn m_stop() -> f64 {
    0.20
}
fn m_tp() -> f64 {
    0.30
}
fn m_trail_act() -> f64 {
    0.25
}
fn m_trail_pct() -> f64 {
    0.30
}
fn m_hold() -> i64 {
    72
}
fn m_horizon() -> usize {
    12
}
fn m_take_ttl() -> i64 {
    1800
}

impl Default for MemeCfg {
    fn default() -> Self {
        Self {
            max_open: m_max_open(),
            position_frac: m_frac(),
            stop_distance_frac: m_stop(),
            tp: m_tp(),
            trail_activate: m_trail_act(),
            trail_pct: m_trail_pct(),
            max_hold_h: m_hold(),
            horizon: m_horizon(),
            take_ttl_secs: m_take_ttl(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PaperFile {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "d_equity")]
    pub equity_usd: f64,
    #[serde(default = "d_fee")]
    pub fee_bps: f64,
    #[serde(default = "d_slip")]
    pub slippage_bps: f64,
    /// LLM position review each bar: the model may EXIT (de-risk) only —
    /// never open anything, never touch the gate. Failures = hold.
    #[serde(default)]
    pub llm_review: bool,
    /// Trade timeframe in minutes for the MAJORS (memes are Gecko
    /// hourly by design — event lane always runs60). Phase1 =60 =
    /// first validation (DESIGN §14.3); a registered trial picks the
    /// dynamic timeframe later. Horizon converts to bars via
    /// horizon_bars() so "48h" stays48 HOURS at any tf.
    #[serde(default = "d_tf")]
    pub tf_minutes: u32,
    #[serde(default)]
    pub configs: Vec<PaperCfg>,
    /// Memecoin lane (scout takes → gate → Gecko hourly bars).
    #[serde(default)]
    pub meme: MemeCfg,
}

fn d_equity() -> f64 {
    1000.0
}
fn d_fee() -> f64 {
    10.0
}
fn d_slip() -> f64 {
    5.0
}
fn d_tf() -> u32 {
    60
}

/// Horizon (hours, per config) → bars at the active timeframe.
/// At tf=60 this is identity — phase1 behavior is byte-identical.
fn horizon_bars(horizon_hours: usize, tf_minutes: u32) -> usize {
    let tf = tf_minutes.max(1) as u64;
    ((horizon_hours as u64 * 60 / tf).max(1)) as usize
}

impl PaperFile {
    pub fn load(config_dir: &Path) -> Self {
        fs::read_to_string(config_dir.join("paper.yaml"))
            .ok()
            .and_then(|raw| serde_yaml::from_str(&raw).ok())
            .unwrap_or(Self {
                enabled: false,
                equity_usd: d_equity(),
                fee_bps: d_fee(),
                slippage_bps: d_slip(),
                llm_review: false,
                tf_minutes: d_tf(),
                configs: vec![],
                meme: MemeCfg::default(),
            })
    }

    /// Static configs + the scout-born memecoin universe (data/universe.json).
    /// Every tick-path caller uses THIS so meme positions live and die with
    /// their take verdicts.
    pub fn load_with_universe(config_dir: &Path, data_dir: &Path) -> Self {
        let mut pf = Self::load(config_dir);
        let uni = load_universe(data_dir);
        for e in uni.entries {
            if !pf.configs.iter().any(|c| c.id == e.id) {
                pf.configs.push(e);
            }
        }
        pf
    }
}

// ------------------------------------------------------------- universe

/// The execution bridge: scout TAKE verdicts become queued entries here.
/// `processed` = mint → newest take timestamp already acted on (idempotency
/// across heartbeats; a FRESH take after an exit may re-enter).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Universe {
    #[serde(default)]
    pub entries: Vec<PaperCfg>,
    #[serde(default)]
    pub processed: std::collections::HashMap<String, i64>,
}

fn universe_path(data_dir: &Path) -> PathBuf {
    data_dir.join("universe.json")
}

pub fn load_universe(data_dir: &Path) -> Universe {
    fs::read_to_string(universe_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_universe(data_dir: &Path, uni: &Universe) -> Result<(), String> {
    if let Some(dir) = data_dir.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(universe_path(data_dir), serde_json::to_string_pretty(uni).unwrap())
        .map_err(|e| e.to_string())
}

/// Drop a meme entry (position exited, or the gate vetoed the take).
pub fn universe_remove(data_dir: &Path, cfg_id: &str) {
    let mut uni = load_universe(data_dir);
    let before = uni.entries.len();
    uni.entries.retain(|e| e.id != cfg_id);
    if uni.entries.len() != before {
        let _ = save_universe(data_dir, &uni);
    }
}

/// Clear pending after a successful gate-approved entry.
pub fn universe_entered(data_dir: &Path, cfg_id: &str) {
    let mut uni = load_universe(data_dir);
    if let Some(e) = uni.entries.iter_mut().find(|e| e.id == cfg_id) {
        e.pending_entry = false;
        let _ = save_universe(data_dir, &uni);
    }
}

// ------------------------------------------------------ execution bridge

fn short(pair: &str) -> String {
    pair.chars().take(8).collect()
}

/// Journal-visible identity: cfg id + human label when we have one
/// (`meme-CUg7AzWL(Huss)` — the mint stays for debugging, the name reads).
fn tag(cfg: &PaperCfg) -> String {
    if cfg.label.is_empty() {
        cfg.id.clone()
    } else {
        format!("{}({})", cfg.id, cfg.label)
    }
}

/// Scout TAKE verdicts → queued universe entries. Idempotent (processed
/// map), slot-capped (paper.yaml `meme.max_open`), freshness-bounded
/// (`meme.take_ttl_secs` — an old take is a take that was never judged
/// again). The actual fill happens in `tick()` through the ordinary risk
/// gate: the scout chooses, the gate decides size, nobody bypasses it.
pub fn process_takes(data_dir: &Path, cfg_file: &PaperFile) -> Vec<String> {
    let mut events = vec![];
    if !cfg_file.enabled {
        return events;
    }
    let meme = &cfg_file.meme;
    let now = Utc::now().timestamp();
    let mut uni = load_universe(data_dir);
    let mut changed = false;

    let raw = match fs::read_to_string(data_dir.join("copy").join("candidates.jsonl")) {
        Ok(r) => r,
        Err(_) => return events,
    };

    for line in raw.lines().rev() {
        let v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("status").and_then(|s| s.as_str()) != Some("assessed_take") {
            continue;
        }
        let ts = v.get("ts_unix").and_then(|t| t.as_i64()).unwrap_or(0);
        let mint = match v.get("mint").and_then(|m| m.as_str()) {
            Some(m) => m.to_string(),
            None => continue,
        };
        let sym = v.get("symbol").and_then(|s| s.as_str()).unwrap_or("?").to_string();

        // already-tracked mint: UI identity backfill (freshness-INdependent
        // — a stale take still knows the coin's name) + idempotency record
        if uni.entries.iter().any(|e| e.pair == mint) {
            if let Some(e) = uni.entries.iter_mut().find(|e| e.pair == mint) {
                if e.label.is_empty() && sym != "?" {
                    e.label = sym;
                    changed = true;
                }
            }
            let cur = uni.processed.get(&mint).copied().unwrap_or(0);
            if ts > cur {
                uni.processed.insert(mint, ts);
                changed = true;
            }
            continue;
        }

        if now - ts > meme.take_ttl_secs.max(0) {
            continue; // stale verdict — cooldown will re-judge if still live
        }
        if uni.processed.get(&mint).copied().unwrap_or(0) >= ts {
            continue;
        }
        let live = uni.entries.iter().filter(|e| e.kind == "meme").count();
        if live >= meme.max_open {
            if events.is_empty() {
                events.push(format!(
                    "exec_skip meme slots full ({live}/{}) — take held for later",
                    meme.max_open
                ));
            }
            break; // newest-first: older takes are even less fresh
        }
        let size_mult = v
            .get("assessment")
            .and_then(|a| a.get("size_mult"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let pool = v.get("pool").and_then(|p| p.as_str()).unwrap_or("").to_string();
        let network = v
            .get("network")
            .and_then(|n| n.as_str())
            .unwrap_or("solana")
            .to_string();
        let id = format!("meme-{}", short(&mint));
        uni.entries.push(PaperCfg {
            id,
            pair: mint.clone(),
            producer: "mom20".into(),
            gate: String::new(),
            horizon: meme.horizon,
            k: 0.0,
            position_frac: meme.position_frac,
            stop_distance_frac: meme.stop_distance_frac,
            tp: meme.tp,
            trail_activate: meme.trail_activate,
            trail_pct: meme.trail_pct,
            signal_flip_exit: false, // event entries weren't signal-entered:
                                     // flipping on mom20 sign = instant churn
                                     // (proved live 2026-12-01: enter → 29s
                                     // → exit). Price structure + LLM review
                                     // manage meme exits instead.
            max_hold_h: meme.max_hold_h,
            kind: "meme".into(),
            entry_mode: "event".into(),
            pending_entry: true,
            size_mult,
            network,
            pool,
            label: if sym == "?" { String::new() } else { sym.clone() },
        });
        uni.processed.insert(mint, ts);
        changed = true;
        events.push(format!(
            "exec_take {sym} queued (size ×{size_mult:.2}, gate decides on next bar)"
        ));
    }

    // keep the processed map from growing forever (mint → ts, newest 400)
    if uni.processed.len() > 500 {
        let mut v: Vec<(String, i64)> = uni.processed.iter().map(|(k, v)| (k.clone(), *v)).collect();
        v.sort_by_key(|(_, ts)| -ts);
        uni.processed = v.into_iter().take(400).collect();
        changed = true;
    }
    if changed {
        if let Err(e) = save_universe(data_dir, &uni) {
            events.push(format!("exec universe save failed: {e}"));
        }
    }
    events
}

/// Gecko hourly bars for every meme in the universe (pending + open) so
/// tick() always has a fresh price to judge entries/exits against. One call
/// per entry per heartbeat — bounded by `meme.max_open` (Gecko allows
/// ~30 req/min). Failures leave the previous bars standing (never a
/// stale-price FILL: a pending entry without bars is skipped by load_closes).
pub fn refresh_meme_bars(data_dir: &Path) -> Vec<String> {
    let mut events = vec![];
    let mut uni = load_universe(data_dir);
    let mut changed = false;

    // 1) resolve pools the scout didn't know (FOMO-board rows carry no pool)
    for e in uni.entries.iter_mut().filter(|e| e.kind == "meme" && e.pool.is_empty()) {
        match bars::gecko_pool_for(&e.network, &e.pair) {
            Ok(p) => {
                e.pool = p;
                changed = true;
            }
            Err(err) => events.push(format!("meme_pool {}: {err}", tag(e))),
        }
    }
    if changed {
        let _ = save_universe(data_dir, &uni);
    }

    // 2) refresh the forming hourly candle for each tracked meme
    for e in uni.entries.iter().filter(|e| e.kind == "meme") {
        if e.pool.is_empty() {
            continue;
        }
        if let Err(err) = bars::gecko_and_store(data_dir, &e.pair, &e.network, &e.pool) {
            events.push(format!("meme_bars {}: {err}", tag(e)));
        }
    }
    events
}

// ---------------------------------------------------------------- store

pub struct PaperStore {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct PaperPosition {
    pub cfg_id: String,
    pub pair: String,
    pub qty: f64,
    pub entry_px: f64,
    pub entry_bar_ms: i64,
    pub notional: f64,
}

impl PaperStore {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let path = data_dir.join("paper.db");
        fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS positions (
                 cfg_id TEXT PRIMARY KEY, pair TEXT NOT NULL, qty REAL NOT NULL,
                 entry_px REAL NOT NULL, entry_bar_ms INTEGER NOT NULL,
                 notional REAL NOT NULL
             );
             CREATE TABLE IF NOT EXISTS trades (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 cfg_id TEXT NOT NULL, pair TEXT NOT NULL,
                 qty REAL NOT NULL, entry_px REAL NOT NULL, exit_px REAL NOT NULL,
                 entry_bar_ms INTEGER NOT NULL, exit_bar_ms INTEGER NOT NULL,
                 gross REAL NOT NULL, costs REAL NOT NULL, net REAL NOT NULL,
                 equity_after REAL NOT NULL, opened_ts TEXT NOT NULL, closed_ts TEXT NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;
        // additive migration (harmless if the column already exists)
        let _ = conn.execute("ALTER TABLE trades ADD COLUMN reason TEXT", []);
        Ok(Self { conn })
    }

    fn meta_get(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| r.get(0))
            .ok()
    }

    fn meta_set(&self, key: &str, value: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO meta (key,value) VALUES (?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn last_bar(&self) -> Option<i64> {
        self.meta_get("last_bar_ms").and_then(|v| v.parse().ok())
    }

    /// PER-CONFIG cursor: mixed feeds (hourly majors + hourly memes whose
    /// candles arrive at different seconds) must not skip each other's bars
    /// — the old single global cursor did exactly that when bar timestamps
    /// were equal. Falls back to the legacy global key once so an upgrade
    /// never re-evaluates a bar already seen.
    pub fn last_bar_for(&self, cfg_id: &str) -> Option<i64> {
        self.meta_get(&format!("last_bar_ms:{cfg_id}"))
            .and_then(|v| v.parse().ok())
            .or_else(|| self.last_bar())
    }

    pub fn set_last_bar_for(&self, cfg_id: &str, ms: i64) -> Result<(), String> {
        self.meta_set(&format!("last_bar_ms:{cfg_id}"), &ms.to_string())
    }

    pub fn equity(&self, fallback: f64) -> f64 {
        self.meta_get("equity")
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback)
    }

    pub fn set_equity(&self, v: f64) -> Result<(), String> {
        self.meta_set("equity", &format!("{v:.8}"))
    }

    pub fn hwm(&self, fallback: f64) -> f64 {
        self.meta_get("hwm").and_then(|v| v.parse().ok()).unwrap_or(fallback)
    }

    pub fn set_hwm(&self, v: f64) -> Result<(), String> {
        self.meta_set("hwm", &format!("{v:.8}"))
    }

    pub fn position(&self, cfg_id: &str) -> Option<PaperPosition> {
        self.conn
            .query_row(
                "SELECT cfg_id, pair, qty, entry_px, entry_bar_ms, notional
                 FROM positions WHERE cfg_id=?1",
                params![cfg_id],
                |r| {
                    Ok(PaperPosition {
                        cfg_id: r.get(0)?,
                        pair: r.get(1)?,
                        qty: r.get(2)?,
                        entry_px: r.get(3)?,
                        entry_bar_ms: r.get(4)?,
                        notional: r.get(5)?,
                    })
                },
            )
            .ok()
    }

    pub fn open_position(&self, p: &PaperPosition) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO positions
                 (cfg_id, pair, qty, entry_px, entry_bar_ms, notional)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![p.cfg_id, p.pair, p.qty, p.entry_px, p.entry_bar_ms, p.notional],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn close_position(&self, cfg_id: &str) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM positions WHERE cfg_id=?1", params![cfg_id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_trade(
        &self,
        cfg_id: &str,
        pair: &str,
        qty: f64,
        entry_px: f64,
        exit_px: f64,
        entry_bar_ms: i64,
        exit_bar_ms: i64,
        gross: f64,
        costs: f64,
        net: f64,
        equity_after: f64,
        reason: &str,
    ) -> Result<i64, String> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "INSERT INTO trades
                 (cfg_id,pair,qty,entry_px,exit_px,entry_bar_ms,exit_bar_ms,
                  gross,costs,net,equity_after,opened_ts,closed_ts,reason)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    cfg_id, pair, qty, entry_px, exit_px, entry_bar_ms, exit_bar_ms,
                    gross, costs, net, equity_after,
                    fmt_ms(entry_bar_ms),
                    now,
                    reason
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn daily_net_pnl(&self) -> f64 {
        // NEW YORK day boundary (owner: "the time zone should be new
        // york") — closed_ts is RFC3339 UTC, so a lexicographic ≥ against
        // the NY-midnight instant is exact for the +00:00 format. One
        // truth: the daily card, the tab title and the daily breaker all
        // read this function.
        let start = ny_day_start().to_rfc3339();
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(net),0) FROM trades WHERE closed_ts >= ?1",
                params![start],
                |r| r.get(0),
            )
            .unwrap_or(0.0)
    }

    pub fn recent_trades(&self, limit: u32) -> Vec<serde_json::Value> {
        let mut stmt = match self.conn.prepare(
            "SELECT cfg_id,pair,net,gross,costs,entry_px,exit_px,opened_ts,closed_ts,equity_after,reason
             FROM trades ORDER BY id DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok(serde_json::json!({
                    "cfg_id": r.get::<_, String>(0)?,
                    "pair": r.get::<_, String>(1)?,
                    "net": r.get::<_, f64>(2)?,
                    "gross": r.get::<_, f64>(3)?,
                    "costs": r.get::<_, f64>(4)?,
                    "entry_px": r.get::<_, f64>(5)?,
                    "exit_px": r.get::<_, f64>(6)?,
                    "opened": r.get::<_, String>(7)?,
                    "closed": r.get::<_, String>(8)?,
                    "equity_after": r.get::<_, f64>(9)?,
                    "reason": r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                }))
            })
            .ok();
        rows.map(|it| it.flatten().collect()).unwrap_or_default()
    }

    /// Closed-trade aggregates for the dashboard trade report — computed
    /// over the WHOLE trades table (the table is served in full too, so
    /// win-rate and rows always agree — owner: "theres been36 trades but
    /// its only showing8").
    pub fn trade_stats(&self) -> serde_json::Value {
        let agg = self.conn.query_row(
            "SELECT COUNT(*),
                    SUM(CASE WHEN net > 0 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN net <= 0 THEN 1 ELSE 0 END),
                    AVG(CASE WHEN net > 0 THEN net END),
                    AVG(CASE WHEN net <= 0 THEN net END),
                    SUM(CASE WHEN net > 0 THEN net ELSE 0 END),
                    SUM(CASE WHEN net < 0 THEN net ELSE 0 END),
                    SUM(net), SUM(costs), MAX(net), MIN(net)
             FROM trades",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<f64>>(3)?,
                    r.get::<_, Option<f64>>(4)?,
                    r.get::<_, Option<f64>>(5)?,
                    r.get::<_, Option<f64>>(6)?,
                    r.get::<_, Option<f64>>(7)?,
                    r.get::<_, Option<f64>>(8)?,
                    r.get::<_, Option<f64>>(9)?,
                    r.get::<_, Option<f64>>(10)?,
                ))
            },
        );
        let (n, wins, losses, avg_win, avg_loss, gp, gn, net, costs, best, worst) =
            match agg {
                Ok(t) => t,
                Err(_) => return json!({"n": 0}),
            };
        // exit mix: reason carries "(…)" detail — tally the base verb
        let mut exits: serde_json::Map<String, Value> = serde_json::Map::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT reason FROM trades")
        {
            let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0));
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    let base = row
                        .unwrap_or_default()
                        .split_whitespace()
                        .next()
                        .unwrap_or("unknown")
                        .to_string();
                    if base.is_empty() {
                        continue;
                    }
                    let e = exits.entry(base).or_insert(Value::from(0));
                    *e = Value::from(e.as_u64().unwrap_or(0) + 1);
                }
            }
        }
        let gp = gp.unwrap_or(0.0);
        let gn = gn.unwrap_or(0.0);
        json!({
            "n": n,
            "wins": wins,
            "losses": losses,
            "win_rate": if n > 0 { wins as f64 / n as f64 * 100.0 } else { 0.0 },
            "avg_win": avg_win.unwrap_or(0.0),
            "avg_loss": avg_loss.unwrap_or(0.0),
            "expectancy": if n > 0 { net.unwrap_or(0.0) / n as f64 } else { 0.0 },
            "profit_factor": if gn.abs() > f64::EPSILON { gp / gn.abs() } else { 0.0 },
            "net": net.unwrap_or(0.0),
            "costs": costs.unwrap_or(0.0),
            "best": best.unwrap_or(0.0),
            "worst": worst.unwrap_or(0.0),
            "exits": serde_json::Value::Object(exits),
        })
    }

    pub fn open_positions(&self) -> Vec<serde_json::Value> {
        let mut stmt = match self
            .conn
            .prepare("SELECT cfg_id,pair,qty,entry_px,entry_bar_ms,notional FROM positions")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        let rows = stmt
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "cfg_id": r.get::<_, String>(0)?,
                    "pair": r.get::<_, String>(1)?,
                    "qty": r.get::<_, f64>(2)?,
                    "entry_px": r.get::<_, f64>(3)?,
                    "entry_bar": fmt_ms(r.get::<_, i64>(4)?),
                    "notional": r.get::<_, f64>(5)?,
                }))
            })
            .ok();
        rows.map(|it| it.flatten().collect()).unwrap_or_default()
    }
}

fn fmt_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|t| t.to_rfc3339())
        .unwrap_or_default()
}

/// Latest hourly close for a pair from bars.db (mark-to-market source).
fn latest_close(bars_db: &Path, pair: &str, tf_minutes: u32) -> Option<f64> {
    let conn = Connection::open_with_flags(
        bars_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    conn.query_row(
        "SELECT close FROM bars WHERE pair=?1 AND interval=?2 ORDER BY time DESC LIMIT 1",
        params![pair, tf_minutes as i64],
        |r| r.get(0),
    )
    .ok()
}

// ---------------------------------------------------------------- signals

/// Replicates research baselines on a close series (index = bar order).
pub fn mom20(closes: &[f64], i: usize) -> f64 {
    if i < 20 || closes[i - 20] == 0.0 {
        return 0.0;
    }
    closes[i] / closes[i - 20] - 1.0
}

/// Rolling std (ddof=1) of h-bar returns over `window` samples, ex-ante at i.
pub fn trailing_vol(closes: &[f64], i: usize, h: usize, window: usize) -> f64 {
    let mut vals = Vec::with_capacity(window);
    for j in (i + 1 - window.min(i + 1))..=i {
        if j >= h && closes[j - h] != 0.0 {
            vals.push(closes[j] / closes[j - h] - 1.0);
        }
    }
    if vals.len() < 8 {
        return f64::INFINITY; // warmup → threshold masks everything (conservative)
    }
    let n = vals.len() as f64;
    let mean = vals.iter().sum::<f64>() / n;
    let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    var.sqrt()
}

/// Raw producer forecast (no threshold, no gate) — used for entry AND the
/// signal-flip exit (the producer that got us in says leave).
pub fn raw_signal(closes: &[f64], i: usize, h: usize, producer: &str) -> f64 {
    match producer {
        "mom20" => mom20(closes, i),
        "ewma094" => ewma094(closes, i, h),
        _ => 0.0,
    }
}

/// Research parity: |signal| ≥ k × trailing vol (k=0 → no filter), producer
/// + regime gate dispatch, then long-only.
pub fn entry_signal(
    closes: &[f64],
    i: usize,
    h: usize,
    k: f64,
    producer: &str,
    gate: &str,
) -> f64 {
    let raw = raw_signal(closes, i, h, producer);
    if raw <= 0.0 {
        return 0.0;
    }
    if !passes_gate(closes, i, gate) {
        return 0.0;
    }
    if k > 0.0 {
        let vol = trailing_vol(closes, i, h, 24);
        if !(raw.abs() >= k * vol) {
            return 0.0;
        }
    }
    raw
}

/// RiskMetrics EWMA of per-bar returns (alpha = 0.06 ⇔ λ=0.94),
/// min 10 periods, scaled to the h-bar horizon — research parity with
/// baselines.ewma_forecast (pandas ewm adjust=True ≡ this recursion).
pub fn ewma094(closes: &[f64], i: usize, h: usize) -> f64 {
    let mut count = 0usize;
    let mut ewm = f64::NAN;
    for j in 1..=i {
        if closes[j - 1] == 0.0 {
            continue;
        }
        let r = closes[j] / closes[j - 1] - 1.0;
        ewm = if ewm.is_nan() { r } else { (1.0 - 0.06) * ewm + 0.06 * r };
        count += 1;
    }
    if count < 10 {
        return 0.0;
    }
    ewm * h as f64
}

/// Regime gate: "none" (passthrough) or close > SMA(window).
pub fn passes_gate(closes: &[f64], i: usize, gate: &str) -> bool {
    let w = match gate {
        "none" | "" => return true,
        "sma200" => 200,
        _ => return true, // unknown gate → passthrough (documented)
    };
    if i + 1 < w {
        return false; // warmup → conservative no-trade
    }
    let mean = closes[i + 1 - w..=i].iter().sum::<f64>() / w as f64;
    closes[i] > mean
}

// ---------------------------------------------------------------- exits

struct Exit {
    px: f64,
    reason: String,
}

/// Deterministic dynamic-exit policy, evaluated every new bar:
/// stop → take-profit → trailing → signal-flip → max-hold backstop.
/// Returns RAW market prices; the close block charges round-trip costs
/// exactly once (research parity with backtest.simulate).
fn check_exit(
    bars: &[(i64, f64)],
    i: usize,
    pos: &PaperPosition,
    cfg: &PaperCfg,
    newest_ms: i64,
    raw: f64,
) -> Option<Exit> {
    let now_close = bars[i].1;
    let entry = pos.entry_px;

    // stop: close at/below → exit AT the close (gap = worse than the stop
    // price, which is the honest fill)
    if now_close <= entry * (1.0 - cfg.stop_distance_frac) {
        return Some(Exit {
            px: now_close,
            reason: format!("sl {:+.1}%", (now_close / entry - 1.0) * 100.0),
        });
    }
    // take-profit: close at/above → exit AT the tp line (limit fill)
    if now_close >= entry * (1.0 + cfg.tp) {
        return Some(Exit {
            px: entry * (1.0 + cfg.tp),
            reason: format!("tp {:+.0}%", cfg.tp * 100.0),
        });
    }
    // trailing stop off the peak close since entry (armed after trail_activate)
    if let Some(eidx) = bars.iter().position(|(t, _)| *t == pos.entry_bar_ms) {
        let peak = bars[eidx..=i]
            .iter()
            .map(|(_, c)| *c)
            .fold(f64::MIN, f64::max);
        let gain = (peak - entry) / entry;
        if gain >= cfg.trail_activate && now_close <= peak * (1.0 - cfg.trail_pct) {
            return Some(Exit {
                px: now_close,
                reason: format!(
                    "trail peak {:+.1}% -> {:+.1}%",
                    gain * 100.0,
                    (now_close / entry - 1.0) * 100.0
                ),
            });
        }
    }
    // signal flip: the producer that entered says the thesis is gone.
    // EVENT entries (scout takes) never signal-entered — a momentum flip
    // would churn them instantly (live proof 2026-12-01: enter → 29s →
    // exit), so the guard is code-level: no stored flag can re-enable it.
    if cfg.signal_flip_exit && cfg.entry_mode != "event" && raw <= 0.0 {
        return Some(Exit {
            px: now_close,
            reason: format!("signal_flip ({raw:+.5})"),
        });
    }
    // max-hold: disaster backstop (the old fixed hold, demoted to backstop)
    if newest_ms - pos.entry_bar_ms >= cfg.max_hold_h * 3_600_000 {
        return Some(Exit {
            px: now_close,
            reason: format!("max_hold {}h", cfg.max_hold_h),
        });
    }
    None
}

const EXIT_SYSTEM: &str = "You are the exit reviewer for ONE open paper position in a \
trading harness. Each bar you receive the position context. Decide: EXIT now (de-risk) or HOLD. \
Exit only on a concrete thesis break visible in the data (momentum reversed, sustained adverse \
drift toward the stop, regime deterioration). Prefer HOLD when uncertain — a premature exit \
costs as much as a late one. You can never open or modify positions. \
Respond with JSON only: {\"action\": \"hold\" or \"exit\", \"reason\": \"under 10 words\"}.";

/// Best-effort peak gain since entry (review context only).
fn peak_gain_pct(bars: &[(i64, f64)], pos: &PaperPosition, i: usize) -> f64 {
    match bars.iter().position(|(t, _)| *t == pos.entry_bar_ms) {
        Some(eidx) => {
            let peak = bars[eidx..=i]
                .iter()
                .map(|(_, c)| *c)
                .fold(f64::MIN, f64::max);
            (peak - pos.entry_px) / pos.entry_px * 100.0
        }
        None => 0.0,
    }
}

fn parse_exit_verdict(text: &str) -> Option<String> {
    let t = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```");
    let start = t.find('{')?;
    let end = t.rfind('}')?;
    let v: serde_json::Value = serde_json::from_str(&t[start..=end]).ok()?;
    if v.get("action").and_then(|a| a.as_str()) == Some("exit") {
        let reason = v
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("llm review")
            .chars()
            .take(60)
            .collect::<String>();
        Some(format!("llm_exit: {reason}"))
    } else {
        None
    }
}

/// LLM review gate — may only EXIT (de-risk). Any failure (network, parse,
/// garbage output) = HOLD: fail toward holding, never toward acting.
#[allow(clippy::too_many_arguments)]
fn llm_exit_review(
    pos: &PaperPosition,
    cfg: &PaperCfg,
    bars: &[(i64, f64)],
    i: usize,
    raw: f64,
    age_h: i64,
) -> Option<Exit> {
    let now_close = bars[i].1;
    let unreal = (now_close / pos.entry_px - 1.0) * 100.0;
    let ctx = format!(
        "position {} on {}\nentry {:.4} · now {:.4} · unrealized {:+.2}% · age {}h (backstop {}h)\npeak gain since entry {:+.2}% · stop -{:.1}% · tp +{:.0}%\nproducer signal now: {:+.5} (positive = thesis intact)",
        cfg.id, cfg.pair, pos.entry_px, now_close, unreal, age_h, cfg.max_hold_h,
        peak_gain_pct(bars, pos, i), cfg.stop_distance_frac * 100.0, cfg.tp * 100.0, raw
    );
    let reply = crate::chat::simple_completion(EXIT_SYSTEM, &ctx).ok()?;
    let reason = parse_exit_verdict(&reply)?;
    Some(Exit { px: now_close, reason })
}

// ---------------------------------------------------------------- tick

pub struct TickOutcome {
    pub events: Vec<String>,
    /// Human-readable fill/close messages for Signal (kind "trade",
    /// quiet-hours + cooldown respected — only kill/halt bypass).
    pub alerts: Vec<String>,
}

fn load_closes(bars_db: &Path, pair: &str, tf_minutes: u32) -> Result<Vec<(i64, f64)>, String> {
    let conn = Connection::open_with_flags(
        bars_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT time, close FROM bars WHERE pair=?1 AND interval=?2 ORDER BY time ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![pair, tf_minutes as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows.flatten() {
        // bars.db stores Kraken unix SECONDS — normalize to millis here so
        // every downstream timestamp (horizon offsets, formatting) is true ms
        out.push((row.0 * 1000, row.1));
    }
    if out.is_empty() {
        return Err(format!("no {tf_minutes}m bars for {pair} in bars.db"));
    }
    Ok(out)
}

fn fmt_px(px: f64) -> String {
    // memecoin prices are sub-penny: 2 decimals would print "@ 0.00"
    if px.abs() > 0.0 && px.abs() < 0.01 {
        format!("{px:.8}")
    } else {
        format!("{px:.2}")
    }
}

/// One evaluation pass. `force` evaluates at the newest bar even if already
/// seen (used by the `paper-tick` CLI for smoke tests).
pub fn tick(
    data_dir: &Path,
    cfg_file: &PaperFile,
    risk_cfg: &RiskConfig,
    real_paused: bool,
    force: bool,
) -> Result<TickOutcome, String> {
    let mut events = vec![];
    let mut alerts = vec![];
    if !cfg_file.enabled || cfg_file.configs.is_empty() {
        return Ok(TickOutcome { events, alerts: Vec::new() });
    }
    let store = PaperStore::open(data_dir)?;
    let kill = KillSwitch::new(data_dir);
    let cost_rt = (cfg_file.fee_bps + cfg_file.slippage_bps) * 2.0 / 10_000.0;

    for cfg in &cfg_file.configs {
        // event lane (memes) trades Gecko HOURLY bars by design; majors
        // follow the configured trade tf (phase1 =60, trial picks later)
        let tf = if cfg.entry_mode == "event" { 60 } else { cfg_file.tf_minutes };
        let hb = horizon_bars(cfg.horizon, tf);
        let bars = match load_closes(&data_dir.join("bars.db"), &cfg.pair, tf) {
            Ok(b) => b,
            Err(e) => {
                events.push(format!("{}: SKIP ({e})", tag(cfg)));
                continue;
            }
        };
        let (newest_ms, _) = *bars.last().unwrap();
        if !force {
            if let Some(last) = store.last_bar_for(&cfg.id) {
                if last >= newest_ms {
                    continue; // no new bar → nothing to evaluate
                }
            }
        }
        store.set_last_bar_for(&cfg.id, newest_ms)?;
        let closes: Vec<f64> = bars.iter().map(|(_, c)| *c).collect();
        let i = closes.len() - 1;
        let now_close = closes[i];

        // ---- exits: dynamic policy (stop → tp → trail → flip → backstop),
        //      then LLM review (may only exit). Costs charged ONCE below.
        if let Some(pos) = store.position(&cfg.id) {
            let raw = raw_signal(&closes, i, hb, &cfg.producer);
            let mut exit = check_exit(&bars, i, &pos, cfg, newest_ms, raw);
            if exit.is_none() && cfg_file.llm_review {
                let age_h = (newest_ms - pos.entry_bar_ms) / 3_600_000;
                exit = llm_exit_review(&pos, cfg, &bars, i, raw, age_h);
            }
            if let Some(ex) = exit {
                // single explicit cost charge — exact parity with the
                // research backtest (entry/exit prices are RAW market)
                let gross = (ex.px - pos.entry_px) * pos.qty;
                let costs = pos.entry_px * pos.qty * cost_rt;
                let net = gross - costs;
                let mut equity = store.equity(cfg_file.equity_usd) + net;
                if equity < 0.0 {
                    equity = 0.0;
                }
                store.set_equity(equity)?;
                let hwm = store.hwm(cfg_file.equity_usd).max(equity);
                store.set_hwm(hwm)?;
                store.close_position(&cfg.id)?;
                store.record_trade(
                    &cfg.id, &cfg.pair, pos.qty, pos.entry_px, ex.px,
                    pos.entry_bar_ms, newest_ms, gross, costs, net, equity,
                    &ex.reason,
                )?;
                events.push(format!(
                    "paper_close {}: {} qty={:.6} net={:.4} equity={:.2}",
                    tag(cfg), ex.reason, pos.qty, net, equity
                ));
                alerts.push(format!(
                    "CLOSE {}: {} net {:+.2}$ → equity {:.2}",
                    tag(cfg), ex.reason, net, equity
                ));
                if cfg.kind == "meme" {
                    // out of the universe — a re-entry needs a FRESH take
                    universe_remove(data_dir, &cfg.id);
                    events.push(format!("exec_drop {} (closed)", tag(cfg)));
                }
                continue; // one action per cfg per bar
            }
        }

        // ---- entries: producer signal, OR a queued scout TAKE (event mode
        //      waits on pending_entry; BOTH paths hit the same risk gate)
        if store.position(&cfg.id).is_some() {
            continue;
        }
        let sig = if cfg.entry_mode == "event" {
            if !cfg.pending_entry {
                continue;
            }
            1.0 // the take IS the signal; the gate below is the judge
        } else {
            entry_signal(&closes, i, hb, cfg.k, &cfg.producer, &cfg.gate)
        };
        if sig <= 0.0 {
            continue;
        }

        let equity = store.equity(cfg_file.equity_usd);
        let paper_state = RiskState {
            day: Utc::now()
                .with_timezone(&chrono_tz::America::New_York)
                .date_naive(),
            daily_pnl: store.daily_net_pnl(),
            hwm_equity: store.hwm(cfg_file.equity_usd),
            stake_funded: cfg_file.equity_usd,
            paused: real_paused,
            updated_at: Utc::now(),
        };
        let acct = AccountState {
            equity,
            cash: equity,
            open_positions: vec![],
            stake_funded: cfg_file.equity_usd,
            updated_at: Utc::now(),
        };
        let intent = OrderIntent {
            id: format!("paper-{}-{}", cfg.id, newest_ms),
            pair: cfg.pair.clone(),
            side: Side::Buy,
            notional: cfg.position_frac * equity * cfg.size_mult.clamp(0.0, 1.0),
            stop_distance_frac: cfg.stop_distance_frac,
            reason: format!("paper {} sig={:.5} k={}", cfg.producer, sig, cfg.k),
            correlation_id: format!("paper:{}", cfg.id),
            ts: Utc::now(),
        };
        let gate = RiskGate::new(risk_cfg, &kill);
        match gate.evaluate(&intent, &paper_state, &acct) {
            athena_risk::RiskVerdict::Veto { reason } => {
                events.push(format!("paper_veto {}: {reason}", tag(cfg)));
                if cfg.entry_mode == "event" {
                    universe_remove(data_dir, &cfg.id);
                    events.push(format!("exec_drop {} (gate veto)", tag(cfg)));
                }
                continue;
            }
            athena_risk::RiskVerdict::Reduce(n) if n < risk_cfg.min_order_notional => {
                events.push(format!(
                    "paper_veto {}: reduced to {n:.2} < min",
                    tag(cfg)
                ));
                if cfg.entry_mode == "event" {
                    universe_remove(data_dir, &cfg.id);
                    events.push(format!("exec_drop {} (below min notional)", tag(cfg)));
                }
                continue;
            }
            _ => {}
        }
        let notional = match gate.evaluate(&intent, &paper_state, &acct) {
            athena_risk::RiskVerdict::Reduce(n) => n,
            _ => intent.notional,
        };
        // RAW market price — round-trip costs are charged once, at close
        // (exact parity with the research backtest.simulate)
        let entry_px = now_close;
        let qty = notional / entry_px;
        store.open_position(&PaperPosition {
            cfg_id: cfg.id.clone(),
            pair: cfg.pair.clone(),
            qty,
            entry_px,
            entry_bar_ms: newest_ms,
            notional,
        })?;
        if cfg.entry_mode == "event" {
            universe_entered(data_dir, &cfg.id);
        }
        events.push(format!(
            "paper_open {}: qty={:.6} @ {} notional={:.2} sig={:.5}",
            tag(cfg), qty, fmt_px(entry_px), notional, sig
        ));
        alerts.push(format!(
            "OPEN {}: qty {:.4} @ {} (${:.0})",
            tag(cfg), qty, fmt_px(entry_px), notional
        ));
    }
    Ok(TickOutcome { events, alerts })
}

pub fn status_payload(data_dir: &Path, cfg_file: &PaperFile) -> serde_json::Value {
    let store = PaperStore::open(data_dir);
    match store {
        Err(e) => serde_json::json!({"enabled": cfg_file.enabled, "error": e}),
        Ok(s) => {
            let equity = s.equity(cfg_file.equity_usd);
            let hwm = s.hwm(cfg_file.equity_usd);
            // mark-to-market: open positions valued at the newest live close
            let mut unrealized = 0.0;
            let mut open_detail: Vec<serde_json::Value> = Vec::new();
            // mint/pair → human label, for the UI (chart tabs, position rows)
            let labels: std::collections::HashMap<&str, &str> = cfg_file
                .configs
                .iter()
                .filter(|c| !c.label.is_empty())
                .map(|c| (c.pair.as_str(), c.label.as_str()))
                .collect();
            // per-position timeframe: memes = Gecko hourly (event lane),
            // majors = the configured trade tf (phase1 =60)
            let tf_of = |cfg_id: &str| -> u32 {
                cfg_file
                    .configs
                    .iter()
                    .find(|c| c.id == cfg_id)
                    .map(|c| if c.entry_mode == "event" { 60 } else { cfg_file.tf_minutes })
                    .unwrap_or(60)
            };
            for o in s.open_positions() {
                let pair = o["pair"].as_str().unwrap_or("");
                let qty = o["qty"].as_f64().unwrap_or(0.0);
                let entry = o["entry_px"].as_f64().unwrap_or(0.0);
                let mut row = o.clone();
                row["label"] = json!(labels.get(pair).copied().unwrap_or(""));
                let tf = o["cfg_id"].as_str().map(tf_of).unwrap_or(60);
                if let Some(cur) = latest_close(&data_dir.join("bars.db"), pair, tf) {
                    let u = (cur - entry) * qty;
                    unrealized += u;
                    row["now_px"] = json!(cur);
                    row["unreal"] = json!(round2(u));
                    row["unreal_pct"] = json!(if entry > 0.0 {
                        round2((cur - entry) / entry * 100.0)
                    } else {
                        0.0
                    });
                }
                open_detail.push(row);
            }
            // today's account change (NEW YORK day): snapshot the marked
            // equity on the first status call of each NY day — the tab
            // title shows won/lost today (owner request), open moves
            // included; same boundary as daily_net_pnl
            let today = Utc::now()
                .with_timezone(&chrono_tz::America::New_York)
                .date_naive()
                .to_string();
            let marked = equity + unrealized;
            if s.meta_get("day_key").as_deref() != Some(today.as_str()) {
                let _ = s.meta_set("day_key", &today);
                let _ = s.meta_set("day_anchor", &format!("{marked:.8}"));
            }
            let day_change = s
                .meta_get("day_anchor")
                .and_then(|v| v.parse::<f64>().ok())
                .map(|a| marked - a)
                .unwrap_or(0.0);
            serde_json::json!({
                "enabled": cfg_file.enabled,
                "equity": equity,
                "equity_marked": round2(equity + unrealized),
                "unrealized": round2(unrealized),
                "equity_start": cfg_file.equity_usd,
                "hwm": hwm,
                "daily_pnl": s.daily_net_pnl(),
                "configs": cfg_file.configs.iter().map(|c| serde_json::json!({
                    "id": c.id, "pair": c.pair, "producer": c.producer,
                    "horizon": c.horizon, "k": c.k, "gate": c.gate,
                    "label": c.label, "kind": c.kind, "network": c.network
                })).collect::<Vec<_>>(),
                "open": open_detail,
                // the WHOLE closed history — the table renders every row
                // (the old LIMIT8 hid trades the stats were counting)
                "recent_trades": s.recent_trades(u32::MAX),
                "trade_stats": s.trade_stats(),
                "day_change": round2(day_change),
                // newest bar across ALL configs (per-cfg cursors — the old
                // single global cursor is legacy and no longer advances)
                "trade_interval_minutes": cfg_file.tf_minutes,
                "last_bar": cfg_file
                    .configs
                    .iter()
                    .filter_map(|c| s.last_bar_for(&c.id))
                    .max()
                    .map(fmt_ms),
            })
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Midnight today in America/New_York as a UTC instant — THE daily
/// boundary: the daily card, the tab title, the day anchor and the
/// daily breaker all derive from it (owner: "the time zone should be
/// new york").
fn ny_day_start() -> chrono::DateTime<Utc> {
    use chrono_tz::America::New_York;
    let today_ny = Utc::now().with_timezone(&New_York).date_naive();
    New_York
        .from_local_datetime(&today_ny.and_hms_opt(0, 0, 0).unwrap())
        .single()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now()) // DST edge: never panics
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ny_day_start_is_new_york_midnight() {
        let s = ny_day_start();
        let in_ny = s.with_timezone(&chrono_tz::America::New_York);
        assert_eq!(in_ny.time(), chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap());
        assert!(s <= Utc::now());
    }

    fn uptrend(n: usize) -> Vec<f64> {
        (0..n).map(|i| 100.0 * 1.002f64.powi(i as i32)).collect()
    }

    #[test]
    fn mom20_sign_and_warmup() {
        let c = uptrend(100);
        assert!(mom20(&c, 99) > 0.0);
        assert_eq!(mom20(&c, 5), 0.0); // warmup → 0
        let down: Vec<f64> = (0..100).map(|i| 100.0 * 0.998f64.powi(i as i32)).collect();
        assert!(mom20(&down, 99) < 0.0);
    }

    #[test]
    fn vol_threshold_filters_weak_signals() {
        let c = uptrend(400);
        assert!(entry_signal(&c, 399, 48, 0.0, "mom20", "none") > 0.0); // no filter → passes

        // Regime segments → real variance in h-bar returns (a constant-growth
        // series has ~zero vol, which would make any-k tests vacuous).
        let mut z = vec![100.0f64];
        for i in 0..400 {
            let r = match i {
                0..=149 => 0.015,
                150..=249 => -0.02,
                250..=349 => 0.015,
                _ => 0.012,
            };
            z.push(z.last().unwrap() * (1.0 + r));
        }
        let s = mom20(&z, 399);
        let vol = trailing_vol(&z, 399, 48, 24);
        assert!(s > 0.0, "recent momentum must be positive, got {s}");
        assert!(vol.is_finite() && vol > 0.0, "vol must be real, got {vol}");
        assert!(entry_signal(&z, 399, 48, 0.0, "mom20", "none") > 0.0);
        // k twice the signal/vol ratio → |s| < k*vol → must be masked (exact)
        assert_eq!(entry_signal(&z, 399, 48, (s / vol) * 2.0, "mom20", "none"), 0.0);

        let flat = vec![100.0; 400];
        assert_eq!(entry_signal(&flat, 399, 48, 0.0, "mom20", "none"), 0.0); // no momentum → no entry
    }

    #[test]
    fn warmup_vol_is_infinite_conservative() {
        // i small → vol can't be computed → INFINITY → any k>0 masks
        let c = uptrend(60);
        let v = trailing_vol(&c, 50, 48, 24); // only h-rets from j>=48 → 3 vals < 8
        assert!(v.is_infinite());
        assert_eq!(entry_signal(&c, 50, 48, 0.5, "mom20", "none"), 0.0);
    }

    #[test]
    fn entry_signal_respects_producer_and_gate() {
        let c = uptrend(400);
        // default producer (mom20) passes on an uptrend with no gate
        assert!(entry_signal(&c, 399, 48, 0.0, "mom20", "none") > 0.0);
        // unknown producer never trades
        assert_eq!(entry_signal(&c, 399, 48, 0.0, "nope", "none"), 0.0);
        // warmup: too few bars for sma200 → gate blocks
        let short: Vec<f64> = uptrend(150);
        assert_eq!(entry_signal(&short, 149, 48, 0.0, "mom20", "sma200"), 0.0);
        // sma200 passes when price is above the average (uptrend, late bars)
        assert!(entry_signal(&c, 399, 48, 0.0, "mom20", "sma200") > 0.0);
        // ewma094 producer positive on an uptrend
        assert!(entry_signal(&c, 399, 48, 0.0, "ewma094", "none") > 0.0);
        // flat series → no momentum anywhere
        let flat = vec![100.0; 400];
        assert_eq!(entry_signal(&flat, 399, 48, 0.0, "mom20", "none"), 0.0);
        assert_eq!(entry_signal(&flat, 399, 48, 0.0, "ewma094", "none"), 0.0);
    }

    #[test]
    fn position_roundtrip_updates_equity() {
        let dir = std::env::temp_dir().join(format!("athena-paper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = PaperStore::open(&dir).unwrap();
        let eq0 = store.equity(1000.0);
        assert!((eq0 - 1000.0).abs() < 1e-9);

        store
            .open_position(&PaperPosition {
                cfg_id: "t".into(),
                pair: "ETH/USD".into(),
                qty: 0.5,
                entry_px: 100.0,
                entry_bar_ms: 0,
                notional: 50.0,
            })
            .unwrap();
        let p = store.position("t").unwrap();
        assert!((p.qty - 0.5).abs() < 1e-12);

        store.set_equity(1010.0).unwrap();
        store
            .record_trade(
                "t", "ETH/USD", 0.5, 100.0, 120.0, 0, 172_800_000,
                10.0, 0.4, 9.6, 1010.0, "tp test",
            )
            .unwrap();
        store.close_position("t").unwrap();
        assert!(store.position("t").is_none());
        assert!((store.equity(0.0) - 1010.0).abs() < 1e-6);
        assert_eq!(store.recent_trades(5).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn tcfg() -> PaperCfg {
        PaperCfg {
            id: "t".into(),
            pair: "ETH/USD".into(),
            producer: "mom20".into(),
            gate: "none".into(),
            horizon: 48,
            k: 1.0,
            position_frac: 0.25,
            stop_distance_frac: 0.05,
            tp: 0.08,
            trail_activate: 0.04,
            trail_pct: 0.10,
            signal_flip_exit: true,
            max_hold_h: 168,
            kind: "major".into(),
            entry_mode: "signal".into(),
            pending_entry: false,
            size_mult: 1.0,
            network: "solana".into(),
            pool: String::new(),
            label: String::new(),
        }
    }

    fn tpos(entry_bar: i64) -> PaperPosition {
        PaperPosition {
            cfg_id: "t".into(),
            pair: "ETH/USD".into(),
            qty: 1.0,
            entry_px: 90.0,
            entry_bar_ms: entry_bar,
            notional: 90.0,
        }
    }

    #[test]
    fn exit_policy_paths() {
        let cfg = tcfg();
        let h = 3_600_000i64;

        // stop: close at/below -5% → exit AT the close (gap-honest)
        let bars = vec![(0, 90.0), (h, 85.0)];
        let ex = check_exit(&bars, 1, &tpos(0), &cfg, h, 0.5).unwrap();
        assert!(ex.reason.starts_with("sl"), "{}", ex.reason);
        assert!((ex.px - 85.0).abs() < 1e-9);

        // take-profit: close ≥ +8% → exit AT the tp line (raw price)
        let bars = vec![(0, 90.0), (h, 98.0)];
        let ex = check_exit(&bars, 1, &tpos(0), &cfg, h, 0.5).unwrap();
        assert!(ex.reason.starts_with("tp"), "{}", ex.reason);
        assert!((ex.px - 90.0 * 1.08).abs() < 1e-9);

        // trail: peak gain ≥4% armed, close ≤ peak×0.9 → trail exit
        // (90 → 96 = +6.7% armed; 86 ≤ 96×0.9=86.4; stop at 85.5 not hit)
        let bars = vec![(0, 90.0), (h, 96.0), (2 * h, 86.0)];
        let ex = check_exit(&bars, 2, &tpos(0), &cfg, 2 * h, 0.5).unwrap();
        assert!(ex.reason.starts_with("trail"), "{}", ex.reason);

        // signal flip: momentum turned negative, no stop/trail hit
        // c_j = 90+0.1j for j<20, then -1.1/step → mom20(24) < 0,
        // close 86.4 > stop 85.5, peak gain 2.1% < trail activation
        let mut closes: Vec<(i64, f64)> = Vec::new();
        for j in 0..25 {
            let c = if j < 20 {
                90.0 + 0.1 * j as f64
            } else {
                91.9 - 1.1 * (j - 19) as f64
            };
            closes.push((j as i64 * h, c));
        }
        let ex = check_exit(&closes, 24, &tpos(0), &cfg, 24 * h, -0.04).unwrap();
        assert!(ex.reason.starts_with("signal_flip"), "{}", ex.reason);

        // max-hold backstop with flip disabled (deterministic isolation)
        let mut cfg2 = tcfg();
        cfg2.signal_flip_exit = false;
        cfg2.max_hold_h = 1;
        let bars = vec![(0, 90.0), (h, 90.1), (2 * h, 90.2)];
        let ex = check_exit(&bars, 2, &tpos(0), &cfg2, 2 * h, 0.1).unwrap();
        assert!(ex.reason.starts_with("max_hold"), "{}", ex.reason);

        // hold: nothing triggered (cfg: flip on but raw positive, 168h backstop)
        let bars = vec![(0, 90.0), (h, 90.1)];
        assert!(check_exit(&bars, 1, &tpos(0), &cfg, h, 0.1).is_none());

        // EVENT entries never signal-flip, even with the flag stored true
        // (persisted universe entries from before the guard must stay safe)
        let mut ev = tcfg();
        ev.entry_mode = "event".into();
        ev.signal_flip_exit = true;
        assert!(
            check_exit(&bars, 1, &tpos(0), &ev, h, -0.5).is_none(),
            "event entry must not churn on a negative momentum reading"
        );
    }

    #[test]
    fn exit_verdict_parsing() {
        let ok = parse_exit_verdict("{\"action\":\"exit\",\"reason\":\"momentum died\"}");
        assert!(ok.is_some() && ok.unwrap().contains("llm_exit"));
        assert!(parse_exit_verdict("{\"action\":\"hold\",\"reason\":\"fine\"}").is_none());
        assert!(parse_exit_verdict("total garbage no json").is_none());
        assert!(parse_exit_verdict("```json\n{\"action\":\"exit\",\"reason\":\"x\"}\n```").is_some());
    }

    // ------------------------------------------------------ execution bridge

    #[test]
    fn trade_stats_aggregates_whole_history() {
        let dir = std::env::temp_dir().join(format!(
            "athena-stats-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = PaperStore::open(&dir).unwrap();
        assert_eq!(store.trade_stats()["n"], 0, "empty table → zeroed stats");

        store
            .record_trade("a", "ETH/USD", 1.0, 100.0, 110.0, 0, 1000,
                          10.0, 0.5, 9.5, 1009.5, "tp +8%")
            .unwrap();
        store
            .record_trade("b", "BTC/USD", 1.0, 100.0, 90.0, 0, 1000,
                          -10.0, 0.5, -10.5, 999.0, "signal_flip (-0.01)")
            .unwrap();
        store
            .record_trade("c", "ETH/USD", 1.0, 100.0, 115.0, 0, 1000,
                          15.0, 0.5, 14.5, 1013.5, "tp +8%")
            .unwrap();

        let s = store.trade_stats();
        assert_eq!(s["n"], 3);
        assert_eq!(s["wins"], 2);
        assert_eq!(s["losses"], 1);
        assert!((s["win_rate"].as_f64().unwrap() - 66.6666).abs() < 0.01);
        assert!((s["net"].as_f64().unwrap() - 13.5).abs() < 1e-9);
        assert!((s["expectancy"].as_f64().unwrap() - 4.5).abs() < 1e-9);
        // profit factor = gross wins / |gross losses| = 24 / 10.5
        assert!((s["profit_factor"].as_f64().unwrap() - 24.0 / 10.5).abs() < 1e-9);
        assert!((s["costs"].as_f64().unwrap() - 1.5).abs() < 1e-9);
        assert_eq!(s["exits"]["tp"], 2, "base verb tally, detail stripped");
        assert_eq!(s["exits"]["signal_flip"], 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn universe_roundtrip_and_lifecycle() {
        let dir = std::env::temp_dir().join(format!(
            "athena-uni-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut uni = load_universe(&dir);
        assert!(uni.entries.is_empty());
        uni.entries.push(tcfg());
        uni.processed.insert("mintA".into(), 1000);
        save_universe(&dir, &uni).unwrap();

        let back = load_universe(&dir);
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.processed.get("mintA"), Some(&1000));

        universe_entered(&dir, "t");
        assert!(!load_universe(&dir).entries[0].pending_entry);
        universe_remove(&dir, "t");
        assert!(load_universe(&dir).entries.is_empty());
        assert_eq!(load_universe(&dir).processed.get("mintA"), Some(&1000));
        let _ = fs::remove_dir_all(&dir);
    }

    fn take_line(mint: &str, sym: &str, ts: i64, size: f64) -> String {
        serde_json::json!({
            "status": "assessed_take", "mint": mint, "symbol": sym,
            "network": "solana", "pool": "POOL123",
            "ts_unix": ts, "assessment": {"verdict": "take",
            "conviction": 80, "size_mult": size, "reasons": ["x"]}
        })
        .to_string()
    }

    #[test]
    fn process_takes_idempotent_fresh_and_slot_capped() {
        let dir = std::env::temp_dir().join(format!(
            "athena-takes-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("copy")).unwrap();
        let now = Utc::now().timestamp();
        let mut lines = vec![
            take_line("MINT_ONE_AAAAA", "ONE", now, 0.8),
            take_line("MINT_STALE_BBBB", "STALE", now - 9999, 0.9), // > ttl 1800
            take_line("MINT_WATCH_CCCC", "WATCH", now, 0.5),        // status below
        ];
        lines[2] = lines[2].replace("assessed_take", "assessed_watch");
        fs::write(dir.join("copy/candidates.jsonl"), lines.join("\n") + "\n").unwrap();

        let pf: PaperFile =
            serde_yaml::from_str("enabled: true\nmeme:\n  max_open: 1\n  take_ttl_secs: 1800\n")
                .unwrap();

        let ev1 = process_takes(&dir, &pf);
        assert_eq!(ev1.len(), 1, "{ev1:?}");
        assert!(ev1[0].contains("ONE") && ev1[0].contains("×0.80"), "{:?}", ev1[0]);
        let uni = load_universe(&dir);
        assert_eq!(uni.entries.len(), 1);
        assert_eq!(uni.entries[0].kind, "meme");
        assert_eq!(uni.entries[0].entry_mode, "event");
        assert!(uni.entries[0].pending_entry);
        assert_eq!(uni.entries[0].pair, "MINT_ONE_AAAAA");
        assert_eq!(uni.entries[0].pool, "POOL123");
        assert_eq!(uni.entries[0].label, "ONE"); // UI shows the name
        assert!(!uni.processed.contains_key("MINT_STALE_BBBB"), "stale never acts");
        assert!(!uni.processed.contains_key("MINT_WATCH_CCCC"), "non-take never acts");

        // idempotent: same verdict again → nothing
        let ev2 = process_takes(&dir, &pf);
        assert!(ev2.is_empty(), "{ev2:?}");
        assert_eq!(load_universe(&dir).entries.len(), 1);

        // slot cap: a second fresh take is HELD (not dropped, not entered)
        fs::write(
            dir.join("copy/candidates.jsonl"),
            take_line("MINT_TWO_DDDDDDDD", "TWO", now, 0.7) + "\n",
        )
        .unwrap();
        let ev3 = process_takes(&dir, &pf);
        assert!(ev3.len() == 1 && ev3[0].contains("slots full"), "{ev3:?}");
        assert_eq!(load_universe(&dir).entries.len(), 1, "held, not queued");

        // disabled paper → bridge never runs
        let off: PaperFile = serde_yaml::from_str("enabled: false\n").unwrap();
        assert!(process_takes(&dir, &off).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
