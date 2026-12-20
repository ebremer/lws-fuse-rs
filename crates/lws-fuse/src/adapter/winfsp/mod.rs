//! Windows, through WinFsp.

mod filesystem;
mod names;
mod security;

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, io};

use lws_client::Url;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::Vfs;
use tokio::runtime::Handle;
use winfsp_wrs::{
    InitError, NTSTATUS, Params, RtlNtStatusToDosError, STATUS_ACCESS_DENIED, STATUS_DEVICE_BUSY,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_FILE_INVALID, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_FILE_TOO_LARGE, STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR,
    STATUS_NOT_A_DIRECTORY, STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SUCCESS, U16CString,
    U16String, u16cstr,
};

/// Where a storage is mounted if the user does not say.
pub const DEFAULT_MOUNT_POINT: &str = "L:";

/// WinFsp's licence lets software under other free licences use it on the condition that their user
/// interface and documentation say this.
pub const NOTICE: &str = "Uses WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\n\
                          https://github.com/winfsp/winfsp";

/// How long Windows lets an operation take, in milliseconds, before it tells the program that it has
/// failed. WinFsp accepts no more than this.
const LONGEST_OPERATION: u32 = 10 * 60 * 1000;

/// How long the computer has been running.
pub fn uptime() -> Option<Duration> {
    // SAFETY: the call has no parameters, and always succeeds.
    let milliseconds = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    Some(Duration::from_millis(milliseconds))
}

/// A mounted filesystem.
pub struct Mount(winfsp_wrs::FileSystem);

impl Mount {
    /// Waits until somebody else has unmounted it, which is not possible on Windows.
    pub async fn ended(&self) {
        std::future::pending().await
    }

    /// Unmounts it, once the operations under way are done.
    pub fn unmount(self) {
        self.0.stop();
    }
}

/// Mounts `vfs` at `mount_point`: a drive letter that is free, or a directory that does not exist yet.
/// Its work is done on `runtime`, which must outlive the mount.
pub fn mount(vfs: Arc<Vfs>, runtime: Handle, mount_point: &str) -> Result<Mount, Box<dyn Error>> {
    // Not within the log message, which is only put together if it is logged.
    let version = load_driver()?;
    tracing::debug!("Found WinFsp {version}");
    let point = U16CString::from_str(normalized(mount_point)?)?;
    let filesystem = filesystem::FileSystem {
        label: label(vfs.storage().root()),
        security: security::private()?,
        directories: Mutex::default(),
        vfs,
        runtime,
    };
    let mut params = Params::default();
    params
        .volume_params
        .set_case_sensitive_search(true) // as URLs are
        .set_case_preserved_names(true)
        .set_unicode_on_disk(true)
        .set_pass_query_directory_filename(true)
        .set_sector_size(4096)
        .set_sectors_per_allocation_unit(1)
        .set_max_component_length(255)
        // Or Windows keeps what it had in memory of a closed file, and writes that back with the next change that
        // a program makes there, over what another computer has changed since.
        .set_flush_and_purge_on_cleanup(true)
        // As long as possible, for a directory that has to be copied to be renamed.
        .set_irp_timeout(LONGEST_OPERATION);
    let _ = params.volume_params.set_file_system_name(u16cstr!("LWS"));
    match winfsp_wrs::FileSystem::start(params, Some(&point), filesystem) {
        Ok(mounted) => Ok(Mount(mounted)),
        Err(status) => {
            // SAFETY: a pure conversion of one integer.
            let error = unsafe { RtlNtStatusToDosError(status) };
            let error = io::Error::from_raw_os_error(error as i32);
            let message = format!(
                "cannot mount at {mount_point}: {error} It has to be a drive letter that is free, \
                 or a directory that does not exist yet, in one that does."
            );
            Err(message.into())
        }
    }
}

/// A mount point as WinFsp wants it: `L:` for `l:\`, and other paths in full.
fn normalized(mount_point: &str) -> io::Result<String> {
    let drive = mount_point.trim_end_matches(['\\', '/']);
    if let [letter, b':'] = drive.as_bytes() {
        if letter.is_ascii_alphabetic() {
            return Ok(drive.to_ascii_uppercase());
        }
    }
    let path = std::path::absolute(Path::new(drive))?;
    Ok(path.to_string_lossy().into_owned())
}

/// What to call the drive: the host of the storage, as far as a volume label goes.
fn label(root: &Url) -> U16String {
    let host: Vec<u16> = root.host_str().unwrap_or("LWS").encode_utf16().collect();
    U16String::from_vec(&host[..host.len().min(32)])
}

/// Why WinFsp cannot be used.
#[derive(Debug)]
enum DriverError {
    /// It is not installed.
    Missing,
    /// It is installed, but its DLL, at this path, could not be loaded.
    Unloadable(String),
    /// Its DLL was loaded, but does not answer.
    Failing(NTSTATUS),
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str(
                "WinFsp is not installed, and mounting a drive needs it. \
                 Install it from https://winfsp.dev/ and try again.",
            ),
            Self::Unloadable(dll) => write!(
                f,
                "WinFsp is installed, but {dll} could not be loaded. \
                 Reinstall it from https://winfsp.dev/ and try again."
            ),
            Self::Failing(status) => write!(
                f,
                "WinFsp is installed, but not working (NTSTATUS {status:#010x}). \
                 Reinstall it from https://winfsp.dev/ and try again."
            ),
        }
    }
}

impl Error for DriverError {}

impl From<InitError> for DriverError {
    fn from(e: InitError) -> Self {
        match e {
            InitError::WinFSPNotFound => Self::Missing,
            InitError::CannotLoadDLL { dll_path } => Self::Unloadable(dll_path.to_string_lossy()),
        }
    }
}

