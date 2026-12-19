//! Mounts a W3C Linked Web Storage (LWS) storage as a local drive.

mod adapter;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::Parser;
use tracing::error;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

/// Mounts a W3C Linked Web Storage (LWS) storage as a local drive.
#[derive(Parser)]
#[command(version)]
struct Cli {}

fn main() -> ExitCode {
    let Cli {} = Cli::parse();
    init_logging();

    #[cfg(windows)]
    match adapter::winfsp::load_driver() {
        Ok(version) => tracing::info!("Found WinFsp {version}"),
        Err(e) => {
            error!("{e}");
            return ExitCode::FAILURE;
        }
    }

    error!("Mounting is not implemented yet; see TODO.md for the plan");
    ExitCode::FAILURE
}

/// Logs to stderr, at `info` unless `RUST_LOG` says otherwise, and in color only on a terminal.
fn init_logging() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr);
    if io::stderr().is_terminal() {
        log.init();
    } else {
        log.with_ansi(false).init();
    }
}
