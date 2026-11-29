//! Athena daemon CLI — status / pause / resume / kill / heartbeat.
//!
//! M0: manual controls + heartbeat loop. The decision engine (M2) will
//! subscribe to the same kill/pause flags this CLI manages.

use anyhow::{bail, Context, Result};
use athena_risk::{KillSwitch, RiskConfig, RiskState};
use athena_journal::Journal;
use chrono::Utc;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "athena",
    about = "Athena trading harness — controls and status",
    version
)]
struct Cli {
    /// Config directory (risk.yaml etc.)
    #[arg(long, global = true, env = "ATHENA_CONFIG_DIR", default_value = "/app/config")]
    config_dir: PathBuf,
    /// State directory (state.json, KILL flag, state.db) — THE brain
    #[arg(long, global = true, env = "ATHENA_DATA_DIR", default_value = "/app/data")]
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
    /// Run the heartbeat loop: persist state, journal, print liveness.
    Heartbeat {
        #[arg(long, default_value_t = 30)]
        interval: u64,
    },
}

struct Ctx {
    config: RiskConfig,
    state_path: PathBuf,
    state: RiskState,
    kill: KillSwitch,
    journal: Journal,
}

fn load_ctx(config_dir: &PathBuf, data_dir: &PathBuf) -> Result<Ctx> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;

    let config = RiskConfig::load(&config_dir.join("risk.yaml"))
        .context("loading config/risk.yaml")?;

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
    Ok(Ctx { config, state_path, state, kill, journal })
}

fn save_state(ctx: &mut Ctx) -> Result<()> {
    ctx.state.updated_at = Utc::now();
    ctx.state.save(&ctx.state_path)?;
    Ok(())
}

fn print_status(ctx: &Ctx) {
    let kill = ctx.kill.tripped();
    let kill_line = match &kill {
        Some(k) => format!("TRIPPED — \"{}\" at {}", k.reason, k.tripped_at.to_rfc3339()),
        None => "armed (no trip)".into(),
    };
    let exposure: f64 = 0.0; // M3+: from reconciled account state
    println!("athena status @ {}", Utc::now().to_rfc3339());
    println!("  kill switch : {}", kill_line);
    println!(
        "  paused      : {}",
        if ctx.state.paused { "YES — no new risk" } else { "no" }
    );
    println!("  equity      : {:.2}", ctx.state.hwm_equity); // M0: HWM stands in until reconciled
    println!("  hwm equity  : {:.2}", ctx.state.hwm_equity);
    println!("  daily pnl   : {:.2}", ctx.state.daily_pnl);
    println!("  exposure    : {:.2} / cap {:.2}", exposure, ctx.config.max_spot_exposure_frac * ctx.state.hwm_equity);
    println!(
        "  limits      : risk/trade {:.2}% · asset cap {:.0}% · daily {:.0}% · drawdown kill {:.0}% · personal stop {:.0}%",
        ctx.config.risk_per_trade_frac * 100.0,
        ctx.config.per_asset_cap_frac * 100.0,
        ctx.config.daily_loss_limit_frac * 100.0,
        ctx.config.drawdown_kill_frac * 100.0,
        ctx.config.personal_stop_frac * 100.0,
    );
    match ctx.journal.count() {
        Ok(n) => println!("  journal     : {} events", n),
        Err(e) => println!("  journal     : ERROR {}", e),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut ctx = load_ctx(&cli.config_dir, &cli.data_dir)?;

    match cli.cmd {
        Cmd::Status => {
            print_status(&ctx);
        }
        Cmd::Pause { reason } => {
            ctx.state.paused = true;
            save_state(&mut ctx)?;
            ctx.journal.append(
                "pause",
                "ctl",
                &serde_json::json!({ "reason": reason, "actor": "cli" }),
            )?;
            println!("PAUSED — no new risk will be taken. Reason: {reason}");
        }
        Cmd::Resume => {
            if ctx.kill.tripped().is_some() {
                bail!("kill switch is tripped — re-arm it first (athena kill --rearm)");
            }
            ctx.state.paused = false;
            save_state(&mut ctx)?;
            ctx.journal
                .append("resume", "ctl", &serde_json::json!({ "actor": "cli" }))?;
            println!("RESUMED.");
        }
        Cmd::Kill { reason, rearm } => {
            if rearm {
                let prev = ctx.kill.tripped();
                ctx.kill.rearm()?;
                ctx.journal.append(
                    "kill_rearm",
                    "ctl",
                    &serde_json::json!({ "actor": "cli", "previous": prev }),
                )?;
                println!("KILL SWITCH RE-ARMED (human action recorded).");
            } else {
                let reason = reason.unwrap_or_else(|| "manual kill".into());
                let rec = ctx.kill.trip(&reason)?;
                ctx.state.paused = true;
                save_state(&mut ctx)?;
                ctx.journal.append("kill_trip", "ctl", &rec)?;
                println!("KILL SWITCH TRIPPED — \"{}\". Positions must be flattened by", rec.reason);
                println!("the operator/executor; new risk is impossible until --rearm.");
            }
        }
        Cmd::Heartbeat { interval } => {
            println!(
                "athena heartbeat every {}s — kill={} paused={}",
                interval,
                if ctx.kill.tripped().is_some() { "TRIPPED" } else { "armed" },
                ctx.state.paused
            );
            loop {
                // Re-read flags each tick so external trips (file writes from
                // another container/host) are honored without a restart.
                let kill = KillSwitch::new(&cli.data_dir);
                let tripped = kill.tripped();
                let payload = serde_json::json!({
                    "ts": Utc::now().to_rfc3339(),
                    "kill_tripped": tripped.is_some(),
                    "paused": ctx.state.paused,
                    "hwm_equity": ctx.state.hwm_equity,
                });
                if let Err(e) = ctx.journal.append("heartbeat", "sys", &payload) {
                    eprintln!("heartbeat journal error: {e}");
                }
                let flag = if tripped.is_some() { "KILL" } else if ctx.state.paused { "PAUSE" } else { "ok" };
                println!("[{}] heartbeat", flag);
                std::thread::sleep(Duration::from_secs(interval));
            }
        }
    }
    Ok(())
}
