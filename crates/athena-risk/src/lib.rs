//! The risk gate — pure math, no models, no LLM, no optimism.
//!
//! Every order intent passes through [`RiskGate::evaluate`] before it can
//! reach an executor. Absolute vetoes (kill switch, pause, breaker lines)
//! can never be overridden by anything upstream; sizing limits may reduce
//! an intent but never enlarge it.

use athena_core::{AccountState, OrderIntent};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum RiskError {
    #[error("io error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parse error at {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

fn io_err(path: &Path, source: std::io::Error) -> RiskError {
    RiskError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Limits. Loaded from `config/risk.yaml`. The self-improvement loop may
/// NEVER write this file — it is owner-controlled (anti-reward-hacking).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskConfig {
    /// Target fraction of equity risked per trade (0.005 = 0.5%).
    pub risk_per_trade_frac: f64,
    /// Max total open spot notional as a fraction of equity.
    pub max_spot_exposure_frac: f64,
    /// Max open notional in a single asset as a fraction of equity.
    pub per_asset_cap_frac: f64,
    /// Daily loss (as fraction of equity) that flattens and halts for 24h.
    pub daily_loss_limit_frac: f64,
    /// Drawdown from high-water mark that trips the kill switch (0.15 = 15%).
    pub drawdown_kill_frac: f64,
    /// Lifetime loss fraction after which the system permanently stops
    /// (owner's personal stop line; re-arm is a human decision only).
    pub personal_stop_frac: f64,
    /// Smallest order the venue will accept, in quote currency.
    pub min_order_notional: f64,
}

impl RiskConfig {
    pub fn load(path: &Path) -> Result<Self, RiskError> {
        let raw = fs::read_to_string(path).map_err(|e| io_err(path, e))?;
        serde_yaml::from_str(&raw).map_err(|e| RiskError::Parse {
            path: path.display().to_string(),
            source: Box::new(e),
        })
    }
}

/// Mutable risk state. Persisted as JSON in `data/state.json` (M0); moves
/// into the journal DB once the decision engine lands (M2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskState {
    /// UTC day the `daily_pnl` counter belongs to.
    pub day: NaiveDate,
    /// Realized + unrealized PnL accrued during `day`.
    pub daily_pnl: f64,
    /// High-water mark of equity — the drawdown denominator.
    pub hwm_equity: f64,
    /// Lifetime capital funded (denominator of the personal stop line).
    pub stake_funded: f64,
    /// Operator pause: vetoes all new risk, does not touch the kill switch.
    pub paused: bool,
    pub updated_at: DateTime<Utc>,
}

impl RiskState {
    pub fn load(path: &Path) -> Result<Self, RiskError> {
        let raw = fs::read_to_string(path).map_err(|e| io_err(path, e))?;
        serde_json::from_str(&raw).map_err(|e| RiskError::Parse {
            path: path.display().to_string(),
            source: Box::new(e),
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), RiskError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        }
        let raw = serde_json::to_string_pretty(self).expect("RiskState serializes");
        // Write-then-rename so a crash can't leave a truncated state file.
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, raw).map_err(|e| io_err(&tmp, e))?;
        fs::rename(&tmp, path).map_err(|e| io_err(path, e))?;
        Ok(())
    }
}

/// The gate's answer. `Reduce` carries the max acceptable notional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RiskVerdict {
    Allow,
    Reduce(f64),
    Veto { reason: String },
}

impl RiskVerdict {
    pub fn is_allow(&self) -> bool {
        matches!(self, RiskVerdict::Allow)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KillRecord {
    pub reason: String,
    pub tripped_at: DateTime<Utc>,
}

/// File-based kill switch. A trip is durable (survives restart) and only
/// `rearm()` — called from an explicit human command — clears it.
pub struct KillSwitch {
    path: PathBuf,
}

impl KillSwitch {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("KILL"),
        }
    }

