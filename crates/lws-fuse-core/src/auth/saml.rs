//! A SAML assertion, which the user has got from their identity provider.

use std::path::{Path, PathBuf};

use lws_client::auth::{BoxFuture, CredentialContext, CredentialProvider, encode_saml_assertion};
use lws_client::constants::oauth;

use super::refused;
use crate::{Error, ErrorKind, Result};

/// An assertion in a file. That is read again each time, as an assertion soon expires, and the user can
/// put another in its place.
pub struct SamlAssertion {
    file: PathBuf,
}

impl SamlAssertion {
    /// The assertion in `file`.
    ///
    /// # Errors
    /// [`ErrorKind::Invalid`] if there is none.
    pub fn in_file(file: &Path) -> Result<Self> {
        read(file).map_err(|message| Error::new(ErrorKind::Invalid, message))?;
        Ok(Self {
            file: file.to_owned(),
        })
    }
}

fn read(file: &Path) -> std::result::Result<Vec<u8>, String> {
    let name = file.display();
    match std::fs::read(file) {
        Ok(assertion) if assertion.trim_ascii().is_empty() => Err(format!("{name} is empty")),
        Ok(assertion) => Ok(assertion),
        Err(e) => Err(format!("cannot read the SAML assertion {name}: {e}")),
    }
}

impl CredentialProvider for SamlAssertion {
    fn token_type(&self) -> &str {
        oauth::TOKEN_TYPE_SAML2
    }

    fn subject_token<'a>(
        &'a self,
        _: &'a CredentialContext,
    ) -> BoxFuture<'a, lws_client::Result<String>> {
        let assertion = read(&self.file).map_err(refused);
        let token = assertion.map(|assertion| encode_saml_assertion(&assertion));
        Box::pin(std::future::ready(token))
    }
}
