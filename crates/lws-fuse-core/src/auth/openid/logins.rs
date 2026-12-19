//! Saved logins, so that the user has to log in only once.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

use fs4::{FileExt, TryLockError};
use serde_json::{Map, Value, json};
use tracing::warn;

use super::Client;

/// How long another program may take that uses the file.
const PATIENCE: Duration = Duration::from_secs(60);

/// A file with the refresh tokens of logins, which get new ID tokens without the user. Many providers
/// accept each of them only once, and issue another one then. So this program has a file of its own, and
/// when it runs several times, each waits for the others.
#[derive(Debug, Clone)]
pub struct Logins {
    file: PathBuf,
}

/// The file is used by nobody else as long as this lives.
pub(super) struct Locked<'a> {
    logins: &'a Logins,
    _lock: Option<File>,
}

impl Logins {
    /// The logins that are saved in `file`, which is created when it is needed.
    pub fn in_file(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    /// Where the logins are saved.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Waits until nobody else uses the file. If it cannot be locked at all, this goes on without.
    pub(super) async fn lock(&self) -> Locked<'_> {
        let lock = self.acquire().await;
        let lock = lock.inspect_err(|e| {
            let name = self.file.display();
            warn!("Cannot keep other programs from using {name} at the same time: {e}");
        });
        Locked {
            logins: self,
            _lock: lock.ok(),
        }
    }

    async fn acquire(&self) -> io::Result<File> {
        // Not the file itself, which is replaced whenever something is saved.
        let mut name = self.file.clone().into_os_string();
        name.push(".lock");
        let name = PathBuf::from(name);
        if let Some(directory) = name.parent() {
            private_files::create_dir_all(directory)?;
        }
        let file = match private_files::create_new(&name) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                File::options().write(true).open(&name)?
            }
            created => created?,
        };
        let started = Instant::now();
        loop {
            match FileExt::try_lock(&file) {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if started.elapsed() < PATIENCE => {}
                Err(e) => return Err(e.into()),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn read(&self) -> Map<String, Value> {
        let text = match fs::read(&self.file) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Map::new(),
            Err(e) => {
                warn!(
                    "Cannot read the saved logins in {}: {e}",
                    self.file.display()
                );
                return Map::new();
            }
        };
        match serde_json::from_slice(&text) {
            Ok(Value::Object(logins)) => logins,
            _ => {
                warn!("There are no saved logins in {}", self.file.display());
                Map::new()
            }
        }
    }
}

impl Locked<'_> {
    /// The refresh token of this client's login, if there is one.
    pub fn refresh_token(&self, client: &Client) -> Option<String> {
        let logins = self.logins.read();
        let login = logins.get(&client.issuer)?.get(&client.id)?;
        Some(login.get("refresh_token")?.as_str()?.to_owned())
    }

    /// Saves the refresh token of this client's login, in the place of the one before.
    pub fn save(&self, client: &Client, refresh_token: &str) -> io::Result<()> {
        let mut logins = self.logins.read();
        let provider = logins.entry(&client.issuer).or_insert_with(|| json!({}));
        if !provider.is_object() {
            *provider = json!({});
        }
        provider[&client.id] = json!({"refresh_token": refresh_token});
        let text = format!("{:#}\n", Value::Object(logins));
        private_files::replace(&self.logins.file, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(issuer: &str, id: &str) -> Client {
        Client {
            issuer: issuer.into(),
            id: id.into(),
            secret: None,
            scope: None,
        }
    }

    #[tokio::test]
    async fn each_login_is_saved_by_provider_and_client() {
        let directory = tempfile::tempdir().unwrap();
        let logins = Logins::in_file(directory.path().join("new/logins.json"));
        let a = client("https://a.example", "one");
        let others = [
            client("https://a.example", "two"),
            client("https://b.example", "one"),
        ];
        let locked = logins.lock().await;
        assert_eq!(locked.refresh_token(&a), None);
        locked.save(&a, "first").unwrap();
        locked.save(&others[0], "other").unwrap();
        locked.save(&a, "second").unwrap();
        assert_eq!(locked.refresh_token(&a).as_deref(), Some("second"));
        assert_eq!(locked.refresh_token(&others[0]).as_deref(), Some("other"));
        assert_eq!(locked.refresh_token(&others[1]), None);
    }

    #[tokio::test]
    async fn a_damaged_file_is_taken_for_an_empty_one() {
        let directory = tempfile::tempdir().unwrap();
        let logins = Logins::in_file(directory.path().join("logins.json"));
        let a = client("https://a.example", "one");
        for text in ["", "{", "[]", r#"{"https://a.example": "x"}"#] {
            fs::write(logins.file(), text).unwrap();
            let locked = logins.lock().await;
            assert_eq!(locked.refresh_token(&a), None, "{text}");
            locked.save(&a, "token").unwrap();
            assert_eq!(locked.refresh_token(&a).as_deref(), Some("token"));
        }
    }

    #[tokio::test]
    async fn one_waits_for_the_other() {
        let directory = tempfile::tempdir().unwrap();
        let logins = Logins::in_file(directory.path().join("logins.json"));
        let locked = logins.lock().await;
        let moment = Duration::from_millis(200);
        let second = tokio::time::timeout(moment, logins.lock()).await;
        assert!(second.is_err(), "still in use");
        drop(locked);
        logins.lock().await;
    }
}
