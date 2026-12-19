//! The operating systems' filesystem drivers. An adapter only translates types and error codes;
//! what the filesystem does is up to `lws-fuse-core`.

#[cfg(unix)]
mod fuse;
#[cfg(windows)]
mod winfsp;

#[cfg(unix)]
pub use fuse::{DEFAULT_MOUNT_POINT, NOTICE, mount};
#[cfg(windows)]
pub use winfsp::{DEFAULT_MOUNT_POINT, NOTICE, mount};

/// Logs a failed operation: as a warning if whoever uses the filesystem would want to know more, and
/// quietly if the error they get says it all.
#[cfg_attr(unix, expect(dead_code, reason = "for the FUSE adapter, P5-1"))]
fn log_failure(operation: &str, path: &str, error: &lws_fuse_core::Error) {
    use lws_fuse_core::ErrorKind::{Exists, Forbidden, Invalid, NotEmpty, NotFound};
    match error.kind() {
        NotFound | Forbidden | NotEmpty | Invalid | Exists => {
            tracing::debug!("{operation} {path}: {error}");
        }
        _ => tracing::warn!("{operation} {path}: {error}"),
    }
}
