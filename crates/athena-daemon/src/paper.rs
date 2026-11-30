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
use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::path::Path;

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Deserialize)]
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
    #[serde(default = "d_stop")]
    pub stop_distance_frac: f64,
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
    #[serde(default)]
    pub configs: Vec<PaperCfg>,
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
                configs: vec![],
            })
    }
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

    pub fn set_last_bar(&self, ms: i64) -> Result<(), String> {
        self.meta_set("last_bar_ms", &ms.to_string())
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
    ) -> Result<i64, String> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "INSERT INTO trades
                 (cfg_id,pair,qty,entry_px,exit_px,entry_bar_ms,exit_bar_ms,
                  gross,costs,net,equity_after,opened_ts,closed_ts)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    cfg_id, pair, qty, entry_px, exit_px, entry_bar_ms, exit_bar_ms,
                    gross, costs, net, equity_after,
                    fmt_ms(entry_bar_ms),
                    now
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn daily_net_pnl(&self) -> f64 {
        let today = Utc::now().date_naive();
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(net),0) FROM trades WHERE date(closed_ts)=?1",
                params![today.to_string()],
                |r| r.get(0),
            )
            .unwrap_or(0.0)
    }

    pub fn recent_trades(&self, limit: u32) -> Vec<serde_json::Value> {
        let mut stmt = match self
            .conn
            .prepare("SELECT cfg_id,pair,net,gross,costs,entry_px,exit_px,opened_ts,closed_ts,equity_after FROM trades ORDER BY id DESC LIMIT ?1")
        {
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
                }))
            })
            .ok();
        rows.map(|it| it.flatten().collect()).unwrap_or_default()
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
fn latest_close(bars_db: &Path, pair: &str) -> Option<f64> {
    let conn = Connection::open_with_flags(
        bars_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    conn.query_row(
        "SELECT close FROM bars WHERE pair=?1 AND interval=60 ORDER BY time DESC LIMIT 1",
        params![pair],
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
    let raw = match producer {
        "mom20" => mom20(closes, i),
        "ewma094" => ewma094(closes, i, h),
        _ => return 0.0, // unknown producer → never trades
    };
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

// ---------------------------------------------------------------- tick

pub struct TickOutcome {
    pub evaluated: bool,
    pub events: Vec<String>,
}

fn load_closes(bars_db: &Path, pair: &str) -> Result<Vec<(i64, f64)>, String> {
    let conn = Connection::open_with_flags(
        bars_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT time, close FROM bars WHERE pair=?1 AND interval=60 ORDER BY time ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![pair], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows.flatten() {
        // bars.db stores Kraken unix SECONDS — normalize to millis here so
        // every downstream timestamp (horizon offsets, formatting) is true ms
        out.push((row.0 * 1000, row.1));
    }
    if out.is_empty() {
        return Err(format!("no hourly bars for {pair} in bars.db"));
    }
    Ok(out)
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
    if !cfg_file.enabled || cfg_file.configs.is_empty() {
        return Ok(TickOutcome { evaluated: false, events });
    }
    let store = PaperStore::open(data_dir)?;
    let kill = KillSwitch::new(data_dir);
    let cost_rt = (cfg_file.fee_bps + cfg_file.slippage_bps) * 2.0 / 10_000.0;

    for cfg in &cfg_file.configs {
        let bars = match load_closes(&data_dir.join("bars.db"), &cfg.pair) {
            Ok(b) => b,
            Err(e) => {
                events.push(format!("{}: SKIP ({e})", cfg.id));
                continue;
            }
        };
        let (newest_ms, _) = *bars.last().unwrap();
        if !force {
            if let Some(last) = store.last_bar() {
                if last >= newest_ms {
                    continue; // no new bar → nothing to evaluate
                }
            }
        }
        store.set_last_bar(newest_ms)?;
        let closes: Vec<f64> = bars.iter().map(|(_, c)| *c).collect();
        let i = closes.len() - 1;
        let now_close = closes[i];

        // ---- exits first (time-based, always allowed — de-risk only)
        if let Some(pos) = store.position(&cfg.id) {
            let target_ms = pos.entry_bar_ms + (cfg.horizon as i64) * 3_600_000;
            if newest_ms >= target_ms {
                let exit_px = now_close * (1.0 - cost_rt / 2.0);
                let gross = (exit_px - pos.entry_px) * pos.qty;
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
                    &cfg.id, &cfg.pair, pos.qty, pos.entry_px, exit_px,
                    pos.entry_bar_ms, newest_ms, gross, costs, net, equity,
                )?;
                let ev = format!(
                    "{} CLOSED qty={:.6} net={:.4} equity={:.2}",
                    cfg.id, pos.qty, net, equity
                );
                events.push(format!("paper_close: {ev}"));
                continue; // one action per cfg per bar
            }
        }

        // ---- entries (signal at the newest CLOSED bar)
        if store.position(&cfg.id).is_some() {
            continue;
        }
        let sig = entry_signal(&closes, i, cfg.horizon, cfg.k, &cfg.producer, &cfg.gate);
        if sig <= 0.0 {
            continue;
        }

        let equity = store.equity(cfg_file.equity_usd);
        let paper_state = RiskState {
            day: Utc::now().date_naive(),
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
            notional: cfg.position_frac * equity,
            stop_distance_frac: cfg.stop_distance_frac,
            reason: format!("paper {} sig={:.5} k={}", cfg.producer, sig, cfg.k),
            correlation_id: format!("paper:{}", cfg.id),
            ts: Utc::now(),
        };
        let gate = RiskGate::new(risk_cfg, &kill);
        match gate.evaluate(&intent, &paper_state, &acct) {
            athena_risk::RiskVerdict::Veto { reason } => {
                events.push(format!("paper_veto {}: {reason}", cfg.id));
                continue;
            }
            athena_risk::RiskVerdict::Reduce(n) if n < risk_cfg.min_order_notional => {
                events.push(format!(
                    "paper_veto {}: reduced to {n:.2} < min",
                    cfg.id
                ));
                continue;
            }
            _ => {}
        }
        let notional = match gate.evaluate(&intent, &paper_state, &acct) {
            athena_risk::RiskVerdict::Reduce(n) => n,
            _ => intent.notional,
        };
        let entry_px = now_close * (1.0 + cost_rt / 2.0);
        let qty = notional / entry_px;
        store.open_position(&PaperPosition {
            cfg_id: cfg.id.clone(),
            pair: cfg.pair.clone(),
            qty,
            entry_px,
            entry_bar_ms: newest_ms,
            notional,
        })?;
        events.push(format!(
            "paper_open {}: qty={:.6} @ {:.2} notional={:.2} sig={:.5}",
            cfg.id, qty, entry_px, notional, sig
        ));
    }
    Ok(TickOutcome { evaluated: true, events })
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
            for o in s.open_positions() {
                let pair = o["pair"].as_str().unwrap_or("");
                let qty = o["qty"].as_f64().unwrap_or(0.0);
                let entry = o["entry_px"].as_f64().unwrap_or(0.0);
                let mut row = o.clone();
                if let Some(cur) = latest_close(&data_dir.join("bars.db"), pair) {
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
                    "horizon": c.horizon, "k": c.k, "gate": c.gate
                })).collect::<Vec<_>>(),
                "open": open_detail,
                "recent_trades": s.recent_trades(8),
                "last_bar": s.last_bar().map(fmt_ms),
            })
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .record_trade("t", "ETH/USD", 0.5, 100.0, 120.0, 0, 172_800_000,
                           10.0, 0.4, 9.6, 1010.0)
            .unwrap();
        store.close_position("t").unwrap();
        assert!(store.position("t").is_none());
        assert!((store.equity(0.0) - 1010.0).abs() < 1e-6);
        assert_eq!(store.recent_trades(5).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
