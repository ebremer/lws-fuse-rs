//! WinFsp's callbacks.
//!
//! They run on WinFsp's threads, which wait for the result. Returning through them into C with a
//! panic would end the process, so each is guarded.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use lws_fuse_core::vfs::{File, Info, Vfs};
use lws_fuse_core::{Result, StoragePath};
use tokio::runtime::Handle;
use winfsp_wrs::{
    CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes, FileInfo,
    FileSystemInterface, NTSTATUS, PSecurityDescriptor, STATUS_END_OF_FILE, STATUS_INTERNAL_ERROR,
    STATUS_INVALID_PARAMETER, STATUS_MEDIA_WRITE_PROTECTED, STATUS_OBJECT_NAME_INVALID,
    SecurityDescriptor, U16CStr, U16CString, U16String, VolumeInfo,
};

use super::names;
use super::ntstatus;
use crate::adapter::log_failure;

/// The size to report: LWS does not say how much space a storage has, and programs do not write to a
/// volume without any.
const VOLUME_SIZE: u64 = 1 << 52;
const CLUSTER: u64 = 4096;
/// 1970 in the 100 ns since 1601 in which Windows counts.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

pub struct FileSystem {
    pub vfs: Vfs,
    pub runtime: Handle,
    pub security: SecurityDescriptor,
    /// What Explorer calls the drive.
    pub label: U16String,
}

/// An open file or directory.
pub struct Open {
    path: StoragePath,
    kind: Kind,
}

enum Kind {
    File(File),
    /// Its entries, since the last time they were read from the beginning.
    Directory(Mutex<Arc<Vec<Shown>>>),
}

/// An entry as Windows shows it.
struct Shown {
    name: U16CString,
    info: FileInfo,
}

impl FileSystem {
    /// Does the work for `operation` on `path`, and turns its failure into a status.
    fn run<T>(
        &self,
        operation: &str,
        path: &StoragePath,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T, NTSTATUS> {
        self.runtime.block_on(work).map_err(|e| {
            log_failure(operation, path.as_str(), &e);
            ntstatus(e.kind())
        })
    }

    fn stat(&self, operation: &str, path: &StoragePath) -> Result<FileInfo, NTSTATUS> {
        let info = self.run(operation, path, self.vfs.stat(path))?;
        Ok(file_info(path, &info))
    }

    fn entries(&self, path: &StoragePath) -> Result<Vec<Shown>, NTSTATUS> {
        let entries = self.run("list", path, self.vfs.read_dir(path))?;
        let mut shown = Vec::with_capacity(entries.len() + 2);
        // Windows expects these of every directory but the root.
        if let Some((parent, _)) = path.split() {
            for (name, path) in [(".", path), ("..", &parent)] {
                let name = U16CString::from_str_truncate(name);
                let info = self.stat("list", path)?;
                shown.push(Shown { name, info });
            }
        }
        for entry in entries {
            let name = names::to_windows(&entry.name).map(U16CString::from_str);
            let (Some(Ok(name)), Ok(path)) = (name, path.child(&entry.name)) else {
                tracing::debug!("{path} has a name too long for Windows: {}", entry.name);
                continue;
            };
            let info = file_info(&path, &entry.info);
            shown.push(Shown { name, info });
        }
        Ok(shown)
    }
}

/// Keeps a panic, which is a bug, from ending the process.
fn guarded<T>(operation: &str, work: impl FnOnce() -> Result<T, NTSTATUS>) -> Result<T, NTSTATUS> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
        tracing::error!("Cannot {operation}, because of a bug in lws-fuse; please report it");
        Err(STATUS_INTERNAL_ERROR)
    })
}

fn storage_path(path: &U16CStr) -> Result<StoragePath, NTSTATUS> {
    names::path_from_windows(path).ok_or(STATUS_OBJECT_NAME_INVALID)
}

fn attributes(directory: bool) -> FileAttributes {
    if directory {
        FileAttributes::DIRECTORY
    } else {
        FileAttributes::NORMAL
    }
}

fn file_info(path: &StoragePath, info: &Info) -> FileInfo {
    // Tells files apart, as some programs do it. The storage has no such number.
    let mut index = DefaultHasher::new();
    path.hash(&mut index);
    let mut shown = FileInfo::default();
    shown
        .set_file_attributes(attributes(info.directory))
        .set_file_size(info.size)
        .set_allocation_size(info.size.div_ceil(CLUSTER).saturating_mul(CLUSTER))
        .set_time(ticks(info.modified))
        .set_index_number(index.finish());
    shown
}

fn ticks(time: SystemTime) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    UNIX_EPOCH_TICKS + u64::try_from(since.as_nanos() / 100).unwrap_or_default()
}

