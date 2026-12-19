//! Changing files through the filesystem, against the mock LWS server and without an operating system.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use lws_client::Url;
use lws_fuse_core::storage::{self, Storage};
use lws_fuse_core::vfs::{File, Options, Position, Vfs};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::{Failure, MockServer, ROOT};
use tempfile::TempDir;

const MOMENT: Duration = Duration::from_millis(100);
const LONG: Duration = Duration::from_secs(3600);
const PATIENCE: Duration = Duration::from_secs(10);

fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

/// A mounted storage, with its local files in a directory of its own.
struct Mounted {
    vfs: Arc<Vfs>,
    local: TempDir,
}

impl Deref for Mounted {
    type Target = Arc<Vfs>;

    fn deref(&self) -> &Arc<Vfs> {
        &self.vfs
    }
}

impl Mounted {
    /// Empty files wait for a moment. Failed uploads are not tried again by themselves in time.
    fn of(server: &MockServer) -> Self {
        Self::with(server, MOMENT, LONG)
    }

    fn with(server: &MockServer, empty_delay: Duration, retry_delay: Duration) -> Self {
        let local = tempfile::tempdir().unwrap();
        let spool = local.path().join("spool");
        std::fs::create_dir(&spool).unwrap();
        let options = Options {
            spool,
            recovery: local.path().join("recovery"),
            empty_delay,
            retry_delay,
        };
        let quick = storage::Options {
            backoff: Duration::from_millis(10),
            ..storage::Options::default()
        };
        let root = Url::parse(&server.root()).unwrap();
        let storage = Storage::at(root, None, quick).unwrap();
        Self {
            vfs: Vfs::new(storage, options).unwrap(),
            local,
        }
    }

    async fn write(&self, file: &File, content: &str) {
        let written = self.vfs.write(file, Position::End, content.as_bytes());
        assert_eq!(written.await.unwrap(), content.len());
    }

    /// Creates a file with this content, and closes it.
    async fn save_new(&self, p: &str, content: &str) -> Result<()> {
        let file = self.create(path(p)).await.unwrap();
        self.write(&file, content).await;
        self.close(&file).await
    }

    /// Replaces the content of a file as an editor does it, and closes it.
    async fn save(&self, p: &str, content: &str) -> Result<()> {
        let file = self.open(path(p));
        self.resize(&file, 0).await.unwrap();
        self.write(&file, content).await;
        self.close(&file).await
    }

    async fn text(&self, file: &File) -> String {
        let content = self.vfs.read(file, 0, 4096).await.unwrap();
        String::from_utf8(content).unwrap()
    }

    /// What a program reads that opens the file now.
    async fn shown(&self, p: &str) -> String {
        let file = self.open(path(p));
        let text = self.text(&file).await;
        self.close(&file).await.unwrap();
        text
    }

    async fn names(&self, directory: &str) -> Vec<String> {
        let entries = self.read_dir(&path(directory)).await.unwrap();
        entries.into_iter().map(|e| e.name).collect()
    }

    async fn size(&self, p: &str) -> Option<u64> {
        match self.stat(&path(p)).await {
            Ok(info) => Some(info.size),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => panic!("{e}"),
        }
    }

    /// The content of the copies in the recovery directory, in the order in which they were made.
    fn saved(&self) -> Vec<String> {
        let Ok(saved) = std::fs::read_dir(self.local.path().join("recovery")) else {
            return Vec::new();
        };
        let mut saved: Vec<PathBuf> = saved.map(|f| f.unwrap().path()).collect();
        saved.sort_by_key(|f| std::fs::metadata(f).unwrap().modified().unwrap());
        let read = |f: &PathBuf| std::fs::read_to_string(f).unwrap();
        saved.iter().map(read).collect()
    }

    /// How many local copies there are.
    fn copies(&self) -> usize {
        let spool = std::fs::read_dir(self.local.path().join("spool")).unwrap();
        let spool = spool.map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count());
        spool.sum()
    }
}

fn kind(result: Result<()>) -> Option<ErrorKind> {
    result.err().map(|e| e.kind())
}

