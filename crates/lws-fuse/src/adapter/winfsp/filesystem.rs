//! WinFsp's callbacks.
//!
//! They run on WinFsp's threads, which wait for the result. Returning through them into C with a
//! panic would end the process, so each is guarded.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lws_fuse_core::vfs::{File, Info, Position, Vfs};
use lws_fuse_core::{Result, StoragePath};
use tokio::runtime::Handle;
use winfsp_wrs::{
    CleanupFlags, CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes,
    FileContextKind, FileContextMode, FileInfo, FileSystemInterface, NTSTATUS, PSecurityDescriptor,
    STATUS_ACCESS_DENIED, STATUS_END_OF_FILE, STATUS_INTERNAL_ERROR, STATUS_INVALID_PARAMETER,
    STATUS_OBJECT_NAME_INVALID, SecurityDescriptor, U16CStr, U16CString, U16String, VolumeInfo,
    WriteMode,
};

use super::names;
use super::ntstatus;
use crate::adapter::log_failure;

/// The size to report: LWS does not say how much space a storage has, and programs do not write to a
/// volume without any.
const VOLUME_SIZE: u64 = 1 << 52;
const CLUSTER: u64 = 4096;
/// How long Windows waits for a rename. Until it has an answer, nothing else is done on the drive.
const PATIENCE: Duration = Duration::from_secs(1);
/// 1970 in the 100 ns since 1601 in which Windows counts.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

pub struct FileSystem {
    pub vfs: Arc<Vfs>,
    pub runtime: Handle,
    pub security: SecurityDescriptor,
    /// What Explorer calls the drive.
    pub label: U16String,
    /// The directories that are open, and some that have been closed since.
    pub directories: Mutex<Vec<Weak<Open>>>,
}

/// An open file or directory.
pub enum Open {
    File(File),
    Directory {
        /// Where it is. This changes when it is renamed, or one that it is in.
        path: Mutex<StoragePath>,
        /// Its entries, since the last time they were read from the beginning.
        entries: Mutex<Arc<Vec<Shown>>>,
    },
}

impl Open {
    fn directory(path: StoragePath) -> Self {
        Self::Directory {
            path: Mutex::new(path),
            entries: Mutex::default(),
        }
    }

    /// Where it is shown.
    fn path(&self, vfs: &Vfs) -> StoragePath {
        match self {
            Self::File(file) => vfs.path_of(file),
            Self::Directory { path, .. } => lock(path).clone(),
        }
    }

    fn file(&self) -> Result<&File, NTSTATUS> {
        match self {
            Self::File(file) => Ok(file),
            Self::Directory { .. } => Err(STATUS_INVALID_PARAMETER),
        }
    }
}

/// What WinFsp keeps for each open file or directory. It comes back without one to flush the whole
/// volume, which the context that `winfsp_wrs` has for an `Arc` does not expect.
pub struct Context(Option<Arc<Open>>);

impl Context {
    fn open(&self) -> Result<&Open, NTSTATUS> {
        self.0.as_deref().ok_or(STATUS_INVALID_PARAMETER)
    }
}

impl FileContextKind for Context {
    const MODE: FileContextMode = <Arc<Open> as FileContextKind>::MODE;

    unsafe fn write(self, out: *mut *mut std::ffi::c_void) {
        match self.0 {
            // SAFETY: the same call, which the caller has made sure is right.
            Some(open) => unsafe { open.write(out) },
            // SAFETY: the caller passes a valid pointer to write to.
            None => unsafe { out.write(std::ptr::null_mut()) },
        }
    }

    unsafe fn access(raw: *mut std::ffi::c_void) -> Self {
        // SAFETY: a pointer that is not null is one that `write` wrote.
        Self((!raw.is_null()).then(|| unsafe { Arc::access(raw) }))
    }

    unsafe fn access_for_close(raw: *mut std::ffi::c_void) -> Self {
        // SAFETY: as above, and WinFsp does not use it any more.
        Self((!raw.is_null()).then(|| unsafe { Arc::access_for_close(raw) }))
    }
}

/// An entry as Windows shows it.
pub struct Shown {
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

    fn info(&self, open: &Open) -> Result<FileInfo, NTSTATUS> {
        let path = open.path(&self.vfs);
        match open {
            Open::File(file) => {
                let info = self.run("look at", &path, self.vfs.info(file))?;
                Ok(file_info(&path, &info))
            }
            Open::Directory { .. } => self.stat("look at", &path),
        }
    }

    fn context(&self, open: Open) -> Context {
        let open = Arc::new(open);
        if let Open::Directory { .. } = *open {
            let mut directories = lock(&self.directories);
            directories.retain(|directory| directory.strong_count() > 0);
            directories.push(Arc::downgrade(&open));
        }
        Context(Some(open))
    }