impl FileSystemInterface for FileSystem {
    type FileContext = Arc<Open>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        VolumeInfo::new(VOLUME_SIZE, VOLUME_SIZE, &self.label).map_err(|_| STATUS_INVALID_PARAMETER)
    }

    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    fn get_security_by_name(
        &self,
        path: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        guarded("look up a file", || {
            let info = self.stat("look up", &storage_path(path)?)?;
            Ok((info.file_attributes(), self.security.as_ptr(), false))
        })
    }

    /// Without this, Windows shows that everyone has access.
    const GET_SECURITY_DEFINED: bool = true;
    fn get_security(&self, _open: Arc<Open>) -> Result<PSecurityDescriptor, NTSTATUS> {
        Ok(self.security.as_ptr())
    }

    const OPEN_DEFINED: bool = true;
    fn open(
        &self,
        path: &U16CStr,
        _options: CreateOptions,
        _access: FileAccessRights,
    ) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
        guarded("open a file", || {
            let path = storage_path(path)?;
            let info = self.stat("open", &path)?;
            let kind = if info.file_attributes().is(FileAttributes::DIRECTORY) {
                Kind::Directory(Mutex::default())
            } else {
                Kind::File(self.vfs.open(path.clone()))
            };
            Ok((Arc::new(Open { path, kind }), info))
        })
    }

    // Without these two WinFsp refuses to open anything, on a read-only volume too.
    const CREATE_DEFINED: bool = true;
    fn create(
        &self,
        _path: &U16CStr,
        _info: CreateFileInfo,
        _security: SecurityDescriptor,
    ) -> Result<(Arc<Open>, FileInfo), NTSTATUS> {
        Err(STATUS_MEDIA_WRITE_PROTECTED)
    }

    const OVERWRITE_DEFINED: bool = true;
    fn overwrite(
        &self,
        _open: Arc<Open>,
        _attributes: FileAttributes,
        _replace_attributes: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        Err(STATUS_MEDIA_WRITE_PROTECTED)
    }

    const CLOSE_DEFINED: bool = true;
    fn close(&self, _open: Arc<Open>) {}

    const READ_DEFINED: bool = true;
    fn read(&self, open: Arc<Open>, buffer: &mut [u8], offset: u64) -> Result<usize, NTSTATUS> {
        guarded("read a file", || {
            let Kind::File(file) = &open.kind else {
                return Err(STATUS_INVALID_PARAMETER);
            };
            let read = self.vfs.read(file, offset, buffer.len());
            let data = self.run("read", &open.path, read)?;
            if data.is_empty() && !buffer.is_empty() {
                return Err(STATUS_END_OF_FILE);
            }
            buffer[..data.len()].copy_from_slice(&data);
            Ok(data.len())
        })
    }

    const GET_FILE_INFO_DEFINED: bool = true;
    fn get_file_info(&self, open: Arc<Open>) -> Result<FileInfo, NTSTATUS> {
        guarded("look at a file", || self.stat("look at", &open.path))
    }

    const READ_DIRECTORY_DEFINED: bool = true;
    fn read_directory(
        &self,
        open: Arc<Open>,
        marker: Option<&U16CStr>,
        mut add: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        guarded("list a directory", || {
            let Kind::Directory(entries) = &open.kind else {
                return Err(STATUS_INVALID_PARAMETER);
            };
            // Windows reads a directory in several calls, each going on after the entry `marker`.
            if marker.is_none() {
                let fresh = Arc::new(self.entries(&open.path)?);
                *entries.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
            }
            let entries = entries.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let seen = marker.and_then(|m| entries.iter().position(|e| *e.name == *m));
            let rest = entries.iter().skip(seen.map_or(0, |i| i + 1));
            for entry in rest {
                if !add(DirInfo::new(entry.info, &entry.name)) {
                    break; // the rest with the next call
                }
            }
            Ok(())
        })
    }

    /// Looks for one name, which programs do a lot, without listing the directory.
    const GET_DIR_INFO_BY_NAME_DEFINED: bool = true;
    fn get_dir_info_by_name(&self, open: Arc<Open>, name: &U16CStr) -> Result<FileInfo, NTSTATUS> {
        guarded("look for a file", || {
            let name = name.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
            let path = open.path.child(&names::from_windows(&name));
            self.stat("look for", &path.map_err(|_| STATUS_OBJECT_NAME_INVALID)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn times_count_from_1601() {
        // As `[DateTime]::new(2025, 1, 1).ToFileTimeUtc()` has it.
        let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        assert_eq!(ticks(new_year), 133_801_632_000_000_000);
    }

    #[test]
    fn a_panic_is_an_error() {
        let result = guarded::<()>("test", || panic!("on purpose"));
        assert_eq!(result, Err(STATUS_INTERNAL_ERROR));
    }
}