/// Waits until the server has this content at `url`.
async fn arrives(server: &MockServer, url: &str, content: &str) {
    let started = Instant::now();
    while server.text(url).as_deref() != Some(content) {
        assert!(started.elapsed() < PATIENCE, "{:?}", server.text(url));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Waits until a request of this kind has reached the server.
async fn requested(server: &MockServer, request: &str) {
    let started = Instant::now();
    while server.count(request) == 0 {
        assert!(started.elapsed() < PATIENCE, "{:?}", server.requests());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------- saving

#[tokio::test]
async fn a_new_file_is_uploaded_when_it_is_closed() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/data.ttl")).await.unwrap();
    vfs.write(&file, "<a> <b> ").await;
    vfs.write(&file, "<c> .").await;
    assert!(!server.exists("/alice/data.ttl"));
    assert_eq!(vfs.copies(), 1);
    vfs.close(&file).await.unwrap();

    assert_eq!(
        server.text("/alice/data.ttl").as_deref(),
        Some("<a> <b> <c> .")
    );
    let media_type = server.media_type("/alice/data.ttl");
    assert_eq!(media_type.as_deref(), Some("text/turtle"), "by its name");
    assert_eq!(server.requests(), ["GET /alice/", "POST /alice/"]);
    assert!(vfs.saved().is_empty());
    drop(file);
    assert_eq!(vfs.copies(), 0);
    let spool = vfs.local.path().join("spool");
    drop(vfs.vfs);
    assert_eq!(std::fs::read_dir(spool).unwrap().count(), 0);
}

#[tokio::test]
async fn a_change_begins_with_what_the_server_has() {
    let server = MockServer::start().await;
    server.put_file("/alice/h.txt", "hello world");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/h.txt"));
    let mut written = 0;
    for (offset, data) in [(0, "J"), (6, "W")] {
        let write = vfs.vfs.write(&file, Position::At(offset), data.as_bytes());
        written += write.await.unwrap();
    }
    assert_eq!(written, 2);
    assert_eq!(vfs.info(&file).await.unwrap().size, 11);
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/h.txt").as_deref(), Some("Jello World"));
    assert_eq!(server.count("GET /alice/h.txt"), 1);
    assert_eq!(server.uploads("/alice/h.txt"), 1);
    assert_eq!(vfs.shown("/h.txt").await, "Jello World");
}

#[tokio::test]
async fn a_file_that_is_cleared_first_is_not_downloaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/big.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.save("/big.txt", "new").await.unwrap();
    assert_eq!(server.text("/alice/big.txt").as_deref(), Some("new"));
    assert_eq!(server.count("GET /alice/big.txt"), 0);
    assert_eq!(server.uploads("/alice/big.txt"), 1);
}

#[tokio::test]
async fn a_file_that_is_only_read_is_not_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.set(|s| s.ignore_range = true); // so that there is a copy
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    for _ in 0..2 {
        assert_eq!(vfs.text(&file).await, "a");
    }
    vfs.close(&file).await.unwrap();
    let before = server.requests().len();
    let file = vfs.open(path("/a.txt"));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.requests().len(), before, "opening costs nothing");
    assert_eq!(server.uploads("/alice/a.txt"), 0);
}

#[tokio::test]
async fn the_servers_media_type_is_kept() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    // Only the file itself has the whole of it. The listing leaves out any parameters.
    let whole = "text/markdown; charset=iso-8859-1";
    server.add_file("/alice/changed.txt", ROOT, "x", whole);
    for name in ["known.txt", "unknown.txt"] {
        server.add_file(&format!("/alice/{name}"), ROOT, "x", "text/markdown");
    }
    let file = vfs.open(path("/changed.txt"));
    vfs.write(&file, "y").await;
    vfs.close(&file).await.unwrap();
    vfs.stat(&path("/known.txt")).await.unwrap();
    vfs.save("/known.txt", "y").await.unwrap();
    vfs.save("/unknown.txt", "y").await.unwrap();
    for (name, expected) in [
        ("changed.txt", whole),
        ("known.txt", "text/markdown"),
        ("unknown.txt", "text/markdown"),
    ] {
        let url = format!("/alice/{name}");
        assert_eq!(server.uploads(&url), 1, "{name}");
        assert_eq!(server.media_type(&url).as_deref(), Some(expected), "{name}");
    }
}

#[tokio::test]
async fn a_file_can_be_saved_several_times_while_it_is_open() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    for etags in [true, false] {
        server.set(|s| s.etag_on_writes = etags);
        let name = format!("/s{etags}.txt");
        let url = format!("/alice/s{etags}.txt");
        let file = vfs.create(path(&name)).await.unwrap();
        for text in ["one", " two", " three"] {
            vfs.write(&file, text).await;
            vfs.sync(&file).await.unwrap();
            vfs.sync(&file).await.unwrap(); // nothing new
        }
        assert_eq!(server.text(&url).as_deref(), Some("one two three"));
        assert_eq!(server.uploads(&url), 3);

        server.put_file(&url, "theirs");
        vfs.write(&file, "!").await;
        assert_eq!(kind(vfs.sync(&file).await), Some(ErrorKind::Changed));
        assert_eq!(server.text(&url).as_deref(), Some("theirs"));
        assert_eq!(vfs.text(&file).await, "one two three!", "still there");
    }
}

