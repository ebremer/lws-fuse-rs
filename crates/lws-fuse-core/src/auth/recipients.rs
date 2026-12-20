//! The authorization servers that have had a credential, which they could use themselves.
//!
//! A token that the user signs with their key is made for one authorization server, and others refuse it.
//! An ID token or a SAML assertion is not: any authorization server that gets one could sign in with it as
//! the user, wherever it is taken (C-23 of the Java client). And a storage can name any authorization
//! server. So such a credential only goes to the first one that a storage names, and to others only if the
//! user says so. A file notes which those are, for all mounts and programs.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io};

use lws_client::Url;
use serde_json::{Map, Value};
use tracing::{info, warn};

use super::{Client, lock_beside, same_issuer};
use crate::{Error, ErrorKind, Result};

/// The authorization servers that one credential has gone to.
pub struct Recipients {
    file: PathBuf,
    /// What the credential is, as the file and the messages call it.
    credential: String,
    /// One that a storage has named and that has been passed over, for a message that says why.
    passed_over: Mutex<Option<String>>,
}

impl Recipients {
    /// Those of the ID tokens of this login, noted in `file`.
    ///
    /// # Errors
    /// [`ErrorKind::Invalid`] if `file` cannot be read.
    pub fn of_login(file: impl Into<PathBuf>, client: &Client) -> Result<Self> {
        let (issuer, id) = (&client.issuer, &client.id);
        Self::new(file.into(), format!("ID tokens of {issuer} for {id}"))
    }

    /// Those of the SAML assertions that are put into `assertions`, noted in `file`.
    ///
    /// # Errors
    /// [`ErrorKind::Invalid`] if `file` cannot be read.
    pub fn of_assertions(file: impl Into<PathBuf>, assertions: &Path) -> Result<Self> {
        let assertions = std::path::absolute(assertions).unwrap_or_else(|_| assertions.into());
        let credential = format!("SAML assertions in {}", assertions.display());
        Self::new(file.into(), credential)
    }

    fn new(file: PathBuf, credential: String) -> Result<Self> {
        let this = Self {
            file,
            credential,
            passed_over: Mutex::new(None),
        };
        this.read()
            .map_err(|why| Error::new(ErrorKind::Invalid, why))?;
        Ok(this)
    }

    /// Where they are noted.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Whether `server` may have the credential, as far as it is known now. The first that a storage names
    /// may have it, if none has had it yet.
    pub(super) fn may_have(&self, server: &Url) -> bool {
        let had = self.read();
        let may = had.is_ok_and(|had| had.is_empty() || has_had(&had, server.as_str()));
        if !may {
            let mut passed_over = self.passed_over.lock().unwrap_or_else(|e| e.into_inner());
            *passed_over = Some(server.as_str().to_owned());
        }
        may
    }

    /// Why `server` has not got the credential. `None` if nothing has been passed over.
    pub(super) fn why_not(&self) -> Option<String> {
        let passed_over = self.passed_over.lock().unwrap_or_else(|e| e.into_inner());
        let server = passed_over.clone()?;
        Some(match self.read() {
            Ok(had) => self.refusal(&server, &had),
            Err(why) => why,
        })
    }

    /// Notes that `server` gets the credential, if it may: if it has had it before, if none has, or if the
    /// user has `approved` of it.
    pub(super) async fn give(
        &self,
        server: &str,
        approved: bool,
    ) -> std::result::Result<(), String> {
        // So that two mounts that sign in for the first time do not each give it to another server.
        let lock = lock_beside(&self.file).await;
        if let Err(e) = &lock {
            let name = self.file.display();
            warn!("Cannot keep other programs from using {name} at the same time: {e}");
        }
        let mut all = self.read_all()?;
        let mut had = self.had(&all)?;
        if has_had(&had, server) {
            return Ok(());
        }
        if !had.is_empty() && !approved {
            return Err(self.refusal(server, &had));
        }
        had.push(server.to_owned());
        let credential = &self.credential;
        all.insert(credential.clone(), Value::from(had.clone()));
        let text = format!("{:#}\n", Value::Object(all));
        match private_files::replace(&self.file, text.as_bytes()) {
            Ok(()) if had.len() == 1 => info!(
                "The {credential} go to {server} from now on, and to no other authorization server \
                 unless you name it with --auth-server"
            ),
            Ok(()) => info!("The {credential} go to {} from now on", listed(&had)),
            Err(e) => warn!(
                "Cannot note in {} that {server} has had the {credential}, so that another one could \
                 get them next time: {e}",
                self.file.display()
            ),
        }
        Ok(())
    }

    /// Those that have had the credential.
    fn read(&self) -> std::result::Result<Vec<String>, String> {
        self.had(&self.read_all()?)
    }

    fn had(&self, all: &Map<String, Value>) -> std::result::Result<Vec<String>, String> {
        let Some(had) = all.get(&self.credential) else {
            return Ok(Vec::new());
        };
        let had = had.as_array().map(|had| {
            let had = had.iter().map(|server| server.as_str().map(str::to_owned));
            had.collect::<Option<Vec<_>>>()
        });
        had.flatten().ok_or_else(|| self.damaged())
    }

