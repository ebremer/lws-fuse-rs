//! Windows, through WinFsp.

use std::fmt;

use lws_fuse_core::ErrorKind;
use winfsp_wrs::{
    InitError, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_DEVICE_BUSY, STATUS_DIRECTORY_NOT_EMPTY,
    STATUS_DISK_FULL, STATUS_FILE_INVALID, STATUS_FILE_TOO_LARGE, STATUS_INVALID_PARAMETER,
    STATUS_IO_DEVICE_ERROR, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SUCCESS,
};

/// Why WinFsp cannot be used.
#[derive(Debug)]
pub enum DriverError {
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

impl std::error::Error for DriverError {}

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
pub fn load_driver() -> Result<String, DriverError> {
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
#[cfg_attr(not(test), expect(dead_code, reason = "for the adapter, P3-3"))]
pub fn ntstatus(kind: ErrorKind) -> NTSTATUS {
    match kind {
        ErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        ErrorKind::Forbidden => STATUS_ACCESS_DENIED,
        ErrorKind::Exists => STATUS_OBJECT_NAME_COLLISION,
        // "The volume for a file has been externally altered so that the opened file is no longer
        // valid": the nearest Windows has to ESTALE.
        ErrorKind::Changed => STATUS_FILE_INVALID,
        ErrorKind::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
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
    use std::io;
    use winfsp_wrs::{RtlNtStatusToDosError, U16CString};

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