#[tokio::test]
async fn a_change_during_an_upload_is_uploaded_next() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "first").await;
    server.set(|s| s.delay = Duration::from_millis(300));
    let upload = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.sync(&file).await }
    });
    requested(&server, "POST /alice/").await;
    vfs.write(&file, " and second").await;
    assert_eq!(vfs.text(&file).await, "first and second", "without waiting");
    assert!(!upload.is_finished());
    upload.await.unwrap().unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("first"));
    vfs.close(&file).await.unwrap();
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("first and second"));
    assert_eq!(server.uploads("/alice/f.txt"), 2);
}

/// What a program has not finished writing yet is not for others to see.
#[tokio::test]
async fn closing_a_file_does_not_upload_what_the_next_program_writes() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let first = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&first, "whole").await;
    server.set(|s| s.delay = Duration::from_millis(300));
    let task = |work: &'static str| {
        let (vfs, first) = (vfs.vfs.clone(), first.clone());
        tokio::spawn(async move {
            match work {
                "save" => vfs.sync(&first).await,
                _ => vfs.close(&first).await,
            }
        })
    };
    let saving = task("save");
    requested(&server, "POST /alice/").await;
    let closing = task("close"); // which has to wait for that
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = vfs.open(path("/f.txt"));
    vfs.write(&second, " and a ha").await;
    saving.await.unwrap().unwrap();
    closing.await.unwrap().unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("whole"));
    vfs.write(&second, "lf").await;
    vfs.close(&second).await.unwrap();
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("whole and a half"));
    assert_eq!(server.uploads("/alice/f.txt"), 2);
}

/// Writes to a file mapped into memory can come after the program has closed it.
#[tokio::test]
async fn what_is_written_after_the_file_was_closed_is_uploaded_too() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&file, "early").await;
    vfs.close(&file).await.unwrap();
    vfs.write(&file, ", late").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("early, late"));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.uploads("/alice/f.txt"), 2);

    vfs.write(&file, ", last").await;
    assert_eq!(vfs.size("/f.txt").await, Some(17));
    vfs.shut_down().await; // without closing it again
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("early, late, last"));
}

#[tokio::test]
async fn a_file_opened_again_begins_with_what_the_server_has() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/r.txt", "v1").await.unwrap();
    server.put_file("/alice/r.txt", "changed elsewhere");
    assert_eq!(vfs.shown("/r.txt").await, "changed elsewhere");
}

// ---------------------------------------------------------------------- empty files

/// Many programs save a file by clearing it, closing it, and opening it again.
#[tokio::test]
async fn a_file_cleared_before_it_is_written_is_uploaded_once() {
    let server = MockServer::start().await;
    server.put_file("/alice/t.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/t.txt"), 0).await.unwrap();
    assert_eq!(vfs.size("/t.txt").await, Some(0));
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("old content"));

    let file = vfs.open(path("/t.txt"));
    vfs.write(&file, "new").await;
    tokio::time::sleep(MOMENT * 3).await;
    assert_eq!(server.uploads("/alice/t.txt"), 0, "not while it is written");
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("new"));
    tokio::time::sleep(MOMENT * 2).await;
    assert_eq!(server.uploads("/alice/t.txt"), 1);
    assert_eq!(server.count("GET /alice/t.txt"), 0);
}

/// A shell opens a file, makes a copy of the handle for the command, and closes the first. Linux reports
/// that, but the file is still open, and the command can take its time.
#[tokio::test]
async fn an_empty_file_waits_for_who_has_it_open() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/f.txt")).await.unwrap();
    vfs.flush(&file).await.unwrap();
    tokio::time::sleep(MOMENT * 3).await;
    assert_eq!(server.count_method("POST"), 0);
    vfs.write(&file, "x").await;
    vfs.flush(&file).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(server.uploads("/alice/f.txt"), 1);
}

/// On Linux several programs can share a handle, and each closes it.
#[tokio::test]
async fn whoever_closes_a_file_learns_whether_it_was_uploaded() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "x").await;
    server.set(|s| {
        s.delay = Duration::from_millis(200);
        s.write_status = Some(403);
    });
    let other = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.flush(&file).await }
    });
    requested(&server, "POST /alice/").await;
    // While that is under way, it cannot be known.
    let flushed = vfs.flush(&file).await;
    assert_eq!(kind(flushed), Some(ErrorKind::Forbidden));
    assert_eq!(kind(other.await.unwrap()), Some(ErrorKind::Forbidden));
    server.set(|s| s.write_status = None);
    vfs.flush(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("x"));
    vfs.close(&file).await.unwrap();
}

