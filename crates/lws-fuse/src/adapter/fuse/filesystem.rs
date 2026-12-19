//! FUSE's callbacks.
//!
//! One thread receives the kernel's requests, and hands each to a task of its own, which answers it. So
//! a request that waits for the server does not keep others waiting. A panic, which is a bug, ends only
//! the task, and `fuser` answers for it with an I/O error.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use lws_fuse_core::vfs::{File, Info, Position, Vfs};
use lws_fuse_core::{Error, ErrorKind, Result, StoragePath};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use super::errno;
use super::inodes::{Inodes, Target};
use crate::adapter::log_failure;

/// How long the kernel may go without asking again about names and attributes.
const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;
/// The size to report, in blocks: LWS does not say how much space a storage has, and programs do not
/// write to a volume without any.
const BLOCKS: u64 = 1 << 40;
const FILES: u64 = 1 << 30;
/// The most bytes that a name can have.
const LONGEST: usize = 255;
/// No number is used for two files, so there are no generations to tell apart.
const ONLY: Generation = Generation(0);

/// Serves a storage to the kernel.
pub struct FileSystem {
    shared: Arc<Shared>,
    runtime: Handle,
    /// Dropped with the filesystem when its session ends, which tells those who wait for that.
    _session: watch::Sender<()>,
}

/// What the tasks work with.
struct Shared {
    vfs: Arc<Vfs>,
    /// The user and the group that everything belongs to.
    owner: Owner,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Open>>,
    next_handle: AtomicU64,
}

/// What a handle of the kernel stands for.
#[derive(Clone)]
enum Open {
    /// A file, and where to send what is to be read from it. That is done in the order in which the
    /// kernel asks, or reading ahead would be taken for going back and forth.
    File(Arc<File>, mpsc::UnboundedSender<Reading>),
    /// A directory, and what was in it when it was last read from the beginning.
    Directory(Arc<Mutex<Arc<Vec<Listed>>>>),
}

/// What the kernel wants to read.
struct Reading {
    offset: u64,
    size: u32,
    reply: ReplyData,
}

/// An entry of a directory.
struct Listed {
    number: u64,
    kind: FileType,
    name: String,
}

/// What the kernel is told about a file, and for how long that holds.
struct Answer {
    attributes: FileAttr,
    holds: Duration,
}

impl FileSystem {
    pub fn new(vfs: Arc<Vfs>, runtime: Handle, owner: Owner, session: watch::Sender<()>) -> Self {
        let shared = Shared {
            vfs,
            owner,
            inodes: Mutex::new(Inodes::new()),
            handles: Mutex::default(),
            next_handle: AtomicU64::new(1),
        };
        Self {
            shared: Arc::new(shared),
            runtime,
            _session: session,
        }
    }
}

