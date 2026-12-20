//! Mounting the mock LWS server for a test.

#![allow(dead_code, reason = "each test program uses another part of it")]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lws_mock::MockServer;
use tempfile::TempDir;

/// How long to wait for what has to happen.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// The variables that tell the home and the temporary directory.
const HOME_AND_TEMPORARY: [&str; 2] = if cfg!(windows) {
    ["USERPROFILE", "TMP"]
} else {
    ["HOME", "TMPDIR"]
};

/// Lets one test at a time do something on Linux. A test that starts a program would otherwise, without
/// meaning to, pass it the files that another has open, and close them once more. [`Mounted`] sees to that,
/// but a test that starts a program without one has to wait for its turn itself.
#[cfg(unix)]
pub mod turn {
    use std::sync::{Condvar, Mutex};
    use std::thread::{ThreadId, current};

    /// Whose turn it is, and how many they hold.
    static TURN: Mutex<(Option<ThreadId>, usize)> = Mutex::new((None, 0));
    static OVER: Condvar = Condvar::new();

    pub struct Turn;

    impl Turn {
        /// Waits for the turn of this thread, which it can take several times.
        pub fn wait() -> Self {
            let me = Some(current().id());
            let turn = TURN.lock().unwrap();
            let mut turn = OVER
                .wait_while(turn, |(whose, _)| whose.is_some() && *whose != me)
                .unwrap();
            *turn = (me, turn.1 + 1);
            Self
        }
    }

    impl Drop for Turn {
        fn drop(&mut self) {
            let mut turn = TURN.lock().unwrap();
            turn.1 -= 1;
            if turn.1 == 0 {
                turn.0 = None;
                OVER.notify_all();
            }
        }
    }
}

/// A running `lws-fuse mount`, ended with the test.
pub struct Mounted {
    process: Child,
    /// What it has logged so far.
    log: Arc<Mutex<String>>,
    /// Reads the log until the process ends.
    logging: Option<JoinHandle<()>>,
    /// The mount point.
    pub at: PathBuf,
    /// It is in this directory, as are the home and the temporary directory of the process.
    directory: TempDir,
    #[cfg(unix)]
    _turn: turn::Turn,
}

/// `lws-fuse`, without the settings of whoever runs the tests.
pub fn lws_fuse() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lws-fuse"));
    command.env_remove("RUST_LOG").env_remove("LWS_TOKEN");
    command
}

impl Mounted {
    pub fn new(url: &str, options: &[&OsStr]) -> Self {
        let mut mounted = Self::starting(url, options);
        // The directory alone proves nothing: it is there a moment before the files are.
        mounted.logs("Mounted ");
        mounted
    }

    /// Starts to mount a storage, but does not wait for that.
    pub fn starting(url: &str, options: &[&OsStr]) -> Self {
        #[cfg(unix)]
        let turn = turn::Turn::wait();
        let directory = tempfile::tempdir().unwrap();
        let at = directory.path().join("mnt");
        std::fs::create_dir(directory.path().join("temp")).unwrap();
        let (process, log, logging) = Self::run(url, options, &directory);
        Self {
            process,
            log,
            logging: Some(logging),
            at,
            directory,
            #[cfg(unix)]
            _turn: turn,
        }
    }

    /// Kills the process, and starts another, which finds the files that this one has left.
    pub fn killed_and_started_again(&mut self, url: &str) {
        self.kill();
        self.whole_log();
        self.unmount();
        let (process, log, logging) = Self::run(url, &[], &self.directory);
        (self.process, self.log, self.logging) = (process, log, Some(logging));
        self.logs("Mounted ");
    }

    /// Starts the program, with everything that it needs in `directory`.
    fn run(
        url: &str,
        options: &[&OsStr],
        directory: &TempDir,
    ) -> (Child, Arc<Mutex<String>>, JoinHandle<()>) {
        let at = directory.path().join("mnt");
        let mut command = lws_fuse();
        command.args(["mount", url]).arg(&at).args(options);
        for (variable, name) in HOME_AND_TEMPORARY.iter().zip(["home", "temp"]) {
            command.env(variable, directory.path().join(name));
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP); // for `interrupt`
        }
        let mut process = command.stderr(Stdio::piped()).spawn().unwrap();

