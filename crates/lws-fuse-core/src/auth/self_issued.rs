//! Credentials that the user signs with a key of their own, without any provider.
//!
//! The key says who they are: either the identity is the key itself (`did:key:…`), or it is a URL where
//! a document names the key (a controlled identifier).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, io};

use lws_client::auth::{BoxFuture, CredentialContext, CredentialProvider, SelfSignedCredentials};
use lws_client::constants::oauth;
use lws_client::crypto::{Jwk, SigningKey};
use lws_client::{Error as RequestError, Url};
use tracing::{info, warn};

use crate::{Error, ErrorKind, Result};

/// Signs a credential of its own for each authorization server. Each is used once: a server may take one
/// that it sees again for stolen.
pub struct SelfIssued {
    credentials: SelfSignedCredentials,
    reported: AtomicBool,
}

impl SelfIssued {
    /// The identity that is the key itself.
    pub fn did_key(key: SigningKey) -> Self {
        Self::with(SelfSignedCredentials::did_key(key))
    }

    /// The identity `agent`, a URL where a document has the key under the name `key_id`.
    ///
    /// # Errors
    /// [`ErrorKind::Invalid`] if `agent` is no URL.
    pub fn controlled(agent: &str, key: SigningKey, key_id: Option<&str>) -> Result<Self> {
        if let Err(e) = Url::parse(agent) {
            let message = format!("{agent:?} cannot be an identity, as it is no URL: {e}");
            return Err(Error::new(ErrorKind::Invalid, message));
        }
        let key_id = key_id.map_or_else(|| format!("{agent}#key-0"), str::to_owned);
        let credentials = SelfSignedCredentials::for_agent(agent, key, key_id);
        Ok(Self::with(credentials))
    }

    fn with(credentials: SelfSignedCredentials) -> Self {
        Self {
            credentials,
            reported: AtomicBool::new(false),
        }
    }

    /// Who this is. The storage's owner has to know, to give them access.
    pub fn identity(&self) -> &str {
        self.credentials.agent()
    }
}

impl CredentialProvider for SelfIssued {
    fn token_type(&self) -> &str {
        oauth::TOKEN_TYPE_JWT
    }

    fn subject_token<'a>(
        &'a self,
        context: &'a CredentialContext,
    ) -> BoxFuture<'a, lws_client::Result<String>> {
        let takes = &context.metadata.subject_identifier_types_supported;
        let is_key = self.identity().starts_with("did:key:");
        if is_key && !takes.iter().any(|t| t == "did:key") {
            let reported = self.reported.swap(true, Ordering::Relaxed);
            if !reported {
                let server = &context.issuer;
                warn!(
                    "{server} does not say that it accepts did:key identities; it may refuse this one"
                );
            }
        }
        let signed = self.credentials.create_token(&context.issuer);
        Box::pin(std::future::ready(signed))
    }
}