/// Loads WinFsp, whose version is returned, such as `2.1`. Nothing else of WinFsp may be called
/// before this has succeeded: its DLL is delay-loaded (see `build.rs`), and calling into a DLL that
/// cannot be found ends the process.
fn load_driver() -> Result<String, DriverError> {
    winfsp_wrs::init()?;
    let mut version = 0;
    // SAFETY: the DLL has just been loaded, and the function only writes the version to the pointer,
    // which is valid for the call.
    let status = unsafe { winfsp_wrs_sys::FspVersion(&mut version) };
    if status != STATUS_SUCCESS {
        return Err(DriverError::Failing(status));
    }
    Ok(format!("{}.{}", version >> 16, version & 0xffff))
}

/// The NTSTATUS that programs see for a failure, through the Win32 error Windows turns it into.
fn ntstatus(kind: ErrorKind) -> NTSTATUS {
    match kind {
        ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        ErrorKind::Forbidden => STATUS_ACCESS_DENIED,
        ErrorKind::Exists => STATUS_OBJECT_NAME_COLLISION,
        // "The volume for a file has been externally altered so that the opened file is no longer
        // valid": the nearest Windows has to ESTALE.
        ErrorKind::Changed => STATUS_FILE_INVALID,
        ErrorKind::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        ErrorKind::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
        ErrorKind::NotDirectory => STATUS_NOT_A_DIRECTORY,
        ErrorKind::CrossesDevices => STATUS_NOT_SAME_DEVICE,
        ErrorKind::Invalid => STATUS_INVALID_PARAMETER,
        ErrorKind::TooLarge => STATUS_FILE_TOO_LARGE,
        ErrorKind::NoSpace => STATUS_DISK_FULL,
        ErrorKind::Busy => STATUS_DEVICE_BUSY,
        ErrorKind::Unsupported => STATUS_NOT_SUPPORTED,
        ErrorKind::Conflict | ErrorKind::Io => STATUS_IO_DEVICE_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program sees once Windows has turned the NTSTATUS into a Win32 error.
    fn seen(kind: ErrorKind) -> io::Error {
        // SAFETY: a pure conversion of one integer.
        let win32 = unsafe { RtlNtStatusToDosError(ntstatus(kind)) };
        io::Error::from_raw_os_error(win32 as i32)
    }

    #[test]
    fn programs_see_the_matching_error() {
        for (kind, expected) in [
            (ErrorKind::NotFound, io::ErrorKind::NotFound),
            (ErrorKind::Forbidden, io::ErrorKind::PermissionDenied),
            (ErrorKind::Exists, io::ErrorKind::AlreadyExists),
            (ErrorKind::NotEmpty, io::ErrorKind::DirectoryNotEmpty),
            // As Windows answers to an attempt to open a directory as a file.
            (ErrorKind::IsDirectory, io::ErrorKind::PermissionDenied),
            (ErrorKind::NotDirectory, io::ErrorKind::NotADirectory),
            (ErrorKind::CrossesDevices, io::ErrorKind::CrossesDevices),
            (ErrorKind::Invalid, io::ErrorKind::InvalidInput),
            (ErrorKind::TooLarge, io::ErrorKind::FileTooLarge),
            (ErrorKind::NoSpace, io::ErrorKind::StorageFull),
            (ErrorKind::Busy, io::ErrorKind::ResourceBusy),
        ] {
            let error = seen(kind);
            assert_eq!(error.kind(), expected, "{kind:?}: {error}");
        }
        // Without a std kind of their own: ERROR_NOT_SUPPORTED, ERROR_FILE_INVALID and
        // ERROR_IO_DEVICE.
        for (kind, win32) in [
            (ErrorKind::Unsupported, 50),
            (ErrorKind::Changed, 1006),
            (ErrorKind::Conflict, 1117),
            (ErrorKind::Io, 1117),
        ] {
            assert_eq!(seen(kind).raw_os_error(), Some(win32), "{kind:?}");
        }
    }

    #[test]
    fn mount_points_may_be_written_in_several_ways() {
        for drive in ["L:", "l:", r"L:\", "L:/"] {
            assert_eq!(normalized(drive).unwrap(), "L:", "{drive}");
        }
        assert_eq!(normalized(r"C:\mnt\lws\").unwrap(), r"C:\mnt\lws");
        let relative = normalized("lws").unwrap();
        assert!(Path::new(&relative).is_absolute(), "{relative}");
    }

    #[test]
    fn a_drive_is_called_after_its_host() {
        let label = |url| label(&Url::parse(url).unwrap()).to_string_lossy();
        assert_eq!(
            label("https://storage.example:8443/alice/"),
            "storage.example"
        );
        let long = "a-very-long-name-for-a-host.storage.example";
        assert_eq!(label(&format!("https://{long}/")), long[..32]);
    }

    #[test]
    fn a_missing_winfsp_is_reported_with_where_to_get_it() {
        let message = DriverError::from(InitError::WinFSPNotFound).to_string();
        assert!(message.contains("not installed"), "{message}");
        assert!(message.contains("https://winfsp.dev/"), "{message}");
    }

    #[test]
    fn an_unloadable_winfsp_is_reported_with_the_dll() {
        let dll_path = U16CString::from_str(r"C:\WinFsp\bin\winfsp-x64.dll").unwrap();
        let message = DriverError::from(InitError::CannotLoadDLL { dll_path }).to_string();
        assert!(
            message.contains(r"C:\WinFsp\bin\winfsp-x64.dll"),
            "{message}"
        );
    }
}