/// As the log of a build, which each command writes to, and closes when it ends.
#[tokio::test]
async fn a_file_that_is_closed_all_the_time_is_not_uploaded_each_time() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/build.log")).await.unwrap();
    let mut log = String::new();
    for i in 0..200 {
        let line = format!("command {i}\n");
        vfs.write(&file, &line).await;
        vfs.flush(&file).await.unwrap();
        log += &line;
    }
    let uploads = server.uploads("/alice/build.log");
    assert!(uploads <= 4, "{uploads}");
    vfs.close(&file).await.unwrap();
    assert!(server.text("/alice/build.log").unwrap() == log);
}

#[tokio::test]
async fn a_file_that_stays_empty_is_uploaded_after_a_moment() {
    let server = MockServer::start().await;
    server.put_file("/alice/cleared.txt", "old content");
    server.put_file("/alice/open.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/cleared.txt"), 0).await.unwrap();
    let new = vfs.create(path("/new.txt")).await.unwrap();
    vfs.close(&new).await.unwrap();
    let reader = vfs.open(path("/open.txt"));
    vfs.truncate(&path("/open.txt"), 0).await.unwrap();
    assert_eq!(server.count_method("PUT") + server.count_method("POST"), 0);
    for name in ["cleared.txt", "new.txt", "open.txt"] {
        arrives(&server, &format!("/alice/{name}"), "").await;
        assert_eq!(vfs.size(&format!("/{name}")).await, Some(0));
    }
    vfs.close(&reader).await.unwrap();
    assert_eq!(server.uploads("/alice/open.txt"), 1);

    // Unless a program asks for it.
    let file = vfs.create(path("/now.txt")).await.unwrap();
    vfs.sync(&file).await.unwrap();
    assert_eq!(server.text("/alice/now.txt").as_deref(), Some(""));
    vfs.close(&file).await.unwrap();
}

#[tokio::test]
async fn a_file_is_cut_off_or_filled_up_without_being_open() {
    let server = MockServer::start().await;
    server.put_file("/alice/t.txt", "0123456789");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/t.txt"), 4).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("0123"));
    vfs.truncate(&path("/t.txt"), 6).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("0123\0\0"));
    vfs.truncate(&path("/t.txt"), 6).await.unwrap();
    assert_eq!(server.uploads("/alice/t.txt"), 2, "that was its size");
    let missing = vfs.truncate(&path("/nope.txt"), 6).await;
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
}

// ---------------------------------------------------------------------- several handles

#[tokio::test]
async fn handles_on_one_file_share_its_content() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let writer = vfs.create(path("/shared.txt")).await.unwrap();
    let reader = vfs.open(path("/shared.txt"));
    vfs.write(&writer, "shared").await;
    assert_eq!(vfs.text(&reader).await, "shared");
    vfs.close(&writer).await.unwrap();
    let text = server.text("/alice/shared.txt");
    assert_eq!(text.as_deref(), Some("shared"), "saved by who changed it");
    assert_eq!(vfs.text(&reader).await, "shared");
    vfs.close(&reader).await.unwrap();
    assert_eq!(server.uploads("/alice/shared.txt"), 1);
}

#[tokio::test]
async fn closing_a_handle_that_changed_nothing_uploads_nothing() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let writer = vfs.create(path("/w.txt")).await.unwrap();
    vfs.write(&writer, "not finished").await;
    let reader = vfs.open(path("/w.txt"));
    vfs.flush(&reader).await.unwrap();
    vfs.close(&reader).await.unwrap();
    assert!(!server.exists("/alice/w.txt"));
    vfs.flush(&writer).await.unwrap();
    assert!(server.exists("/alice/w.txt"));
    vfs.close(&writer).await.unwrap();
    assert_eq!(server.uploads("/alice/w.txt"), 1);
}

#[tokio::test]
async fn everything_open_is_uploaded_when_asked_for() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let mut open = Vec::new();
    for i in 0..3 {
        let file = vfs.create(path(&format!("/{i}.txt"))).await.unwrap();
        vfs.write(&file, "x").await;
        open.push(file);
    }
    vfs.sync_all().await.unwrap();
    assert_eq!(server.created().len(), 3);
    for file in &open {
        vfs.close(file).await.unwrap();
    }
    assert_eq!(server.count_method("PUT"), 0);
}

