use clap::Parser;
use std::process::ExitCode;
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_timer(fmt::time::UtcTime::rfc_3339())
        .init();

    let args = tartarfs::cli::Args::parse();
    info!("Archive: {}", args.archive_path);
    info!("Mount: {}", args.mount_path);

    if let Err(e) = tartarfs::cli::run(args) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