    pub fn tripped(&self) -> Option<KillRecord> {
        let raw = fs::read_to_string(&self.path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn trip(&self, reason: &str) -> Result<KillRecord, RiskError> {
        let rec = KillRecord {
            reason: reason.to_string(),
            tripped_at: Utc::now(),
        };
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        }
        let raw = serde_json::to_string_pretty(&rec).expect("KillRecord serializes");
        let tmp = self.path.with_extension("KILL.tmp");
        fs::write(&tmp, raw).map_err(|e| io_err(&tmp, e))?;
        fs::rename(&tmp, &self.path).map_err(|e| io_err(&self.path, e))?;
        Ok(rec)
    }

    /// Manual re-arm. Never called automatically, never by the LLM.
    pub fn rearm(&self) -> Result<(), RiskError> {
        if self.path.exists() {
            fs::remove_file(&self.path).map_err(|e| io_err(&self.path, e))?;
        }
        Ok(())
    }
}

/// Evaluates order intents against config + state. Construction is cheap;
/// call it fresh per intent.
pub struct RiskGate<'a> {
    pub config: &'a RiskConfig,
    pub kill: &'a KillSwitch,
}

impl<'a> RiskGate<'a> {
    pub fn new(config: &'a RiskConfig, kill: &'a KillSwitch) -> Self {
        Self { config, kill }
    }