// ---------------------------------------------------------------------- what is shown

#[tokio::test]
async fn a_file_is_shown_before_it_is_uploaded() {
    let server = MockServer::start().await;
    for name in ["a.txt", "c.txt"] {
        server.put_file(&format!("/alice/{name}"), "old");
    }
    server.mkdir("/alice/d/");
    let vfs = Mounted::of(&server);
    let before = SystemTime::now();
    let new = vfs.create(path("/b.txt")).await.unwrap();
    vfs.write(&new, "fresh").await;
    let below = vfs.create(path("/d/below.txt")).await.unwrap();
    let changed = vfs.open(path("/c.txt"));
    vfs.write(&changed, " and new").await;

    let entries = vfs.read_dir(&path("/")).await.unwrap();
    let sizes: Vec<_> = entries
        .iter()
        .map(|e| (&*e.name, e.info.size, e.info.directory))
        .collect();
    let file = |name, size| (name, size, false);
    assert_eq!(
        sizes,
        [
            file("a.txt", 3),
            file("b.txt", 5),
            file("c.txt", 11),
            ("d", 0, true)
        ]
    );
    assert_eq!(vfs.names("/d").await, ["below.txt"]);
    let shown = vfs.stat(&path("/b.txt")).await.unwrap();
    assert_eq!(shown, entries[1].info);
    assert!(shown.modified >= before);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let again = vfs.info(&new).await.unwrap();
    assert_eq!(again, shown, "modified when it was, not whenever asked");
    for file in [&new, &below, &changed] {
        vfs.close(file).await.unwrap();
    }
}

#[tokio::test]
async fn a_saved_file_is_shown_as_the_server_has_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "1");
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.size("/a.txt").await, Some(1));
    assert_eq!(vfs.size("/b.txt").await, None);
    vfs.save("/a.txt", "12345").await.unwrap();
    vfs.save_new("/b.txt", "123").await.unwrap();
    server.put_file("/alice/b.txt", "1234");
    assert_eq!(vfs.size("/a.txt").await, Some(5));
    assert_eq!(vfs.size("/b.txt").await, Some(4));
}

/// A slow answer may tell how things were before the change.
#[tokio::test]
async fn an_answer_older_than_a_change_is_not_kept() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "1");
    let vfs = Mounted::of(&server);
    server.set(|s| s.delay = Duration::from_millis(300));
    let slow = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.stat(&path("/a.txt")).await }
    });
    requested(&server, "GET /alice/").await;
    server.set(|s| s.delay = Duration::ZERO);
    // Its directory is being listed, so saving it has to find another way than to wait for that.
    let file = vfs.open(path("/a.txt"));
    vfs.write(&file, "2345").await;
    vfs.close(&file).await.unwrap();
    slow.await.unwrap().unwrap();
    assert_eq!(vfs.size("/a.txt").await, Some(5));
}

// ---------------------------------------------------------------------- conflicts

#[tokio::test]
async fn what_someone_else_saved_meanwhile_is_not_overwritten() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "base");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/doc.txt"));
    vfs.write(&file, ", mine").await;
    let new = vfs.create(path("/new.txt")).await.unwrap();
    vfs.write(&new, "my new one").await;
    server.put_file("/alice/doc.txt", "theirs");
    server.put_file("/alice/new.txt", "their new one");
    tokio::time::sleep(Duration::from_millis(2100)).await; // so that the directory is listed again

    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Changed));
    assert_eq!(kind(vfs.close(&new).await), Some(ErrorKind::Exists));
    assert_eq!(server.text("/alice/doc.txt").as_deref(), Some("theirs"));
    let new = server.text("/alice/new.txt");
    assert_eq!(new.as_deref(), Some("their new one"));
    assert_eq!(server.created(), [""; 0]);
    assert_eq!(vfs.shown("/doc.txt").await, "theirs");
    assert_eq!(vfs.shown("/new.txt").await, "their new one");
    let mut saved = vfs.saved();
    saved.sort();
    assert_eq!(saved, ["base, mine", "my new one"]);
    vfs.shut_down().await;
    assert_eq!(server.text("/alice/doc.txt").as_deref(), Some("theirs"));
    assert_eq!(vfs.saved().len(), 2);
}

