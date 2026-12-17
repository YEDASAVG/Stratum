//! The `stratum` binary. See the library docs for the commands.

use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use logai_pipeline::cancel_on_shutdown_signal;
use stratum::{CollectConfig, Overrides, ServeConfig};
use tracing::error;

#[derive(Parser)]
#[command(
    name = "stratum",
    version,
    about = "Stratum Lite: self-hosted log intelligence in one binary"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run everything in one process: API, dashboard, ingest, anomaly
    /// detection and the Docker collector, on SQLite in STRATUM_DATA_DIR.
    Serve,
    /// Run only the Docker collector and send logs to STRATUM_API_URL
    /// (a Full or Lite API) with LOGAI_API_KEY.
    Collect {
        /// API base URL; overrides STRATUM_API_URL.
        #[arg(long)]
        api_url: Option<String>,
    },
    /// Exit 0 when http://127.0.0.1:$PORT/health answers 200, else 1.
    Healthcheck,
    /// Print the version and git revision.
    Version,
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // No color codes when the output goes to a file or `docker logs`.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi)
        .init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Version => {
            println!("{}", stratum::version_string());
            ExitCode::SUCCESS
        }
        Command::Healthcheck => {
            let port = match std::env::var("PORT") {
                Ok(v) if !v.trim().is_empty() => match v.trim().parse::<u16>() {
                    Ok(p) => p,
                    Err(_) => {
                        eprintln!("PORT={v:?} is not a port number");
                        return ExitCode::FAILURE;
                    }
                },
                _ => stratum::config::DEFAULT_PORT,
            };
            match stratum::health::check(port, Duration::from_secs(4)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Serve => {
            init_tracing();
            let cfg = match ServeConfig::from_env() {
                Ok(c) => c,
                Err(e) => {
                    error!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            run(async move {
                let shutdown = cancel_on_shutdown_signal();
                stratum::serve(cfg, Overrides::default(), shutdown).await
            })
        }
        Command::Collect { api_url } => {
            init_tracing();
            let mut cfg = match CollectConfig::from_env() {
                Ok(c) => c,
                Err(e) => {
                    error!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(url) = api_url {
                cfg.api_url = url;
            }
            run(async move {
                let shutdown = cancel_on_shutdown_signal();
                stratum::collect::collect(cfg, shutdown).await
            })
        }
    }
}

fn run<F>(fut: F) -> ExitCode
where
    F: std::future::Future<Output = Result<(), stratum::BoxError>>,
{
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!(error = %e, "Cannot start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(fut);
    // Background threads (model loader, blocking reads) must not hold up exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}