        let stderr = BufReader::new(process.stderr.take().unwrap());
        let log = Arc::new(Mutex::new(String::new()));
        let shared = log.clone();
        let logging = std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                *shared.lock().unwrap() += &(line + "\n");
            }
        });
        (process, log, logging)
    }

    /// Unmounts what a process has left that was killed. On Windows that has happened by itself.
    fn unmount(&self) {
        #[cfg(unix)]
        let _ = Command::new("fusermount3")
            .args(["-u", "-z", "-q"])
            .arg(&self.at)
            .stderr(Stdio::null())
            .status();
    }

    /// Waits until the process has logged this, and returns what it has logged so far.
    pub fn logs(&mut self, text: &str) -> String {
        let started = Instant::now();
        loop {
            let log = self.log.lock().unwrap().clone();
            if log.contains(text) {
                return log;
            }
            let ended = self.process.try_wait().unwrap();
            assert!(ended.is_none(), "ended without {text:?}");
            assert!(started.elapsed() < PATIENCE, "no {text:?} in {PATIENCE:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The file or directory `name` in the home directory of the process.
    pub fn home(&self, name: &str) -> PathBuf {
        self.directory.path().join("home").join(name)
    }

    /// The directory for temporary files that the process has.
    pub fn spool(&self) -> PathBuf {
        self.directory.path().join("temp")
    }

    /// All that the process has logged, once it has ended.
    fn whole_log(&mut self) -> String {
        if let Some(logging) = self.logging.take() {
            logging.join().unwrap();
        }
        self.log.lock().unwrap().clone()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.at.join(name)
    }

    /// The content of the files in the recovery directory.
    pub fn saved(&self) -> Vec<String> {
        let recovery = self.directory.path().join("home/.lws/recovery");
        let saved = std::fs::read_dir(recovery).into_iter().flatten();
        let saved = saved.map(|f| f.unwrap().path());
        let saved = saved.filter(|f| f.is_file());
        let complete = saved.filter(|f| f.extension() != Some(OsStr::new("part")));
        let content = complete.map(|f| std::fs::read_to_string(f).unwrap());
        content.collect()
    }

    /// Waits until there are so many files in the recovery directory. Linux does not wait for the
    /// filesystem to be done with a file that was closed.
    pub async fn has_saved(&self, files: usize) {
        let started = Instant::now();
        while self.saved().len() != files {
            assert!(started.elapsed() < PATIENCE, "{:?}", self.saved());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Presses Ctrl-Break in the console of the process.
    #[cfg(windows)]
    pub fn interrupt(&self) {
        use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
        // SAFETY: the call takes no pointers. The process is in a group of its own, so that the test
        // is not stopped as well.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.process.id()) };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }

    /// Interrupts the process, as Ctrl-C does.
    #[cfg(unix)]
    pub fn interrupt(&self) {
        // SAFETY: the call takes no pointers, and the process has not been waited for yet.
        let sent = unsafe { libc::kill(self.process.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
    }

    /// Has the process unmount and end, and returns what it logged.
    pub fn stop(&mut self) -> String {
        self.interrupt();
        let (succeeded, log) = self.end();
        assert!(succeeded, "{log}");
        log
    }

    /// Waits for the process to end, and returns whether it succeeded, and what it logged.
    pub fn end(&mut self) -> (bool, String) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < PATIENCE, "still running");
            std::thread::sleep(Duration::from_millis(20));
        };
        let temporary = std::fs::read_dir(self.directory.path().join("temp"));
        assert_eq!(temporary.unwrap().count(), 0, "local copies are left");
        let journals = std::fs::read_dir(self.home(".lws/recovery/.unsent"));
        let journals = journals.into_iter().flatten().map(|f| f.unwrap().path());
        let left: Vec<_> = journals
            .filter(|f| f.extension() == Some(OsStr::new("journal")))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        (status.success(), self.whole_log())
    }

    /// Ends the process without giving it the time to unmount.
    pub fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let ended = self.process.try_wait();
        let _ = self.process.kill();
        let _ = self.process.wait();
        self.unmount();
        if std::thread::panicking() {
            let log = self.whole_log();
            eprintln!("lws-fuse had ended before the test: {ended:?}. It logged:\n{log}");
        }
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

pub fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 31 % 251) as u8).collect()
}