/// The key in `file`, or a new one that is saved there if there is no such file.
///
/// A key is an identity, and with another one the user would be somebody else. So a file that cannot be
/// used is an error, and is left as it is.
pub fn signing_key(file: &Path) -> Result<SigningKey> {
    let name = file.display();
    let failed = |why: &str| {
        let message = format!(
            "the key in {name} cannot be used: {why}. The file was left as it is, since another key \
             would be another identity"
        );
        Error::new(ErrorKind::Invalid, message)
    };
    match fs::read_to_string(file) {
        Ok(text) => return read_key(&text).map_err(|why| failed(&why)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(failed(&e.to_string())),
    }
    let key = SigningKey::generate_p256().map_err(Error::from)?;
    let text = format!("{:#}\n", key.to_jwk().to_json());
    match private_files::write_new(file, text.as_bytes()) {
        Ok(()) => {
            info!("Created a key, which is who you are from now on: {name}");
            Ok(key)
        }
        // Somebody else has just done the same.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => signing_key(file),
        Err(e) => Err(Error::local(format!("cannot save a new key in {name}"), &e)),
    }
}

/// Reads a private key written as a JWK, which is how the Java client writes it, too.
fn read_key(text: &str) -> std::result::Result<SigningKey, String> {
    let jwk = serde_json::from_str(text).map_err(|e| format!("it is no JSON Web Key ({e})"))?;
    let readable = |e: RequestError| e.to_string();
    let jwk = Jwk::from_json(&jwk).map_err(readable)?;
    if jwk.d.is_none() {
        return Err("it is only the public part of a key".into());
    }
    SigningKey::from_jwk(&jwk).map_err(readable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lws_client::auth::AuthorizationServerMetadata;
    use lws_client::crypto::jwt;
    use serde_json::{Value, json};
    use std::sync::Arc;

    /// As the Java client has saved it.
    const JAVA: &str = r#"{"kty":"EC","d":"XBHWbD8mLqmLEm8MTJhsFb7mTbTGHwSxQFPKWtSE_WM","crv":"P-256",
        "kid":"2c6dfe0c-4ea1-4a0b-8a2f-a8e1f0e5ab30","x":"@x","y":"@y"}"#;

    fn java_key() -> String {
        // The public part, which that key has.
        let private = JAVA.replace("@x", "").replace("@y", "");
        let jwk = Jwk::from_json(&serde_json::from_str(&private).unwrap()).unwrap();
        let only_private = Jwk {
            x: None,
            y: None,
            ..jwk
        };
        let key = SigningKey::from_jwk(&only_private).unwrap().public_jwk();
        JAVA.replace("@x", &key.x.unwrap())
            .replace("@y", &key.y.unwrap())
    }

    #[test]
    fn a_key_is_created_once_and_used_from_then_on() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("new/did-key.jwk");
        let key = signing_key(&file).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        let again = signing_key(&file).unwrap();
        assert_eq!(again.did_key().did, key.did_key().did);
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn the_keys_of_the_java_client_can_be_used() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("did-key.jwk");
        fs::write(&file, java_key()).unwrap();
        let identity = SelfIssued::did_key(signing_key(&file).unwrap());
        assert!(identity.identity().starts_with("did:key:zDn"));
    }

    #[test]
    fn a_key_file_that_cannot_be_used_is_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("key.jwk");
        let good: Value = serde_json::from_str(&java_key()).unwrap();
        let changed = |name: &str, value: Value| {
            let mut key = good.clone();
            key[name] = value;
            key.to_string()
        };
        let mut public = good.clone();
        public.as_object_mut().unwrap().remove("d");
        for (text, why) in [
            (String::new(), "JSON"),
            ("not a key".into(), "JSON"),
            (public.to_string(), "public part"),
            (changed("crv", json!("P-384")), "P-384"),
            (changed("x", good["y"].clone()), "do not match"),
        ] {
            fs::write(&file, &text).unwrap();
            let refused = signing_key(&file).err().unwrap();
            assert_eq!(refused.kind(), ErrorKind::Invalid);
            let message = refused.to_string();
            assert!(
                message.contains(why) && message.contains("key.jwk"),
                "{message}"
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }

    fn context(types: &[&str]) -> CredentialContext {
        let metadata = json!({
            "issuer": "https://as.example", "token_endpoint": "https://as.example/token",
            "subject_identifier_types_supported": types,
        });
        let metadata = AuthorizationServerMetadata::from_json(metadata).unwrap();
        CredentialContext {
            issuer: metadata.issuer.clone(),
            storage: "https://s.example/".into(),
            metadata: Arc::new(metadata),
        }
    }

    #[tokio::test]
    async fn each_exchange_has_a_credential_of_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let key = signing_key(&directory.path().join("key")).unwrap();
        let verify = key.verifying_key();
        let me = SelfIssued::did_key(key);
        let context = context(&["https", "did:key"]);
        let first = me.subject_token(&context).await.unwrap();
        let second = me.subject_token(&context).await.unwrap();
        let (header, first) = jwt::verify(&first, &verify).unwrap();
        let (_, second) = jwt::verify(&second, &verify).unwrap();
        assert_ne!(first["jti"], second["jti"]);
        let agent = me.identity();
        for name in ["sub", "iss", "client_id"] {
            assert_eq!(first[name], agent, "{name}");
        }
        assert_eq!(first["aud"], json!(["https://as.example"]));
        let fragment = agent.strip_prefix("did:key:").unwrap();
        assert_eq!(header["kid"], format!("{agent}#{fragment}"));
    }

    #[tokio::test]
    async fn a_controlled_identifier_is_used_as_it_is_written() {
        let key = || SigningKey::generate_p256().unwrap();
        for (key_id, expected) in [(None, "https://id.example#key-0"), (Some("#k"), "#k")] {
            let me = SelfIssued::controlled("https://id.example", key(), key_id).unwrap();
            let token = me.subject_token(&context(&["https"])).await.unwrap();
            let (header, claims) = jwt::decode_unverified(&token).unwrap();
            assert_eq!(claims["sub"], "https://id.example", "without a slash");
            assert_eq!(header["kid"], expected);
        }
        assert!(SelfIssued::controlled("id.example", key(), None).is_err());
    }
}