/// Their changes would go nowhere if the file was given up then.
#[tokio::test]
async fn who_opens_a_file_during_a_conflict_does_not_lose_anything() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "base");
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.open(path("/doc.txt")));
    vfs.write(&file, ", mine").await;
    server.put_file("/alice/doc.txt", "theirs");
    server.set(|s| s.delay = Duration::from_millis(100));
    let closing = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.close(&file).await }
    });
    requested(&server, "PUT /alice/doc.txt").await;
    let second = vfs.open(path("/doc.txt"));
    assert_eq!(
        kind(closing.await.unwrap()),
        Some(ErrorKind::Changed),
        "the conflict is there"
    );
    assert_eq!(vfs.text(&second).await, "base, mine");
    vfs.write(&second, ", and more").await;
    assert_eq!(kind(vfs.close(&second).await), Some(ErrorKind::Changed));
    assert_eq!(vfs.saved().last().unwrap(), "base, mine, and more");
    assert_eq!(vfs.shown("/doc.txt").await, "theirs");
}

/// The upload succeeded, but its answer was lost: trying again finds the name taken, or another
/// version. There is nothing to settle, as the server has what it should have.
#[tokio::test]
async fn an_upload_whose_answer_was_lost_is_no_conflict() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "v1").await;
    server.fail_next(1, Failure::Disconnect);
    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Io));
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("v1"));
    assert_eq!(vfs.saved(), ["v1"], "for now");
    drop(file);
    let started = Instant::now();
    while vfs.copies() > 0 || !vfs.saved().is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.created(), ["/alice/a.txt"]);

    let file = vfs.open(path("/a.txt"));
    for (more, content) in [(" and v2", "v1 and v2"), (", v3", "v1 and v2, v3")] {
        vfs.write(&file, more).await;
        server.fail_next(1, Failure::Disconnect);
        vfs.sync(&file).await.unwrap();
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some(content));
    }
    vfs.close(&file).await.unwrap();
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn a_file_that_is_gone_is_not_replaced_by_an_empty_one() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "long content");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    let file = vfs.open(path("/a.txt"));
    server.remove("/alice/a.txt");
    let written = vfs.vfs.write(&file, Position::At(5), b"X").await;
    assert_eq!(written.unwrap_err().kind(), ErrorKind::NotFound);
    vfs.close(&file).await.unwrap();
    assert!(!server.exists("/alice/a.txt"));
}

// ---------------------------------------------------------------------- failures

#[tokio::test]
async fn a_failed_upload_is_kept_and_saved_until_it_succeeds() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(503));
    let failed = vfs.save_new("/docs.txt", "important").await;
    assert_eq!(kind(failed), Some(ErrorKind::Busy));
    assert!(!server.exists("/alice/docs.txt"));
    assert_eq!(vfs.shown_while_failing("/docs.txt").await, "important");
    assert_eq!(vfs.size("/docs.txt").await, Some(9));
    assert_eq!(vfs.names("/").await, ["docs.txt"]);
    assert_eq!(vfs.saved(), ["important"], "once");

    // Changed again, and failed again.
    let file = vfs.open(path("/docs.txt"));
    vfs.write(&file, " edits").await;
    assert!(vfs.close(&file).await.is_err());
    assert_eq!(vfs.saved(), ["important", "important edits"]);

    server.set(|s| s.write_status = None);
    assert_eq!(vfs.shown("/docs.txt").await, "important edits");
    let text = server.text("/alice/docs.txt");
    assert_eq!(text.as_deref(), Some("important edits"));
    assert!(vfs.saved().is_empty(), "not needed any more");
    assert_eq!(server.created().len(), 1);
}

impl Mounted {
    /// As [`shown`](Self::shown), where closing the file fails to upload the changes it has.
    async fn shown_while_failing(&self, p: &str) -> String {
        let file = self.open(path(p));
        let text = self.text(&file).await;
        self.close(&file).await.unwrap_err();
        text
    }
}

#[tokio::test]
async fn an_upload_that_failed_for_now_is_tried_again_in_a_while() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    server.set(|s| s.write_status = Some(500));
    let failed = vfs.save_new("/a.txt", "a").await;
    assert_eq!(kind(failed), Some(ErrorKind::Io));
    let started = Instant::now();
    while server.count_method("POST") < 4 {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let elapsed = started.elapsed();
    // After one moment, two and four, instead of one each time.
    assert!(elapsed >= MOMENT * 6, "{elapsed:?}");
    server.set(|s| s.write_status = None);
    arrives(&server, "/alice/a.txt", "a").await;
}

