//! A storage mounted without an operating system, for the tests of the filesystem.

#![allow(dead_code, reason = "each test program uses another part of it")]

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use lws_client::Url;
use lws_client::auth::{Authenticator, BoxFuture, RequestParts, ResponseParts};
use lws_fuse_core::storage::{self, Storage};
use lws_fuse_core::vfs::{File, Options, Position, Vfs};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::MockServer;
use tempfile::TempDir;

pub const MOMENT: Duration = Duration::from_millis(100);
pub const LONG: Duration = Duration::from_secs(3600);
pub const PATIENCE: Duration = Duration::from_secs(10);

pub fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

/// A mounted storage, with its local files in a directory of its own.
pub struct Mounted {
    pub vfs: Arc<Vfs>,
    pub local: TempDir,
}

impl Deref for Mounted {
    type Target = Arc<Vfs>;

    fn deref(&self) -> &Arc<Vfs> {
        &self.vfs
    }
}

impl Mounted {
    /// Empty files wait for a moment. Failed uploads are not tried again by themselves in time.
    pub fn of(server: &MockServer) -> Self {
        Self::with(server, MOMENT, LONG)
    }

    pub fn with(server: &MockServer, empty_delay: Duration, retry_delay: Duration) -> Self {
        Self::but(server, |options| {
            (options.empty_delay, options.retry_delay) = (empty_delay, retry_delay);
        })
    }

    /// As [`of`](Self::of), but for this `change` to the options.
    pub fn but(server: &MockServer, change: impl FnOnce(&mut Options)) -> Self {
        let local = tempfile::tempdir().unwrap();
        std::fs::create_dir(local.path().join("spool")).unwrap();
        let mut options = Options {
            spool: local.path().join("spool"),
            recovery: local.path().join("recovery"),
            started: Some(UNIX_EPOCH),
            empty_delay: MOMENT,
            partial_from: 8 << 20,
            retry_delay: LONG,
            lose_rules: false,
            save_time: LONG,
        };
        change(&mut options);
        Self::at(&server.root(), local, options)
    }

    /// The storage at `root`, mounted with these `options`, which can refer to the directory `local`.
    pub fn at(root: &str, local: TempDir, options: Options) -> Self {
        let quick = storage::Options {
            backoff: Duration::from_millis(10),
            ..storage::Options::default()
        };
        let root = Url::parse(root).unwrap();
        let storage = Storage::at(root, None, quick).unwrap();
        Self {
            vfs: Vfs::new(storage, options).unwrap(),
            local,
        }
    }

    pub async fn write(&self, file: &File, content: &str) {
        let written = self.vfs.write(file, Position::End, content.as_bytes());
        assert_eq!(written.await.unwrap(), content.len());
    }

    /// Creates a file with this content, and closes it.
    pub async fn save_new(&self, p: &str, content: &str) -> Result<()> {
        let file = self.create(path(p)).await.unwrap();
        self.write(&file, content).await;
        self.close(&file).await
    }

    /// Replaces the content of a file as an editor does it, and closes it.
    pub async fn save(&self, p: &str, content: &str) -> Result<()> {
        let file = self.open(path(p));
        self.resize(&file, 0).await.unwrap();
        self.write(&file, content).await;
        self.close(&file).await
    }

    pub async fn text(&self, file: &File) -> String {
        let content = self.vfs.read(file, 0, 4096).await.unwrap();
        String::from_utf8(content).unwrap()
    }

    /// What a program reads that opens the file now.
    pub async fn shown(&self, p: &str) -> String {
        let file = self.open(path(p));
        let text = self.text(&file).await;
        self.close(&file).await.unwrap();
        text
    }

    pub async fn names(&self, directory: &str) -> Vec<String> {
        let entries = self.read_dir(&path(directory)).await.unwrap();
        entries.into_iter().map(|e| e.name).collect()
    }

    pub async fn size(&self, p: &str) -> Option<u64> {
        match self.stat(&path(p)).await {
            Ok(info) => Some(info.size),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => panic!("{e}"),
        }
    }

    /// The content of the copies in the recovery directory, in the order in which they were made.
    pub fn saved(&self) -> Vec<String> {
        let Ok(saved) = std::fs::read_dir(self.local.path().join("recovery")) else {
            return Vec::new();
        };
        let saved = saved.map(|f| f.unwrap().path());
        // One that is still being written gets its name, and leaves this one, once it is complete.
        let complete = saved.filter(|f| f.extension() != Some(std::ffi::OsStr::new("part")));
        let mut saved: Vec<PathBuf> = complete.filter(|f| f.is_file()).collect();
        saved.sort_by_key(|f| std::fs::metadata(f).unwrap().modified().unwrap());
        let read = |f: &PathBuf| std::fs::read_to_string(f).unwrap();
        saved.iter().map(read).collect()
    }

    /// How many local copies there are.
    pub fn copies(&self) -> usize {
        let spool = std::fs::read_dir(self.local.path().join("spool")).unwrap();
        let spool = spool.map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count());
        spool.sum()
    }
}

/// Numbers that look random, but are the same each time (xorshift64).
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    pub fn bytes(&mut self, length: u64) -> Vec<u8> {
        (0..length).map(|_| self.below(256) as u8).collect()
    }
}

/// Writes to a list of bytes as to a file.
pub fn put(content: &mut Vec<u8>, at: u64, data: &[u8]) {
    let (from, to) = (at as usize, at as usize + data.len());
    content.resize(content.len().max(to), 0);
    content[from..to].copy_from_slice(data);
}

/// Writes to a file, as a program does that only writes to the places that it changes.
pub async fn write(vfs: &Vfs, file: &File, at: u64, data: &[u8]) {
    let written = vfs.write(file, Position::At(at), data).await;
    assert_eq!(written.unwrap(), data.len());
}

/// Has another token, `second`, when the server refuses the first one.
pub struct Renewed(Mutex<&'static str>);

impl From<&'static str> for Renewed {
    fn from(token: &'static str) -> Self {
        Self(Mutex::new(token))
    }
}

impl Authenticator for Renewed {
    fn authorize<'a>(
        &'a self,
        request: &'a mut RequestParts,
    ) -> BoxFuture<'a, lws_client::Result<()>> {
        Box::pin(async {
            let token = format!("Bearer {}", self.0.lock().unwrap());
            request
                .headers
                .insert("authorization", token.parse().unwrap());
            Ok(())
        })
    }

    fn handle_challenge<'a>(
        &'a self,
        _: &'a RequestParts,
        _: &'a ResponseParts,
    ) -> BoxFuture<'a, lws_client::Result<bool>> {
        Box::pin(async {
            *self.0.lock().unwrap() = "second";
            Ok(true)
        })
    }
}

pub fn kind(result: Result<()>) -> Option<ErrorKind> {
    result.err().map(|e| e.kind())
}

/// Waits until the server has this content at `url`.
pub async fn arrives(server: &MockServer, url: &str, content: &str) {
    let started = Instant::now();
    while server.text(url).as_deref() != Some(content) {
        assert!(started.elapsed() < PATIENCE, "{:?}", server.text(url));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Waits until a request of this kind has reached the server.
pub async fn requested(server: &MockServer, request: &str) {
    let started = Instant::now();
    while server.count(request) == 0 {
        assert!(started.elapsed() < PATIENCE, "{:?}", server.requests());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
