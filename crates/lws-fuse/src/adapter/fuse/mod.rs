//! Linux and macOS, through FUSE.

mod filesystem;
mod inodes;

use std::error::Error;
use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fuser::{BackgroundSession, Config, Errno, MountOption, Owner};
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::Vfs;
use tokio::runtime::Handle;
use tokio::sync::watch;

/// Where a storage is mounted if the user does not say.
pub const DEFAULT_MOUNT_POINT: &str = "/tmp/lws";

/// What the licences of the system's driver want to have said.
pub const NOTICE: &str = "";

/// How long the computer has been running.
pub fn uptime() -> Option<Duration> {
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    Duration::try_from_secs_f64(uptime.split(' ').next()?.parse().ok()?).ok()
}

/// A mounted filesystem.
pub struct Mount {
    session: BackgroundSession,
    point: PathBuf,
    /// The mount point was created for it.
    created: bool,
    /// Its sender is gone once the filesystem is unmounted.
    unmounted: watch::Receiver<()>,
}

impl Mount {
    /// Waits until somebody else has unmounted it, with `fusermount3 -u`, say.
    pub async fn ended(&self) {
        while self.unmounted.clone().changed().await.is_ok() {}
    }

    /// Unmounts it.
    pub fn unmount(self) {
        let point = self.point.display();
        match self.session.umount_and_join() {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                tracing::warn!(
                    "A program still has files open at {point}, and cannot use them now"
                );
            }
            Err(e) => tracing::warn!("Cannot unmount {point}: {e}"),
        }
        if self.created {
            let _ = fs::remove_dir(&self.point);
        }
    }
}

/// Mounts `vfs` in the directory `mount_point`, which is created if it does not exist. Its work is done
/// on `runtime`, which must outlive the mount.
pub fn mount(vfs: Arc<Vfs>, runtime: Handle, mount_point: &str) -> Result<Mount, Box<dyn Error>> {
    let point = std::path::absolute(mount_point)?;
    let created = prepare(&point)?;
    let mut config = Config::default();
    config.mount_options = vec![
        // Only the origin, since every user can see this.
        MountOption::FSName(vfs.storage().root().origin().ascii_serialization()),
        MountOption::Subtype("lws".into()),
        // Not `DefaultPermissions`: the modes say nothing that the server does not decide, and nobody else can use
        // the mount. With it, the kernel asks for the attributes of a directory after each change in it, to check
        // them, and the date of a directory that has changed costs a request (`Storage::date_of`).
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    // SAFETY: neither call can fail, or takes a pointer.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let (session, unmounted) = watch::channel(());
    let filesystem = filesystem::FileSystem::new(vfs, runtime, Owner { uid, gid }, session);
    match fuser::spawn_mount(filesystem, &point, &config) {
        Ok(session) => Ok(Mount {
            session,
            point,
            created,
            unmounted,
        }),
        Err(e) => {
            if created {
                let _ = fs::remove_dir(&point);
            }
            Err(explained(&point, &e).into())
        }
    }
}

/// Makes sure that `point` is an empty directory, and returns whether it was created.
fn prepare(point: &Path) -> Result<bool, Box<dyn Error>> {
    let shown = point.display();
    let found = match fs::read_dir(point) {
        Ok(mut entries) => entries.next(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut directory = DirBuilder::new();
            let created = directory.recursive(true).create(point);
            created.map_err(|e| format!("cannot create the mount point {shown}: {e}"))?;
            return Ok(true);
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {
            let message = format!(
                "something was mounted at {shown} whose program has ended without unmounting it. \
                 Clear it with `fusermount3 -u {shown}` and try again."
            );
            return Err(message.into());
        }
        Err(e) => return Err(format!("cannot mount at {shown}: {e}").into()),
    };
    if found.is_some() {
        let message = format!("cannot mount at {shown}: the directory is not empty");
        return Err(message.into());
    }
    Ok(false)
}

/// Why mounting failed, and what may help.
fn explained(point: &Path, error: &io::Error) -> String {
    let point = point.display();
    let help = match error.kind() {
        io::ErrorKind::NotFound => {
            " Mounting needs FUSE in the kernel (/dev/fuse), and the program fusermount3, which is in \
             the package fuse3 of most distributions."
        }
        _ => "",
    };
    format!("cannot mount at {point}: {error}.{help}")
}

/// The errno that programs see for a failure.
fn errno(kind: ErrorKind) -> Errno {
    match kind {
        ErrorKind::NotFound => Errno::ENOENT,
        ErrorKind::Forbidden => Errno::EACCES,
        ErrorKind::Exists => Errno::EEXIST,
        ErrorKind::Changed => Errno::ESTALE,
        ErrorKind::NotEmpty => Errno::ENOTEMPTY,
        ErrorKind::IsDirectory => Errno::EISDIR,
        ErrorKind::NotDirectory => Errno::ENOTDIR,
        ErrorKind::CrossesDevices => Errno::EXDEV,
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

    /// What a program reads from the errno, rather than the same constants over again.
    #[test]
    fn programs_see_the_matching_error() {
        for (kind, seen) in [
            (ErrorKind::NotFound, io::ErrorKind::NotFound),
            (ErrorKind::Forbidden, io::ErrorKind::PermissionDenied),
            (ErrorKind::Exists, io::ErrorKind::AlreadyExists),
            (ErrorKind::Changed, io::ErrorKind::StaleNetworkFileHandle),
            (ErrorKind::NotEmpty, io::ErrorKind::DirectoryNotEmpty),
            (ErrorKind::IsDirectory, io::ErrorKind::IsADirectory),
            (ErrorKind::NotDirectory, io::ErrorKind::NotADirectory),
            (ErrorKind::CrossesDevices, io::ErrorKind::CrossesDevices),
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

    #[test]
    fn a_mount_point_is_an_empty_directory() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(!prepare(&empty).unwrap());
        let new = directory.path().join("a/new/one");
        assert!(prepare(&new).unwrap());
        assert!(new.is_dir());
        let e = prepare(directory.path()).unwrap_err().to_string();
        assert!(e.contains("not empty"), "{e}");
        let file = directory.path().join("file");
        fs::write(&file, "").unwrap();
        let e = prepare(&file).unwrap_err().to_string();
        assert!(e.contains("cannot mount at"), "{e}");
    }
}
