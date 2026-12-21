//! Mounts a W3C Linked Web Storage (LWS) storage as a local drive.

mod adapter;
mod secret;
mod sign_in;

use std::error::Error;
use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::time::SystemTime;

use clap::{Args, Parser, Subcommand};
use lws_client::Url;
use lws_fuse_core::storage::{self, Storage};
use lws_fuse_core::vfs::{self, Vfs};
use sign_in::{Environment, SignIn};
use tracing::{error, info, warn};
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
    /// Mount a storage until Ctrl-C is pressed
    #[command(after_help = adapter::NOTICE)]
    Mount(Mount),
}

#[derive(Args)]
struct Mount {
    /// The URL of the storage's description, or of a container in it
    url: Url,
    /// Where to mount it: on Windows, a free drive letter or a directory that does not exist yet;
    /// elsewhere, a directory, which is created if it is missing
    #[arg(default_value = adapter::DEFAULT_MOUNT_POINT)]
    mount_point: String,
    /// Rename files and directories that have access rules of their own on the server, also where those cannot be
    /// given to the copy. They lose them then: the rules of the directory apply, so that others may be able to read
    /// them
    #[arg(long)]
    lose_access_rules: bool,
    #[command(flatten)]
    sign_in: SignIn,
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
        // The work for a call takes many steps, each with what it keeps: in a build for debugging, more than the 2 MiB
        // that the threads would have.
        .thread_stack_size(8 << 20)
        .build()?;
    // From here on, so that a Ctrl-C while mounting is not lost.
    let mut stopped = Box::pin(runtime.block_on(async { stop_signals() })?);

    let opened = runtime.block_on(async {
        tokio::select! {
            () = &mut stopped => None, // while the user was to log in, say
            opened = open(options) => Some(opened),
        }
    });
    let Some(storage) = opened.transpose()? else {
        info!("Stopped before anything was mounted");
        return Ok(());
    };
    let root = storage.root().clone();
    let kept = vfs::Options {
        started: adapter::uptime().and_then(|uptime| SystemTime::now().checked_sub(uptime)),
        lose_rules: options.lose_access_rules,
        ..vfs::Options::default()
    };
    let recovery = kept.recovery.clone();
    let vfs = Vfs::new(storage, kept)?;
    runtime.block_on(vfs.restore());
    let runs_on = runtime.handle().clone();
    let mounted = adapter::mount(vfs.clone(), runs_on, &options.mount_point)?;
    info!(
        "Mounted {root} at {}; press Ctrl-C to unmount",
        options.mount_point
    );
    runtime.block_on(async {
        tokio::select! {
            () = stopped => info!("Unmounting {}", options.mount_point),
            () = mounted.ended() => info!("{} was unmounted", options.mount_point),
        }
    });
    // Unmounting waits for the uploads under way, and then the rest is uploaded. That can take longer
    // than the user wants to wait, or than Windows does when it is shut down.
    let again = runtime.block_on(async { stop_signals() })?;
    let impatient = vfs.clone();
    runtime.spawn(async move {
        again.await;
        impatient.discard_copies();
        let recovery = recovery.display();
        warn!("Stopped before everything was uploaded; what was not is saved in {recovery}");
        std::process::exit(1);
    });
    runtime.block_on(vfs.save_changes());
    mounted.unmount();
    runtime.block_on(vfs.shut_down());
    vfs.discard_copies();
    Ok(())
}

/// Signs the user in, and finds the storage.
async fn open(options: &Mount) -> Result<Storage, Box<dyn Error>> {
    let sign_in = &options.sign_in;
    let authenticator = sign_in.authenticator(&options.url, Environment::new());
    let authenticator = authenticator.await?;
    let accessed = storage::Options::default();
    Ok(Storage::open(options.url.clone(), authenticator, accessed).await?)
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
    let mut filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    if std::env::var_os("RUST_LOG").is_none() {
        // It warns of every operation of the kernel that is not implemented.
        filter = filter.add_directive("fuser=error".parse().expect("a valid directive"));
    }
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr);
    if io::stderr().is_terminal() {
        log.init();
    } else {
        log.with_ansi(false).init();
    }
}