    fn read_all(&self) -> std::result::Result<Map<String, Value>, String> {
        let text = match fs::read(&self.file) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("cannot read {}: {e}", self.file.display())),
        };
        match serde_json::from_slice(&text) {
            Ok(Value::Object(all)) => Ok(all),
            _ => Err(self.damaged()),
        }
    }

    /// Never taken for a file in which nothing is noted: then any server could get the credential.
    fn damaged(&self) -> String {
        format!(
            "{} is damaged; delete it, and the authorization servers that have had a credential are \
             noted anew",
            self.file.display()
        )
    }

    fn refusal(&self, server: &str, had: &[String]) -> String {
        format!(
            "the {} are not given to {server}, since only {} {} had them yet: it could sign in with \
             them as you wherever they are taken. If you trust it, mount once with --auth-server {server}",
            self.credential,
            listed(had),
            if had.len() == 1 { "has" } else { "have" },
        )
    }
}

fn has_had(had: &[String], server: &str) -> bool {
    had.iter().any(|had| same_issuer(had, server))
}

fn listed(servers: &[String]) -> String {
    match servers {
        [] => "none".into(),
        [one] => one.clone(),
        [some @ .., last] => format!("{} and {last}", some.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipients(directory: &Path) -> Recipients {
        let file = directory.join(".lws/authorization-servers.json");
        Recipients::of_assertions(file, Path::new("assertion.xml")).unwrap()
    }

    #[tokio::test]
    async fn the_first_one_has_it_and_others_only_with_approval() {
        let directory = tempfile::tempdir().unwrap();
        let recipients = recipients(directory.path());
        let (first, second) = ("https://a.example/", "https://b.example");
        assert!(recipients.may_have(&Url::parse(second).unwrap()));
        recipients.give(first, false).await.unwrap();
        recipients.give("https://a.example", false).await.unwrap();
        assert!(!recipients.may_have(&Url::parse(second).unwrap()));
        let refused = recipients.give(second, false).await.unwrap_err();
        assert!(
            refused.contains("--auth-server https://b.example"),
            "{refused}"
        );
        assert!(recipients.why_not().unwrap().contains(first));
        recipients.give(second, true).await.unwrap();
        assert!(recipients.may_have(&Url::parse(second).unwrap()));
        assert_eq!(recipients.read().unwrap(), [first, second]);
    }

    #[tokio::test]
    async fn each_credential_has_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("authorization-servers.json");
        let client = |id: &str| Client {
            issuer: "https://op.example".into(),
            id: id.into(),
            secret: None,
            scope: None,
        };
        let one = Recipients::of_login(&file, &client("one")).unwrap();
        let two = Recipients::of_login(&file, &client("two")).unwrap();
        let saml = Recipients::of_assertions(&file, Path::new("a.xml")).unwrap();
        one.give("https://a.example", false).await.unwrap();
        two.give("https://b.example", false).await.unwrap();
        saml.give("https://c.example", false).await.unwrap();
        assert_eq!(one.read().unwrap(), ["https://a.example"]);
        assert_eq!(two.read().unwrap(), ["https://b.example"]);
        let noted: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let noted = &noted["ID tokens of https://op.example for one"];
        assert_eq!(*noted, serde_json::json!(["https://a.example"]));
    }

    #[tokio::test]
    async fn a_damaged_file_is_not_taken_for_an_empty_one() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join(".lws/authorization-servers.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let recipients = recipients(directory.path());
        let key = recipients.credential.clone();
        let any = Url::parse("https://a.example").unwrap();
        for text in [
            "",
            "{",
            "[]",
            &format!(r#"{{"{}": "x"}}"#, key.replace('\\', r"\\")),
        ] {
            fs::write(&file, text).unwrap();
            assert!(!recipients.may_have(&any), "{text}");
            let refused = recipients.give(any.as_str(), true).await.unwrap_err();
            assert!(refused.contains("is damaged"), "{text}: {refused}");
            assert!(recipients.why_not().unwrap().contains("is damaged"));
            let made = Recipients::of_assertions(&file, Path::new("assertion.xml"));
            assert_eq!(made.err().map(|e| e.kind()), Some(ErrorKind::Invalid));
        }
    }

    /// Another program, which could give it to another server at the same moment.
    #[tokio::test]
    async fn one_waits_for_the_other() {
        let directory = tempfile::tempdir().unwrap();
        let recipients = recipients(directory.path());
        let other = lock_beside(recipients.file()).await.unwrap();
        let moment = std::time::Duration::from_millis(200);
        let given = tokio::time::timeout(moment, recipients.give("https://a.example", false));
        assert!(given.await.is_err(), "still in use");
        drop(other);
        recipients.give("https://a.example", false).await.unwrap();
    }

    #[test]
    fn servers_are_listed_as_in_a_sentence() {
        let servers = |n: usize| (0..n).map(|i| format!("s{i}")).collect::<Vec<_>>();
        assert_eq!(listed(&servers(1)), "s0");
        assert_eq!(listed(&servers(2)), "s0 and s1");
        assert_eq!(listed(&servers(3)), "s0, s1 and s2");
    }
}