    pub fn evaluate(&self, intent: &OrderIntent, state: &RiskState, acct: &AccountState) -> RiskVerdict {
        let cfg = self.config;

        // ---- absolute vetoes (nothing upstream can override) ----

        if let Some(k) = self.kill.tripped() {
            return RiskVerdict::Veto {
                reason: format!("kill switch tripped: {}", k.reason),
            };
        }
        if state.paused {
            return RiskVerdict::Veto {
                reason: "system paused by operator".into(),
            };
        }

        // Drawdown from high-water mark (computed live from equity, not stored:
        // a restart must not forget where the peak was).
        if state.hwm_equity > 0.0 {
            let dd = (state.hwm_equity - acct.equity) / state.hwm_equity;
            if dd >= cfg.drawdown_kill_frac {
                return RiskVerdict::Veto {
                    reason: format!(
                        "drawdown {:.1}% >= kill limit {:.0}% (manual re-arm required)",
                        dd * 100.0,
                        cfg.drawdown_kill_frac * 100.0
                    ),
                };
            }
        }

        // Personal stop line: -50% of everything ever funded = permanent halt.
        if state.stake_funded > 0.0 {
            let loss = (state.stake_funded - acct.equity) / state.stake_funded;
            if loss >= cfg.personal_stop_frac {
                return RiskVerdict::Veto {
                    reason: format!(
                        "personal stop line reached: {:.1}% of lifetime stake lost",
                        loss * 100.0
                    ),
                };
            }
        }

        // Daily loss breaker (3% of equity → halt 24h).
        let daily_limit = cfg.daily_loss_limit_frac * acct.equity.max(1.0);
        if state.daily_pnl <= -daily_limit {
            return RiskVerdict::Veto {
                reason: format!(
                    "daily loss limit hit ({:.2} <= -{:.2})",
                    state.daily_pnl, daily_limit
                ),
            };
        }

        if intent.notional <= 0.0 || !intent.notional.is_finite() {
            return RiskVerdict::Veto {
                reason: "non-positive or non-finite notional".into(),
            };
        }
        if intent.stop_distance_frac <= 0.0 || intent.stop_distance_frac >= 1.0 {
            return RiskVerdict::Veto {
                reason: format!(
                    "invalid stop distance {:.4} (must be in (0,1))",
                    intent.stop_distance_frac
                ),
            };
        }
        if intent.notional < cfg.min_order_notional {
            return RiskVerdict::Veto {
                reason: format!(
                    "notional {:.2} below venue minimum {:.2}",
                    intent.notional, cfg.min_order_notional
                ),
            };
        }

        // ---- sizing reductions (may shrink, never grow) ----

        let mut notional = intent.notional;

        // 1) risk per trade: notional × stop_distance ≤ risk_budget
        let risk_budget = cfg.risk_per_trade_frac * acct.equity;
        let max_notional = risk_budget / intent.stop_distance_frac;
        if max_notional < notional {
            notional = max_notional;
        }

        // 2) per-asset concentration cap
        let asset_room = cfg.per_asset_cap_frac * acct.equity - acct.asset_exposure(&intent.pair);
        if asset_room <= cfg.min_order_notional.min(notional) && asset_room < cfg.min_order_notional {
            return RiskVerdict::Veto {
                reason: format!(
                    "per-asset cap reached for {} ({:.2} room)",
                    intent.pair, asset_room
                ),
            };
        }
        if asset_room < notional {
            notional = asset_room;
        }

        // 3) total exposure cap
        let total_room = cfg.max_spot_exposure_frac * acct.equity - acct.spot_exposure();
        if total_room < cfg.min_order_notional {
            return RiskVerdict::Veto {
                reason: format!("total exposure cap reached ({:.2} room)", total_room),
            };
        }
        if total_room < notional {
            notional = total_room;
        }

        if (notional - intent.notional).abs() < 1e-9 {
            RiskVerdict::Allow
        } else if notional < cfg.min_order_notional {
            RiskVerdict::Veto {
                reason: format!(
                    "sized notional {:.2} fell below venue minimum {:.2}",
                    notional, cfg.min_order_notional
                ),
            }
        } else {
            RiskVerdict::Reduce(notional)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use athena_core::Side;
    use chrono::Utc;

    fn config() -> RiskConfig {
        RiskConfig {
            risk_per_trade_frac: 0.005,
            max_spot_exposure_frac: 0.50,
            per_asset_cap_frac: 0.20,
            daily_loss_limit_frac: 0.03,
            drawdown_kill_frac: 0.15,
            personal_stop_frac: 0.50,
            min_order_notional: 5.0,
        }
    }

    fn state() -> RiskState {
        RiskState {
            day: Utc::now().date_naive(),
            daily_pnl: 0.0,
            hwm_equity: 1_000.0,
            stake_funded: 1_000.0,
            paused: false,
            updated_at: Utc::now(),
        }
    }

    fn acct(equity: f64) -> AccountState {
        AccountState {
            equity,
            cash: equity,
            open_positions: vec![],
            stake_funded: 1_000.0,
            updated_at: Utc::now(),
        }
    }

    fn intent(notional: f64) -> OrderIntent {
        OrderIntent {
            id: "t1".into(),
            pair: "BTC/USDC".into(),
            side: Side::Buy,
            notional,
            stop_distance_frac: 0.02,
            reason: "test".into(),
            correlation_id: "c1".into(),
            ts: Utc::now(),
        }
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "athena-risk-test-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn allow_when_within_all_limits() {
        let dir = tmp_dir("allow");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        // $10 order, 2% stop → risk = $0.20 = 0.02% of $1000 equity (under 0.5%)
        let v = gate.evaluate(&intent(10.0), &state(), &acct(1_000.0));
        assert!(v.is_allow(), "expected Allow, got {:?}", v);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_switch_vetoes_and_survives_reopen() {
        let dir = tmp_dir("kill");
        let cfg = config();
        {
            let kill = KillSwitch::new(&dir);
            let gate = RiskGate::new(&cfg, &kill);
            let v = gate.evaluate(&intent(10.0), &state(), &acct(1_000.0));
            assert!(v.is_allow());
            kill.trip("test trip").unwrap();
            let v = gate.evaluate(&intent(10.0), &state(), &acct(1_000.0));
            match v {
                RiskVerdict::Veto { reason } => assert!(reason.contains("kill switch")),
                other => panic!("expected Veto, got {:?}", other),
            }
        }
        // "Restart": new process, fresh handles — the trip must still be there.
        let kill = KillSwitch::new(&dir);
        assert!(kill.tripped().is_some(), "kill must survive restart");
        kill.rearm().unwrap();
        assert!(kill.tripped().is_none());
        let gate = RiskGate::new(&cfg, &kill);
        assert!(gate.evaluate(&intent(10.0), &state(), &acct(1_000.0)).is_allow());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_vetoes_new_risk() {
        let dir = tmp_dir("pause");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut s = state();
        s.paused = true;
        let v = gate.evaluate(&intent(10.0), &s, &acct(1_000.0));
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("paused")),
            other => panic!("expected Veto, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_breaker_vetoes() {
        let dir = tmp_dir("daily");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut s = state();
        s.daily_pnl = -40.0; // ≤ -3% of 1000
        let v = gate.evaluate(&intent(10.0), &s, &acct(1_000.0));
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("daily loss")),
            other => panic!("expected Veto, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drawdown_kill_vetoes() {
        let dir = tmp_dir("dd");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut s = state();
        s.hwm_equity = 1_000.0;
        // equity 840 → 16% drawdown ≥ 15% kill
        let v = gate.evaluate(&intent(10.0), &s, &acct(840.0));
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("drawdown")),
            other => panic!("expected Veto, got {:?}", other),
        }
        // 850 → 15% exactly → still vetoes (>=)
        let v = gate.evaluate(&intent(10.0), &s, &acct(850.0));
        assert!(matches!(v, RiskVerdict::Veto { .. }));
        // 860 → 14% → passes drawdown (and personal stop: loss 14% < 50%)
        let v = gate.evaluate(&intent(10.0), &s, &acct(860.0));
        assert!(v.is_allow(), "expected Allow at 14% DD, got {:?}", v);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn personal_stop_line_vetoes_forever() {
        let dir = tmp_dir("stop");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut s = state();
        s.stake_funded = 1_000.0;
        s.hwm_equity = 0.0; // isolate from drawdown
        let v = gate.evaluate(&intent(10.0), &s, &acct(500.0)); // -50%
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("personal stop")),
            other => panic!("expected Veto, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn risk_budget_reduces_oversized_intent() {
        let dir = tmp_dir("reduce");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        // equity 1000, risk 0.5% = $5, stop 2% → max notional = $250.
        // Intent asks for $500 → must Reduce to 250 (also under 20% cap = 200...
        // careful: per-asset cap 0.20×1000 = 200, so Reduce lands on 200).
        let v = gate.evaluate(&intent(500.0), &state(), &acct(1_000.0));
        match v {
            RiskVerdict::Reduce(n) => {
                assert!(n <= 200.01, "reduced notional {n} must respect caps");
                assert!(n >= 5.0, "reduced notional {n} must clear venue min");
            }
            other => panic!("expected Reduce, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn below_minimum_vetoes() {
        let dir = tmp_dir("min");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let v = gate.evaluate(&intent(3.0), &state(), &acct(1_000.0));
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("minimum")),
            other => panic!("expected Veto, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn total_exposure_cap_vetoes() {
        let dir = tmp_dir("exposure");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut a = acct(1_000.0);
        a.open_positions = vec![athena_core::Position {
            pair: "ETH/USDC".into(),
            side: Side::Buy,
            qty: 1.0,
            entry_price: 1.0,
            notional: 500.0, // == 50% cap → no room
            opened_ts: Utc::now(),
        }];
        let v = gate.evaluate(&intent(10.0), &state(), &a);
        match v {
            RiskVerdict::Veto { reason } => assert!(reason.contains("total exposure")),
            other => panic!("expected Veto, got {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_stop_distance_vetoes() {
        let dir = tmp_dir("stopdist");
        let kill = KillSwitch::new(&dir);
        let cfg = config();
        let gate = RiskGate::new(&cfg, &kill);
        let mut i = intent(10.0);
        i.stop_distance_frac = 0.0;
        let v = gate.evaluate(&i, &state(), &acct(1_000.0));
        assert!(matches!(v, RiskVerdict::Veto { .. }));
        i.stop_distance_frac = 1.5;
        let v = gate.evaluate(&i, &state(), &acct(1_000.0));
        assert!(matches!(v, RiskVerdict::Veto { .. }));
        let _ = fs::remove_dir_all(&dir);
    }
}
