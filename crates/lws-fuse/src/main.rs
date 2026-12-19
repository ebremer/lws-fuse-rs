//! Mounts a W3C Linked Web Storage (LWS) storage as a local drive.

mod adapter;
mod token;

use std::error::Error;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use lws_client::Url;
use lws_client::auth::{Authenticator, BearerTokenAuthenticator};
use lws_fuse_core::storage::{Options, Storage};
use lws_fuse_core::vfs::Vfs;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

/// Mounts a W3C Linked Web Storage (LWS) storage as a local drive.
#[derive(Parser)]
#[command(version, after_help = adapter::NOTICE)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Mount a storage, read-only for now, until Ctrl-C is pressed
    #[command(after_help = adapter::NOTICE)]
    Mount(Mount),
}

#[derive(Args)]
struct Mount {
    /// The URL of the storage's description, or of a container in it
    url: Url,
    /// Where to mount it: on Windows, a free drive letter or a directory that does not exist yet
    #[arg(default_value = adapter::DEFAULT_MOUNT_POINT)]
    mount_point: String,
    /// A file with an access token for the storage. Without it, the token is taken from the
    /// environment variable LWS_TOKEN, if that is set
    #[arg(long, value_name = "FILE")]
    token_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let Command::Mount(options) = Cli::parse().command;
    init_logging();
    match mount(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// Mounts the storage until the user wants to stop.
fn mount(options: &Mount) -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // From here on, so that a Ctrl-C while mounting is not lost.
    let stopped = runtime.block_on(async { stop_signals() })?;

    let token = token::find(
        options.token_file.as_deref(),
        std::env::var("LWS_TOKEN").ok(),
    )?;
    let authenticator = token.map(|token| for_origin(&options.url, token));
    let storage = Storage::open(options.url.clone(), authenticator, Options::default());
    let storage = runtime.block_on(storage)?;
    let root = storage.root().clone();
    let mounted = adapter::mount(
        Vfs::new(storage),
        runtime.handle().clone(),
        &options.mount_point,
    )?;
    info!(
        "Mounted {root} at {}; press Ctrl-C to unmount",
        options.mount_point
    );
    runtime.block_on(stopped);
    info!("Unmounting {}", options.mount_point);
    mounted.unmount();
    Ok(())
}

/// Sends `token` along with every request to the origin of `url`, and to no other.
fn for_origin(url: &Url, token: String) -> Arc<dyn Authenticator> {
    let mut origin = url.clone();
    origin.set_path("/");
    origin.set_query(None);
    origin.set_fragment(None);
    Arc::new(BearerTokenAuthenticator::new(token).with_realm(origin))
}

/// Ends when the user wants to stop: at Ctrl-C or Ctrl-Break, or when the window is closed or Windows
/// shuts down.
#[cfg(windows)]
fn stop_signals() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows;
    let (mut c, mut r#break) = (windows::ctrl_c()?, windows::ctrl_break()?);
    let (mut close, mut shutdown) = (windows::ctrl_close()?, windows::ctrl_shutdown()?);
    Ok(async move {
        tokio::select! {
            _ = c.recv() => (),
            _ = r#break.recv() => (),
            _ = close.recv() => (),
            _ = shutdown.recv() => (),
        }
    })
}

/// Ends when the user wants to stop: at Ctrl-C, or when the process is told to end.
#[cfg(unix)]
fn stop_signals() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => (),
            _ = terminate.recv() => (),
        }
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use lws_client::auth::RequestParts;

    #[tokio::test]
    async fn a_token_is_sent_to_the_storages_origin_only() {
        let url = |u| Url::parse(u).unwrap();
        let storage = url("https://storage.example/alice/?x=1#y");
        let authenticator = for_origin(&storage, "a-token".into());
        for (target, sent) in [
            ("https://storage.example/alice/a.txt", true),
            ("https://storage.example/elsewhere", true),
            ("https://storage.example:444/alice/", false),
            ("http://storage.example/alice/", false),
            ("https://evil.example/alice/", false),
        ] {
            let mut request = RequestParts {
                method: Default::default(),
                url: url(target),
                headers: Default::default(),
            };
            authenticator.authorize(&mut request).await.unwrap();
            let carries = request.headers.contains_key("authorization");
            assert_eq!(carries, sent, "{target}");
        }
    }
}
