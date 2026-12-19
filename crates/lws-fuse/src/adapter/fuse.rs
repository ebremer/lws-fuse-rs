//! Linux and macOS, through FUSE.

use std::error::Error;
use std::sync::Arc;

use fuser::Errno;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::Vfs;
use tokio::runtime::Handle;

/// Where a storage is mounted if the user does not say.
pub const DEFAULT_MOUNT_POINT: &str = "/tmp/lws";

/// What the licences of the system's driver want to have said.
pub const NOTICE: &str = "";

/// A mounted filesystem.
pub enum Mount {}

impl Mount {
    /// Unmounts it.
    pub fn unmount(self) {
        match self {}
    }
}

/// Mounts `vfs` at `mount_point`.
pub fn mount(
    _vfs: Arc<Vfs>,
    _runtime: Handle,
    _mount_point: &str,
) -> Result<Mount, Box<dyn Error>> {
    Err("mounting on this system is not implemented yet; see Phase 5 in TODO.md".into())
}

/// The errno that programs see for a failure.
#[cfg_attr(not(test), expect(dead_code, reason = "for the adapter, P5-1"))]
pub fn errno(kind: ErrorKind) -> Errno {
    match kind {
        ErrorKind::NotFound => Errno::ENOENT,
        ErrorKind::Forbidden => Errno::EACCES,
        ErrorKind::Exists => Errno::EEXIST,
        ErrorKind::Changed => Errno::ESTALE,
        ErrorKind::NotEmpty => Errno::ENOTEMPTY,
        ErrorKind::Invalid => Errno::EINVAL,
        ErrorKind::TooLarge => Errno::EFBIG,
        ErrorKind::NoSpace => Errno::ENOSPC,
        ErrorKind::Busy => Errno::EAGAIN,
        ErrorKind::Unsupported => Errno::ENOSYS,
        ErrorKind::Conflict | ErrorKind::Io => Errno::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    /// What a program reads from the errno, rather than the same constants over again.
    #[test]
    fn programs_see_the_matching_error() {
        for (kind, seen) in [
            (ErrorKind::NotFound, io::ErrorKind::NotFound),
            (ErrorKind::Forbidden, io::ErrorKind::PermissionDenied),
            (ErrorKind::Exists, io::ErrorKind::AlreadyExists),
            (ErrorKind::Changed, io::ErrorKind::StaleNetworkFileHandle),
            (ErrorKind::NotEmpty, io::ErrorKind::DirectoryNotEmpty),
            (ErrorKind::Invalid, io::ErrorKind::InvalidInput),
            (ErrorKind::TooLarge, io::ErrorKind::FileTooLarge),
            (ErrorKind::NoSpace, io::ErrorKind::StorageFull),
            (ErrorKind::Busy, io::ErrorKind::WouldBlock),
            (ErrorKind::Unsupported, io::ErrorKind::Unsupported),
        ] {
            let error = io::Error::from_raw_os_error(errno(kind).code());
            assert_eq!(error.kind(), seen, "{kind:?}: {error}");
        }
        for kind in [ErrorKind::Conflict, ErrorKind::Io] {
            assert_eq!(errno(kind).code(), Errno::EIO.code(), "{kind:?}");
        }
    }
}