#[tokio::test]
async fn however_often_an_upload_fails_there_is_one_next_attempt() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT * 3);
    server.set(|s| s.write_status = Some(500));
    vfs.save_new("/a.txt", "a").await.unwrap_err();
    for _ in 0..2 {
        vfs.shown_while_failing("/a.txt").await;
    }
    assert_eq!(server.count_method("POST"), 3);
    server.set(|s| s.write_status = Some(403)); // not to be tried again by itself
    tokio::time::sleep(MOMENT * 15).await;
    assert_eq!(server.count_method("POST"), 4);
}

#[tokio::test]
async fn an_upload_that_is_not_allowed_waits_for_the_user() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, Duration::from_millis(5));
    server.set(|s| s.write_status = Some(403));
    let failed = vfs.save_new("/a.txt", "a").await;
    assert_eq!(kind(failed), Some(ErrorKind::Forbidden));
    tokio::time::sleep(MOMENT * 2).await;
    assert_eq!(server.count_method("POST"), 1);
    vfs.shut_down().await;
    assert_eq!(server.count_method("POST"), 2);
    assert_eq!(vfs.saved(), ["a"]);
}

#[tokio::test]
async fn shutting_down_uploads_what_is_left() {
    let server = MockServer::start().await;
    server.put_file("/alice/cleared.txt", "old");
    let vfs = Mounted::with(&server, LONG, LONG);
    let open = vfs.create(path("/open.txt")).await.unwrap();
    vfs.write(&open, "unsaved").await;
    vfs.truncate(&path("/cleared.txt"), 0).await.unwrap();
    server.set(|s| s.write_status = Some(503));
    assert!(vfs.save_new("/failed.txt", "failed").await.is_err());
    server.set(|s| s.write_status = None);
    vfs.shut_down().await;
    for (name, content) in [
        ("open.txt", "unsaved"),
        ("cleared.txt", ""),
        ("failed.txt", "failed"),
    ] {
        let text = server.text(&format!("/alice/{name}"));
        assert_eq!(text.as_deref(), Some(content), "{name}");
    }
    assert!(vfs.saved().is_empty());
}

/// Two programs can close a file at once, such as one that saved it and a virus scanner.
#[tokio::test]
async fn changes_are_saved_only_once() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "a").await;
    tokio::join!(vfs.save_changes(), vfs.save_changes());
    assert_eq!(vfs.saved(), ["a"]);
    vfs.sync(&file).await.unwrap();
    assert!(
        vfs.saved().is_empty(),
        "uploaded, though the file is still open"
    );
    vfs.close(&file).await.unwrap();
}

/// The system may end the program before a slow upload does.
#[tokio::test]
async fn changes_are_saved_before_the_last_attempt_to_upload_them() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let open = vfs.create(path("/open.txt")).await.unwrap();
    vfs.write(&open, "unsaved").await;
    server.fail_next(1, Failure::Stall);
    let shutting_down = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.shut_down().await }
    });
    requested(&server, "POST /alice/").await;
    assert_eq!(vfs.saved(), ["unsaved"]);
    shutting_down.abort();
}

// ---------------------------------------------------------------------- deleting

#[tokio::test]
async fn a_file_deleted_while_it_is_open_does_not_come_back() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "old");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/f.txt"));
    let unread = vfs.open(path("/f.txt"));
    vfs.write(&file, " and new").await;
    vfs.remove_file(&path("/f.txt")).await.unwrap();
    assert_eq!(vfs.size("/f.txt").await, None);
    assert_eq!(vfs.names("/").await, [""; 0]);
    assert_eq!(vfs.text(&file).await, "old and new", "for who has it open");
    assert_eq!(vfs.info(&file).await.unwrap().size, 11);
    vfs.write(&file, "er").await;

    // Another with its name has nothing to do with it.
    vfs.save_new("/f.txt", "another").await.unwrap();
    vfs.close(&file).await.unwrap();
    vfs.close(&unread).await.unwrap();
    vfs.shut_down().await;
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("another"));
    assert_eq!(server.count_method("PUT"), 0);
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn a_file_that_was_never_uploaded_can_be_deleted() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/scratch.tmp")).await.unwrap();
    vfs.write(&file, "x").await;
    vfs.remove_file(&path("/scratch.tmp")).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(server.count_method("POST"), 0);
    assert_eq!(vfs.size("/scratch.tmp").await, None);
    let missing = vfs.remove_file(&path("/scratch.tmp")).await;
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
}

