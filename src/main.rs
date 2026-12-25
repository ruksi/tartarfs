use clap::Parser;
use std::io;
use std::process::ExitCode;
use tracing_subscriber::{fmt, EnvFilter};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_timer(fmt::time::UtcTime::rfc_3339())
        .with_writer(io::stderr)
        .log_internal_errors(false) // it panics on them if the terminal is closed
        .init();

    tartarfs::cli::run(tartarfs::cli::Args::parse())
}