    /// Notes for the open directories that what was at `from` is at `to` now. The open files know.
    fn moved(&self, from: &StoragePath, to: &StoragePath) {
        for directory in lock(&self.directories).iter().filter_map(Weak::upgrade) {
            if let Open::Directory { path, .. } = &*directory {
                let mut path = lock(path);
                if let Some(now) = path.moved(from, to) {
                    *path = now;
                }
            }
        }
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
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
    type FileContext = Context;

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
            let path = storage_path(path)?;
            // Without the date, which is not needed here.
            let info = self.run("look up", &path, self.vfs.look_up(&path))?;
            let info = file_info(&path, &info);
            Ok((info.file_attributes(), self.security.as_ptr(), false))
        })
    }

    /// Without this, Windows shows that everyone has access.
    const GET_SECURITY_DEFINED: bool = true;
    fn get_security(&self, _context: Context) -> Result<PSecurityDescriptor, NTSTATUS> {
        Ok(self.security.as_ptr())
    }

    const OPEN_DEFINED: bool = true;
    fn open(
        &self,
        path: &U16CStr,
        _options: CreateOptions,
        _access: FileAccessRights,
    ) -> Result<(Context, FileInfo), NTSTATUS> {
        guarded("open a file", || {
            let path = storage_path(path)?;
            let info = self.run("open", &path, self.vfs.look_up(&path))?;
            let info = file_info(&path, &info);
            let open = if info.file_attributes().is(FileAttributes::DIRECTORY) {
                Open::directory(path)
            } else {
                Open::File(self.vfs.open(path))
            };
            Ok((self.context(open), info))
        })
    }

    const CREATE_DEFINED: bool = true;
    fn create(
        &self,
        path: &U16CStr,
        info: CreateFileInfo,
        _security: SecurityDescriptor,
    ) -> Result<(Context, FileInfo), NTSTATUS> {
        guarded("create a file", || {
            let path = storage_path(path)?;
            let open = if info.create_options.is(CreateOptions::FILE_DIRECTORY_FILE) {
                Open::directory(self.run("create", &path, self.vfs.create_dir(&path))?)
            } else {
                Open::File(self.run("create", &path, self.vfs.create(path.clone()))?)
            };
            let info = self.info(&open)?;
            Ok((self.context(open), info))
        })
    }

    /// Clears a file that is replaced as a whole.
    const OVERWRITE_DEFINED: bool = true;
    fn overwrite(
        &self,
        context: Context,
        _attributes: FileAttributes,
        _replace_attributes: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        guarded("overwrite a file", || {
            let open = context.open()?;
            let cleared = self.vfs.resize(open.file()?, 0);
            self.run("overwrite", &open.path(&self.vfs), cleared)?;
            self.info(open)
        })
    }

    /// Called when a program closes a file, and waits for that. Nothing that fails here can be
    /// reported to the program.
    const CLEANUP_DEFINED: bool = true;
    fn cleanup(&self, context: Context, _path: Option<&U16CStr>, flags: CleanupFlags) {
        let _ = guarded("close a file", || {
            let open = context.open()?;
            if flags.is(CleanupFlags::DELETE) {
                let path = open.path(&self.vfs);
                let deleted = self.runtime.block_on(async {
                    match open {
                        Open::File(_) => self.vfs.remove_file(&path).await,
                        Open::Directory { .. } => self.vfs.remove_dir(&path).await,
                    }
                });
                if let Err(e) = deleted {
                    tracing::warn!("{path} was to be deleted, but is still there: {e}");
                }
            }
            if let Open::File(file) = open {
                let _ = self.runtime.block_on(self.vfs.close(file)); // which logs a failure
            }
            Ok(())
        });
    }

    /// Called once Windows does not need the file any more, which can be much later.
    const CLOSE_DEFINED: bool = true;
    fn close(&self, context: Context) {
        let _ = guarded("close a file", || {
            if let Open::File(file) = context.open()? {
                let _ = self.runtime.block_on(self.vfs.close(file));
            }
            Ok(())
        });
    }

    const READ_DEFINED: bool = true;
    fn read(&self, context: Context, buffer: &mut [u8], offset: u64) -> Result<usize, NTSTATUS> {
        guarded("read a file", || {
            let open = context.open()?;
            let read = self.vfs.read(open.file()?, offset, buffer.len());
            let data = self.run("read", &open.path(&self.vfs), read)?;
            if data.is_empty() && !buffer.is_empty() {
                return Err(STATUS_END_OF_FILE);
            }
            buffer[..data.len()].copy_from_slice(&data);
            Ok(data.len())
        })
    }

    const WRITE_DEFINED: bool = true;
    fn write(
        &self,
        context: Context,
        data: &[u8],
        mode: WriteMode,
    ) -> Result<(usize, FileInfo), NTSTATUS> {
        guarded("write to a file", || {
            let open = context.open()?;
            let position = match mode {
                WriteMode::Normal { offset } => Position::At(offset),
                WriteMode::ConstrainedIO { offset } => Position::Within(offset),
                WriteMode::WriteToEOF => Position::End,
            };
            let write = Vfs::write(&self.vfs, open.file()?, position, data);
            let written = self.run("write to", &open.path(&self.vfs), write)?;
            Ok((written, self.info(open)?))
        })
    }

    /// Uploads changes at once, for a program that wants to be sure. Unlike when it closes the file, it
    /// learns whether that succeeded.
    const FLUSH_DEFINED: bool = true;
    fn flush(&self, context: Context) -> Result<FileInfo, NTSTATUS> {
        guarded("flush a file", || {
            let Ok(open) = context.open() else {
                let root = StoragePath::root();
                self.run("flush", &root, self.vfs.sync_all())?;
                return Ok(FileInfo::default());
            };
            if let Open::File(file) = open {
                self.run("flush", &open.path(&self.vfs), self.vfs.sync(file))?;
            }
            self.info(open)
        })
    }

    const GET_FILE_INFO_DEFINED: bool = true;
    fn get_file_info(&self, context: Context) -> Result<FileInfo, NTSTATUS> {
        guarded("look at a file", || self.info(context.open()?))
    }

    /// Would change dates and attributes, which a storage does not let anybody do. Programs that copy a
    /// file take an error for a failed copy, so there is none.
    const SET_BASIC_INFO_DEFINED: bool = true;
    fn set_basic_info(
        &self,
        context: Context,
        _attributes: FileAttributes,
        _created: u64,
        _accessed: u64,
        _written: u64,
        _changed: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        self.get_file_info(context)
    }

    const SET_FILE_SIZE_DEFINED: bool = true;
    fn set_file_size(
        &self,
        context: Context,
        size: u64,
        is_allocation: bool,
    ) -> Result<FileInfo, NTSTATUS> {
        guarded("resize a file", || {
            let open = context.open()?;
            // To reserve more space than the file takes changes nothing about it. With less it is cut
            // off.
            if !is_allocation || size < self.info(open)?.file_size() {
                let resized = self.vfs.resize(open.file()?, size);
                self.run("resize", &open.path(&self.vfs), resized)?;
            }
            self.info(open)
        })
    }

    /// Asked before something is deleted, which `cleanup` then does.
    const CAN_DELETE_DEFINED: bool = true;
    fn can_delete(&self, context: Context, _path: &U16CStr) -> Result<(), NTSTATUS> {
        guarded("delete a file", || {
            let open = context.open()?;
            let path = open.path(&self.vfs);
            match open {
                Open::Directory { .. } if path.is_root() => Err(STATUS_ACCESS_DENIED),
                Open::Directory { .. } => self.run("delete", &path, self.vfs.check_empty(&path)),
                Open::File(_) => self.run("delete", &path, self.vfs.check_kept(&path)),
            }
        })
    }

    const RENAME_DEFINED: bool = true;
    fn rename(
        &self,
        context: Context,
        _path: &U16CStr,
        new_path: &U16CStr,
        replace: bool,
    ) -> Result<(), NTSTATUS> {
        guarded("rename a file", || {
            let from = context.open()?.path(&self.vfs);
            let to = storage_path(new_path)?;
            let renamed = self.vfs.rename_within(PATIENCE, &from, &to, replace);
            let now = self.run("rename", &from, renamed)?;
            self.moved(&from, &now);
            Ok(())
        })
    }

    const READ_DIRECTORY_DEFINED: bool = true;
    fn read_directory(
        &self,
        context: Context,
        marker: Option<&U16CStr>,
        mut add: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        guarded("list a directory", || {
            let open = context.open()?;
            let Open::Directory { entries, .. } = open else {
                return Err(STATUS_INVALID_PARAMETER);
            };
            // Windows reads a directory in several calls, each going on after the entry `marker`.
            if marker.is_none() {
                let fresh = Arc::new(self.entries(&open.path(&self.vfs))?);
                *lock(entries) = fresh;
            }
            let entries = lock(entries).clone();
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
    fn get_dir_info_by_name(&self, context: Context, name: &U16CStr) -> Result<FileInfo, NTSTATUS> {
        guarded("look for a file", || {
            let name = name.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
            let path = context
                .open()?
                .path(&self.vfs)
                .child(&names::from_windows(&name));
            self.stat("look for", &path.map_err(|_| STATUS_OBJECT_NAME_INVALID)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