fn kind(directory: bool) -> FileType {
    if directory {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

impl Shared {
    fn inodes(&self) -> MutexGuard<'_, Inodes> {
        self.inodes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Open>> {
        self.handles.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new_handle(&self, open: Open) -> FileHandle {
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(handle, open);
        FileHandle(handle)
    }

    fn file(&self, handle: FileHandle) -> Result<Arc<File>, Errno> {
        match self.handles().get(&handle.0) {
            Some(Open::File(file, _)) => Ok(file.clone()),
            _ => Err(Errno::EBADF),
        }
    }

    /// What `number` stands for, or rather `handle`, where the kernel has one.
    fn target(&self, number: INodeNo, handle: Option<FileHandle>) -> Result<Target, Errno> {
        match handle.map(|handle| self.file(handle)) {
            Some(Ok(file)) => Ok(Target::Open(file)),
            _ => self.inodes().target(number.0).ok_or(Errno::ENOENT),
        }
    }

    /// The path of `name` in the directory `parent`. A name that is not UTF-8 is a `foreign` one.
    fn child(&self, parent: INodeNo, name: &OsStr, foreign: Errno) -> Result<StoragePath, Errno> {
        let name = name.to_str().ok_or(foreign)?;
        let path = self.inodes().child(parent.0, name).ok_or(Errno::ENOENT)?;
        path.map_err(|_| Errno::EINVAL)
    }

    fn answer(&self, number: u64, info: &Info) -> Answer {
        let (perm, nlink) = if info.directory {
            (0o755, 2)
        } else {
            (0o644, 1)
        };
        let attributes = FileAttr {
            ino: INodeNo(number),
            size: info.size,
            blocks: info.size.div_ceil(512),
            atime: info.modified,
            mtime: info.modified,
            ctime: info.modified,
            crtime: info.modified,
            kind: kind(info.directory),
            perm,
            nlink,
            uid: self.owner.uid,
            gid: self.owner.gid,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        };
        // Once it is uploaded, a file has the date that the server gives it. A program that looks
        // again must not take that for another change.
        let holds = if info.local { Duration::ZERO } else { TTL };
        Answer { attributes, holds }
    }

    /// Notes that the kernel is told the number of what is at `path`.
    fn introduce(&self, path: &StoragePath, info: &Info) -> Answer {
        let number = self.inodes().look_up(path, info.directory);
        self.answer(number, info)
    }

    async fn look_up(&self, parent: INodeNo, name: &OsStr) -> Result<Answer, Errno> {
        let path = self.child(parent, name, Errno::ENOENT)?;
        let info = self.vfs.stat(&path).await;
        let info = info.map_err(failed("look up", &path))?;
        Ok(self.introduce(&path, &info))
    }

    async fn look_at(&self, number: INodeNo, handle: Option<FileHandle>) -> Result<Answer, Errno> {
        let (path, info) = match self.target(number, handle)? {
            Target::Open(file) => (file.path(), self.vfs.info(&file).await),
            Target::Path(path) => {
                let info = self.vfs.stat(&path).await;
                (path, info)
            }
        };
        let info = info.map_err(failed("look at", &path))?;
        Ok(self.answer(number.0, &info))
    }

    async fn resize(
        &self,
        number: INodeNo,
        handle: Option<FileHandle>,
        size: u64,
    ) -> Result<(), Errno> {
        let (path, resized) = match self.target(number, handle)? {
            Target::Open(file) => (file.path(), self.vfs.resize(&file, size).await),
            Target::Path(path) => {
                let resized = self.vfs.truncate(&path, size).await;
                (path, resized)
            }
        };
        resized.map_err(failed("resize", &path))
    }

    /// Opens the file `number`. The flags say whether it is to be cleared, too.
    async fn open(&self, number: INodeNo, flags: i32) -> Result<FileHandle, Errno> {
        let Target::Path(path) = self.target(number, None)? else {
            return Err(Errno::ENOENT); // deleted, though another program still has it open
        };
        let file = self.vfs.open(path);
        self.opened(number.0, file, flags).await
    }

    async fn opened(&self, number: u64, file: File, flags: i32) -> Result<FileHandle, Errno> {
        let file = Arc::new(file);
        if flags & libc::O_TRUNC != 0 {
            if let Err(e) = self.vfs.resize(&file, 0).await {
                let e = failed("clear", &file.path())(e);
                let _ = self.vfs.close(&file).await;
                return Err(e);
            }
        }
        self.inodes().opened(number, &file);
        let (readings, mut asked) = mpsc::unbounded_channel::<Reading>();
        let (vfs, read) = (self.vfs.clone(), file.clone());
        // Ends when the handle is released, and the sender with it.
        tokio::spawn(async move {
            while let Some(reading) = asked.recv().await {
                let data = vfs.read(&read, reading.offset, reading.size as usize);
                match data.await {
                    Ok(data) => reading.reply.data(&data),
                    Err(e) => reading.reply.error(failed("read", &read.path())(e)),
                }
            }
        });
        Ok(self.new_handle(Open::File(file, readings)))
    }

    async fn create(
        &self,
        parent: INodeNo,
        name: &OsStr,
        flags: i32,
    ) -> Result<(Answer, FileHandle), Errno> {
        let path = self.child(parent, name, Errno::EILSEQ)?;
        let file = match self.vfs.create(path.clone()).await {
            // Somebody else was faster, which matters only to a program that asked to be told.
            Err(e) if e.kind() == ErrorKind::Exists && flags & libc::O_EXCL == 0 => {
                let there = self.vfs.stat(&path).await;
                if there.map_err(failed("create", &path))?.directory {
                    return Err(Errno::EISDIR);
                }
                self.vfs.open(path.clone())
            }
            created => created.map_err(failed("create", &path))?,
        };
        let info = match self.vfs.info(&file).await {
            Ok(info) => info,
            Err(e) => {
                let _ = self.vfs.close(&file).await;
                return Err(failed("create", &path)(e));
            }
        };
        let answer = self.introduce(&path, &info);
        let handle = self.opened(answer.attributes.ino.0, file, flags).await?;
        Ok((answer, handle))
    }

    async fn create_dir(&self, parent: INodeNo, name: &OsStr) -> Result<Answer, Errno> {
        let path = self.child(parent, name, Errno::EILSEQ)?;
        let created = self.vfs.create_dir(&path).await;
        let path = created.map_err(failed("create", &path))?;
        let info = self.vfs.stat(&path).await;
        let info = info.map_err(failed("create", &path))?;
        Ok(self.introduce(&path, &info))
    }

    async fn remove(&self, parent: INodeNo, name: &OsStr, directory: bool) -> Result<(), Errno> {
        let path = self.child(parent, name, Errno::ENOENT)?;
        let removed = if directory {
            self.vfs.remove_dir(&path).await
        } else {
            self.vfs.remove_file(&path).await
        };
        removed.map_err(failed("delete", &path))?;
        self.inodes().deleted(&path);
        Ok(())
    }

    async fn rename(
        &self,
        from: (INodeNo, &OsStr),
        to: (INodeNo, &OsStr),
        replace: bool,
    ) -> Result<(), Errno> {
        let from = self.child(from.0, from.1, Errno::ENOENT)?;
        let to = self.child(to.0, to.1, Errno::EILSEQ)?;
        let renamed = self.vfs.rename(&from, &to, replace).await;
        let now = renamed.map_err(failed("rename", &from))?;
        self.inodes().renamed(&from, &now);
        Ok(())
    }

    async fn write(
        &self,
        handle: FileHandle,
        position: Position,
        data: &[u8],
    ) -> Result<u32, Errno> {
        let file = self.file(handle)?;
        let written = self.vfs.write(&file, position, data).await;
        let written = written.map_err(failed("write to", &file.path()))?;
        Ok(u32::try_from(written).unwrap_or(u32::MAX))
    }

    /// Uploads the changes to a file. The server can give a new file another name.
    async fn upload(&self, number: INodeNo, handle: FileHandle, all: bool) -> Result<(), Errno> {
        let file = self.file(handle)?;
        let uploaded = if all {
            self.vfs.sync(&file).await
        } else {
            self.vfs.flush(&file).await
        };
        self.inodes().moved(number.0, &file.path());
        uploaded.map_err(failed("upload", &file.path()))
    }

    async fn close(&self, number: INodeNo, handle: FileHandle) {
        let open = self.handles().remove(&handle.0);
        if let Some(Open::File(file, _)) = open {
            let _ = self.vfs.close(&file).await; // which logs a failure
            self.inodes().moved(number.0, &file.path());
        }
    }

    /// The entries of the directory `number` from `offset` on.
    async fn list(
        &self,
        number: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: &mut ReplyDirectory,
    ) -> Result<(), Errno> {
        let Some(Open::Directory(entries)) = self.handles().get(&handle.0).cloned() else {
            return Err(Errno::EBADF);
        };
        if offset == 0 {
            let fresh = Arc::new(self.entries(number).await?);
            *entries.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
        }
        let entries = entries.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        for (i, entry) in entries.iter().enumerate().skip(offset) {
            let next = i as u64 + 1;
            if reply.add(INodeNo(entry.number), next, entry.kind, &entry.name) {
                break; // the rest with the next request
            }
        }
        Ok(())
    }

    async fn entries(&self, number: INodeNo) -> Result<Vec<Listed>, Errno> {
        let Target::Path(path) = self.target(number, None)? else {
            return Err(Errno::ENOTDIR);
        };
        let found = self.vfs.read_dir(&path).await;
        let found = found.map_err(failed("list", &path))?;
        let inodes = self.inodes();
        let parent = path.split().map_or(path.clone(), |(parent, _)| parent);
        let listed = |name: &str, path: &StoragePath, directory| Listed {
            number: inodes.number(path, directory),
            kind: kind(directory),
            name: name.to_owned(),
        };
        let mut entries = vec![listed(".", &path, true), listed("..", &parent, true)];
        for entry in found {
            match path.child(&entry.name) {
                Ok(child) if entry.name.len() <= LONGEST => {
                    entries.push(listed(&entry.name, &child, entry.info.directory));
                }
                // With a name that is much longer, the kernel would reject all of the directory.
                _ => tracing::debug!("{path} has a name too long for this system: {}", entry.name),
            }
        }
        Ok(entries)
    }
}

/// Logs a failure, and turns it into the errno that the program sees.
fn failed<'a>(operation: &'a str, path: &StoragePath) -> impl Fn(Error) -> Errno + use<'a> {
    let path = path.to_string();
    move |e| {
        log_failure(operation, &path, &e);
        errno(e.kind())
    }
}

fn done(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

fn entry(reply: ReplyEntry, result: Result<Answer, Errno>) {
    match result {
        Ok(a) => reply.entry_with_ttls(&a.holds, &TTL, &a.attributes, ONLY),
        Err(e) => reply.error(e),
    }
}

fn attributes(reply: ReplyAttr, result: Result<Answer, Errno>) {
    match result {
        Ok(a) => reply.attr(&a.holds, &a.attributes),
        Err(e) => reply.error(e),
    }
}

impl Filesystem for FileSystem {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        for wanted in [
            // Clears a file as part of opening it, and not as if another program did.
            InitFlags::FUSE_ATOMIC_O_TRUNC,
            // Reads a file again that has been changed on the server.
            InitFlags::FUSE_AUTO_INVAL_DATA,
        ] {
            if config.add_capabilities(wanted).is_err() {
                tracing::debug!("The kernel does not support {wanted:?}"); // it works without
            }
        }
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            entry(reply, shared.look_up(parent, &name).await);
        });
    }

    fn forget(&self, _: &Request, number: INodeNo, lookups: u64) {
        self.shared.inodes().forget(number.0, lookups);
    }

    fn getattr(&self, _: &Request, number: INodeNo, handle: Option<FileHandle>, reply: ReplyAttr) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            attributes(reply, shared.look_at(number, handle).await);
        });
    }

    /// Only the size can be changed. Dates, owners and permissions are up to the server; an error would
    /// look like a failed copy to many programs.
    fn setattr(
        &self,
        _: &Request,
        number: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        handle: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            if let Some(size) = size {
                if let Err(e) = shared.resize(number, handle, size).await {
                    return reply.error(e);
                }
            }
            attributes(reply, shared.look_at(number, handle).await);
        });
    }

    /// Creates a file without opening it. There are no devices or pipes in a storage.
    fn mknod(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(Errno::EPERM);
        }
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            let created = shared.create(parent, &name, libc::O_EXCL).await;
            if let Ok((answer, handle)) = &created {
                shared.close(answer.attributes.ino, *handle).await;
            }
            entry(reply, created.map(|(answer, _)| answer));
        });
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            entry(reply, shared.create_dir(parent, &name).await);
        });
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            done(reply, shared.remove(parent, &name, false).await);
        });
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            done(reply, shared.remove(parent, &name, true).await);
        });
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.bits() & !NO_REPLACE != 0 {
            return reply.error(Errno::EINVAL); // to exchange two files, for one
        }
        let replace = flags.bits() & NO_REPLACE == 0;
        let (shared, name, new_name) = (self.shared.clone(), name.to_owned(), new_name.to_owned());
        self.runtime.spawn(async move {
            let renamed = shared.rename((parent, &name), (new_parent, &new_name), replace);
            done(reply, renamed.await);
        });
    }

    fn open(
        &self,
        _: &Request,
        number: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            match shared.open(number, flags.0).await {
                Ok(handle) => reply.opened(handle, FopenFlags::empty()),
                Err(e) => reply.error(e),
            }
        });
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let (shared, name) = (self.shared.clone(), name.to_owned());
        self.runtime.spawn(async move {
            match shared.create(parent, &name, flags).await {
                Ok((a, handle)) => {
                    let flags = FopenFlags::empty();
                    reply.created_with_ttls(&a.holds, &TTL, &a.attributes, ONLY, handle, flags);
                }
                Err(e) => reply.error(e),
            }
        });
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let reading = Reading {
            offset,
            size,
            reply,
        };
        match self.shared.handles().get(&handle.0) {
            Some(Open::File(_, readings)) => {
                let _ = readings.send(reading); // an error is answered as the reply is dropped
            }
            _ => reading.reply.error(Errno::EBADF),
        }
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        // The kernel takes the offset for an appended piece from the size it knows, which can be an
        // old one. (It does not call it appended when it writes back what was changed in memory.)
        let position = if flags.0 & libc::O_APPEND != 0 {
            Position::End
        } else {
            Position::At(offset)
        };
        let (shared, data) = (self.shared.clone(), data.to_vec());
        self.runtime.spawn(async move {
            match shared.write(handle, position, &data).await {
                Ok(written) => reply.written(written),
                Err(e) => reply.error(e),
            }
        });
    }

    /// Called whenever a program closes the file, which learns from it whether the upload succeeded.
    fn flush(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            done(reply, shared.upload(number, handle, false).await);
        });
    }

    fn fsync(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            done(reply, shared.upload(number, handle, true).await);
        });
    }

    /// Called once when nothing uses the handle any more. No program waits for it.
    fn release(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            shared.close(number, handle).await;
            reply.ok();
        });
    }

    /// Reserves space for a file, which makes it longer unless it was asked not to.
    fn fallocate(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        if mode & !KEEP_SIZE != 0 {
            return reply.error(Errno::EOPNOTSUPP); // to make holes, and the like
        }
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            let end = offset.saturating_add(length);
            let grown = match shared.look_at(number, Some(handle)).await {
                Ok(a) if mode == 0 && a.attributes.size < end => {
                    shared.resize(number, Some(handle), end).await
                }
                looked => looked.map(drop),
            };
            done(reply, grown);
        });
    }

    fn opendir(&self, _: &Request, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let handle = self.shared.new_handle(Open::Directory(Arc::default()));
        reply.opened(handle, FopenFlags::empty());
    }

    fn readdir(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            match shared.list(number, handle, offset, &mut reply).await {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    fn releasedir(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.shared.handles().remove(&handle.0);
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let longest = LONGEST as u32;
        reply.statfs(BLOCKS, BLOCKS, BLOCKS, FILES, FILES, BLOCK, longest, BLOCK);
    }
}

/// The flag of `rename` not to replace a file, and the one of `fallocate` not to make it longer.
#[cfg(target_os = "linux")]
const NO_REPLACE: u32 = libc::RENAME_NOREPLACE;
#[cfg(target_os = "linux")]
const KEEP_SIZE: i32 = libc::FALLOC_FL_KEEP_SIZE;
#[cfg(target_os = "macos")]
const NO_REPLACE: u32 = libc::RENAME_EXCL;
#[cfg(target_os = "macos")]
const KEEP_SIZE: i32 = 0;