#[tokio::test]
async fn a_file_deleted_during_its_upload_does_not_come_back() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "x").await;
    server.set(|s| s.read_pause = Duration::from_millis(200));
    let upload = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.close(&file).await }
    });
    requested(&server, "POST /alice/").await;
    vfs.remove_file(&path("/f.txt")).await.unwrap();
    upload.await.unwrap().unwrap();
    assert!(!server.exists("/alice/f.txt"));
    assert_eq!(vfs.names("/").await, [""; 0]);
}

#[tokio::test]
async fn a_file_that_cannot_be_deleted_stays() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "old");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/f.txt"));
    vfs.write(&file, " and new").await;
    server.set(|s| s.delete_status = Some(403));
    let refused = vfs.remove_file(&path("/f.txt")).await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("old and new"));
}

#[tokio::test]
async fn only_an_empty_directory_is_deleted() {
    let server = MockServer::start().await;
    // Such a server would delete everything in it.
    server.set(|s| s.delete_members_too = true);
    server.put_file("/alice/d/x.txt", "x");
    let vfs = Mounted::of(&server);
    let d = path("/d");
    assert_eq!(kind(vfs.remove_dir(&d).await), Some(ErrorKind::NotEmpty));
    assert!(server.exists("/alice/d/x.txt"));
    vfs.remove_file(&path("/d/x.txt")).await.unwrap();
    let file = vfs.create(path("/d/new.txt")).await.unwrap();
    let refused = vfs.remove_dir(&d).await;
    assert_eq!(kind(refused), Some(ErrorKind::NotEmpty), "one not uploaded");
    vfs.remove_file(&path("/d/new.txt")).await.unwrap();
    vfs.close(&file).await.unwrap();
    vfs.check_empty(&d).await.unwrap();
    vfs.remove_dir(&d).await.unwrap();
    assert!(!server.exists("/alice/d/"));
    assert_eq!(vfs.names("/").await, [""; 0]);
}

// ---------------------------------------------------------------------- servers of different kinds

#[tokio::test]
async fn what_exists_is_not_created() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/f.txt", "f");
    let vfs = Mounted::of(&server);
    let open = vfs.create(path("/new.txt")).await.unwrap();
    for p in ["/d", "/d/f.txt", "/new.txt", "/"] {
        let refused = vfs.create(path(p)).await.map(|_| ());
        assert_eq!(kind(refused), Some(ErrorKind::Exists), "{p}");
        let refused = vfs.create_dir(&path(p)).await.map(|_| ());
        assert_eq!(kind(refused), Some(ErrorKind::Exists), "{p}");
    }
    vfs.close(&open).await.unwrap();
    assert_eq!(server.text("/alice/d/f.txt").as_deref(), Some("f"));
}

/// The usual life of a file, whatever its URL.
#[tokio::test]
async fn everyday_work_does_not_depend_on_the_urls() {
    for flat in [false, true] {
        let server = MockServer::start().await;
        server.set(|s| s.flat_ids = flat);
        let vfs = Mounted::of(&server);
        let docs = vfs.create_dir(&path("/docs")).await.unwrap();
        assert!(vfs.stat(&docs).await.unwrap().directory);
        vfs.save_new("/docs/a.txt", "alpha").await.unwrap();
        assert_eq!(vfs.names("/docs").await, ["a.txt"]);
        assert_eq!(vfs.shown("/docs/a.txt").await, "alpha");
        vfs.save("/docs/a.txt", "beta").await.unwrap();
        assert_eq!(vfs.shown("/docs/a.txt").await, "beta");
        vfs.remove_file(&path("/docs/a.txt")).await.unwrap();
        vfs.remove_dir(&docs).await.unwrap();
        assert_eq!(vfs.names("/").await, [""; 0]);
        let created = server.created();
        assert_eq!(created[1].starts_with("/id/"), flat, "{created:?}");
        assert!(created.iter().all(|url| !server.exists(url)));
    }
}

#[tokio::test]
async fn a_file_goes_by_the_name_the_server_chose() {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/x.txt")).await.unwrap();
    let other = vfs.open(path("/x.txt"));
    vfs.write(&file, "x").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(other.path(), path("/x.txt-srv"));
    assert_eq!(vfs.names("/").await, ["x.txt-srv"]);
    assert_eq!(vfs.size("/x.txt").await, None);
    vfs.write(&other, "y").await;
    assert_eq!(vfs.size("/x.txt-srv").await, Some(2));
    vfs.close(&other).await.unwrap();
    assert_eq!(server.text("/alice/x.txt-srv").as_deref(), Some("xy"));
    assert_eq!(server.created().len(), 1);
    let directory = vfs.create_dir(&path("/d")).await.unwrap();
    assert_eq!(directory, path("/d-srv"));
}
