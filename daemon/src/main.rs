mod faults;
mod test_endpoint;
mod protocol;
#[cfg(unix)]
mod server;
#[cfg(windows)]
mod pipes;
#[cfg(windows)]
mod win_pipe;
mod single_instance;
mod statements;
mod worker;
mod router;

use anyhow::{Context, Result};
use router::Router;
use single_instance::SingleInstanceGuard;
use std::path::PathBuf;
use tracing::{error, info};
use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

#[cfg(windows)]
const PIPE_NAME: &str = r"\\.\pipe\SkylineDBd-v1";

#[cfg(unix)]
const PIPE_NAME: &str = "/tmp/skylinedb-v1.sock";

// Work is spread over at most 4 threads, never all cores.
#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    // Get database directory from args or use default
    let db_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .expect("Failed to get current directory")
        });

    // Errors, panics and unhandled exceptions also go to a small file in the
    // database folder (faults.rs): the console is usually not kept.
    faults::start(&db_dir);

    // Initialize logging
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        ))
        .with(faults::Errors.with_filter(LevelFilter::ERROR))
        .init();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        pipe = PIPE_NAME,
        "Starting SQLite daemon"
    );


    let test_instance = std::env::var("SKYLINEDB_TEST_INSTANCE").ok();
    if let Some(token) = &test_instance { test_endpoint::validate(token, &db_dir)?; }
    #[cfg(windows)]
    let pipe_name = test_instance.as_ref().map(|token| format!(r"\\.\pipe\SkylineDBd-test-{}", token)).unwrap_or_else(|| PIPE_NAME.to_owned());
    #[cfg(unix)]
    let pipe_name = { if test_instance.is_some() { anyhow::bail!("Test endpoint currently supports Windows only"); } PIPE_NAME.to_owned() };
    #[cfg(windows)]
    let _instance_guard = match &test_instance {
        Some(token) => SingleInstanceGuard::try_acquire_test(token),
        None => SingleInstanceGuard::try_acquire(),
    }.context("Failed to acquire single-instance lock")?;
    #[cfg(unix)]
    let _instance_guard = SingleInstanceGuard::try_acquire().context("Failed to acquire single-instance lock")?;
    info!(db_dir = %db_dir.display(), pipe = %pipe_name, "Database directory");

    // Create router
    let router = Router::new(db_dir);

    // Run IPC server with router
    #[cfg(unix)]
    let server_result = server::run_server(&pipe_name, router).await;
    #[cfg(windows)]
    let server_result = pipes::run_server(&pipe_name, router).await;

    if let Err(e) = server_result {
        error!(error = %e, "Server error");
        return Err(e);
    }

    info!("Daemon shutdown complete");

    Ok(())
}
