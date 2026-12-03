//! `athena-v2` — one process: THE API + the four job loops (RESTART.md).
//!
//! Runs beside v1 (different port, localhost-only until auth lands) and
//! shares the same config/ and data/ mounts — `data/v2/` is its namespace.
//! The dashboard's look gets ported onto this API next; until then the API
//! itself is the interface.

mod jobs;

use athena_api::ApiState;
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "athena-v2",
    about = "Athena v2 — one API, four job boxes (scout / trade / strategies / trash)"
)]
struct Cli {
    #[arg(long, default_value = "config")]
    config_dir: PathBuf,
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,
    /// Localhost-only until the auth middleware lands — never expose first.
    #[arg(long, default_value = "127.0.0.1:7789")]
    bind: String,
    /// Job loop interval (seconds).
    #[arg(long, default_value_t = 15)]
    interval: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let state = ApiState::new(cli.config_dir.clone(), cli.data_dir.clone());
    let runtime = Arc::new(jobs::JobRuntime::from_state(
        &state,
        Duration::from_secs(cli.interval.max(1)),
    ));
    runtime.spawn_all();

    let listener = tokio::net::TcpListener::bind(&cli.bind).await?;
    println!(
        "[athena-v2] api + jobs on http://{} (localhost-only until auth)",
        cli.bind
    );
    axum::serve(listener, athena_api::router(state)).await?;
    Ok(())
}
