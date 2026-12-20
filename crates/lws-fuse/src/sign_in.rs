//! How the user signs in, as the options say.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, ValueEnum};
use lws_client::Url;
use lws_client::auth::{Authenticator, CredentialProvider};
use lws_fuse_core::auth::{
    Access, Browser, Client, FixedToken, Logins, OpenId, Recipients, SamlAssertion, SelfIssued,
    signing_key,
};
use tracing::info;

use crate::secret;

/// How long the user has to log in.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// What an option says that is missing, or that does not go with the others.
type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Method {
    /// With an access token that you have got elsewhere
    Token,
    /// With an account at an OpenID provider
    Openid,
    /// With a key of your own, which is also your identity
    DidKey,
    /// With a key of your own, which a document names that is your identity
    Cid,
    /// With a SAML assertion that you have got from your identity provider
    Saml,
}

#[derive(Debug, Args)]
#[command(next_help_heading = "Signing in")]
pub struct SignIn {
    /// How to sign in. If you do not say, it is with an access token, or else not at all
    #[arg(long, value_enum, value_name = "HOW")]
    auth: Option<Method>,
    /// token: the file with it. Without this, it is taken from the environment variable LWS_TOKEN
    #[arg(long, value_name = "FILE")]
    token_file: Option<PathBuf>,
    /// openid: the URL of the provider
    #[arg(long, value_name = "URL", required_if_eq("auth", "openid"))]
    issuer: Option<String>,
    /// openid: what the provider calls this program (the client id)
    #[arg(long, value_name = "ID", required_if_eq("auth", "openid"))]
    client_id: Option<String>,
    /// openid: a file with the client's secret, if it has one. Without this, it is taken from the
    /// environment variable LWS_CLIENT_SECRET
    #[arg(long, value_name = "FILE")]
    client_secret_file: Option<PathBuf>,
    /// openid: what to ask the provider for, in the place of "openid offline_access"
    #[arg(long, value_name = "SCOPES")]
    scope: Option<String>,
    /// openid: log in again, also if an earlier login is still valid
    #[arg(long)]
    log_in_again: bool,
    /// openid: show the address of the login page, but do not open it in a browser
    #[arg(long)]
    no_browser: bool,
    /// openid: a file with a refresh token that you have got elsewhere, so that nobody has to log in.
    /// Without this, it is taken from the environment variable LWS_REFRESH_TOKEN
    #[arg(long, value_name = "FILE")]
    refresh_token_file: Option<PathBuf>,
    /// did-key, cid: the file with your key, which is created if it is missing. It is did-key.jwk or
    /// cid.jwk in the directory .lws in your home directory if you do not say
    #[arg(long, value_name = "FILE")]
    key_file: Option<PathBuf>,
    /// cid: your identity, which is the URL of the document
    #[arg(long, value_name = "URL", required_if_eq("auth", "cid"))]
    cid: Option<String>,
    /// cid: what the document calls your key, if that is not <CID>#key-0
    #[arg(long, value_name = "ID")]
    key_id: Option<String>,
    /// saml: the file with the assertion. It is read whenever one is needed, so that you can replace it
    #[arg(long, value_name = "FILE", required_if_eq("auth", "saml"))]
    saml_assertion: Option<PathBuf>,
    /// Only sign in at this authorization server, and not wherever the storage says
    #[arg(long, value_name = "URL")]
    auth_server: Option<Url>,
}

/// What the environment has to say.
pub struct Environment {
    pub token: Option<String>,
    pub client_secret: Option<String>,
    pub refresh_token: Option<String>,
    /// Where keys and logins are kept.
    pub directory: PathBuf,
}

impl Environment {
    pub fn new() -> Self {
        let variable = |name| std::env::var(name).ok();
        let home = std::env::home_dir().unwrap_or_default();
        Self {
            token: variable("LWS_TOKEN"),
            client_secret: variable("LWS_CLIENT_SECRET"),
            refresh_token: variable("LWS_REFRESH_TOKEN"),
            directory: home.join(".lws"),
        }
    }
}

impl SignIn {
    /// Signs the user in, as far as that is possible before the storage has said where, for the storage
    /// at `url`. `None` if they do not want to sign in.
    pub async fn authenticator(
        &self,
        url: &Url,
        environment: Environment,
    ) -> Result<Option<Arc<dyn Authenticator>>> {
        self.check()?;
        let key = |name: &str| {
            let file = self.key_file.clone();
            let file = file.unwrap_or_else(|| environment.directory.join(name));
            signing_key(&file)
        };
        let recipients = environment.directory.join("authorization-servers.json");
        Ok(Some(match self.auth {
            None | Some(Method::Token) => {
                let token = secret::read(
                    "access token",
                    self.token_file.as_deref(),
                    environment.token,
                )?;
                match token {
                    Some(token) => Arc::new(FixedToken::new(&token, url)?),
                    None if self.auth.is_none() => return Ok(None),
                    None => {
                        let message = "there is no access token: say where it is with --token-file, \
                                       or set LWS_TOKEN";
                        return Err(message.into());
                    }
                }
            }
            Some(Method::Openid) => {
                let file = self.client_secret_file.as_deref();
                let client = Client {
                    issuer: self.issuer.clone().unwrap_or_default(),
                    id: self.client_id.clone().unwrap_or_default(),
                    secret: secret::read("client secret", file, environment.client_secret)?,
                    scope: self.scope.clone(),
                };
                // Before the user logs in, who would do that in vain if this cannot be read.
                let recipients = Recipients::of_login(recipients, &client)?;
                let login = self.open_id(client, environment.refresh_token, &environment.directory);
                self.confined(login.await?, recipients)
            }
            Some(Method::DidKey) => {
                let identity = SelfIssued::did_key(key("did-key.jwk")?);
                info!("You are {}", identity.identity());
                self.access(identity)
            }
            Some(Method::Cid) => {
                let cid = self.cid.as_deref().unwrap_or_default();
                let key = key("cid.jwk")?;
                let identity = SelfIssued::controlled(cid, key, self.key_id.as_deref())?;
                info!("You are {}", identity.identity());
                self.access(identity)
            }
            Some(Method::Saml) => {
                let file = self.saml_assertion.as_deref().unwrap_or(Path::new(""));
                let assertions = SamlAssertion::in_file(file)?;
                self.confined(assertions, Recipients::of_assertions(recipients, file)?)
            }
        }))
    }

    fn access(&self, credentials: impl CredentialProvider + 'static) -> Arc<dyn Authenticator> {
        Arc::new(Access::new(credentials, self.auth_server.clone()))
    }

    /// For credentials that any authorization server which gets them could use itself.
    fn confined(
        &self,
        credentials: impl CredentialProvider + 'static,
        recipients: Recipients,
    ) -> Arc<dyn Authenticator> {
        let only = self.auth_server.clone();
        Arc::new(Access::confined(credentials, only, recipients))
    }

    /// Logs in with `client`, or goes on with a refresh token from the environment or an earlier login.
    async fn open_id(
        &self,
        client: Client,
        refresh_token: Option<String>,
        directory: &Path,
    ) -> Result<OpenId> {
        let file = self.refresh_token_file.as_deref();
        let refresh_token = secret::read("refresh token", file, refresh_token)?;
        if let Some(token) = refresh_token {
            return Ok(OpenId::with_refresh_token(client, token).await?);
        }
        let logins = Logins::in_file(directory.join("logins.json"));
        let open = |url: &Url| show(url, !self.no_browser);
        let browser = Browser {
            open: &open,
            patience: PATIENCE,
        };
        Ok(OpenId::log_in(client, logins, self.log_in_again, &browser).await?)
    }

    /// Checks that no option is given that would do nothing, as whoever gives it expects something.
    fn check(&self) -> Result<(), String> {
        use Method::{Cid, DidKey, Openid, Saml, Token};
        let method = self.auth.unwrap_or(Token);
        for (option, given, methods) in [
            ("--token-file", self.token_file.is_some(), &[Token][..]),
            ("--issuer", self.issuer.is_some(), &[Openid]),
            ("--client-id", self.client_id.is_some(), &[Openid]),
            (
                "--client-secret-file",
                self.client_secret_file.is_some(),
                &[Openid],
            ),
            ("--scope", self.scope.is_some(), &[Openid]),
            ("--log-in-again", self.log_in_again, &[Openid]),
            ("--no-browser", self.no_browser, &[Openid]),
            (
                "--refresh-token-file",
                self.refresh_token_file.is_some(),
                &[Openid],
            ),
            ("--key-file", self.key_file.is_some(), &[DidKey, Cid]),
            ("--cid", self.cid.is_some(), &[Cid]),
            ("--key-id", self.key_id.is_some(), &[Cid]),
            ("--saml-assertion", self.saml_assertion.is_some(), &[Saml]),
            (
                "--auth-server",
                self.auth_server.is_some(),
                &[Openid, DidKey, Cid, Saml],
            ),
        ] {
            if given && !methods.contains(&method) {
                let names = methods.iter().filter_map(Method::to_possible_value);
                let names: Vec<_> = names
                    .map(|name| format!("--auth {}", name.get_name()))
                    .collect();
                return Err(format!("{option} only goes with {}", names.join(" or ")));
            }
        }
        Ok(())
    }
}

/// Shows the user where to log in, in their browser if it opens.
fn show(url: &Url, in_browser: bool) {
    let open = if in_browser {
        ", if it does not open by itself"
    } else {
        ""
    };
    eprintln!("\nTo log in, open this address in a browser on this computer{open}:\n\n  {url}\n");
    if !in_browser {
        return;
    }
    let mut command = if cfg!(windows) {
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    command.arg(url.as_str()).stdin(Stdio::null());
    // If that does not work, the user has the address.
    if let Ok(mut browser) = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || browser.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        sign_in: SignIn,
    }

    /// What comes of these options, with nothing in the environment but perhaps a token.
    async fn with(arguments: &[&str], token: Option<&str>) -> Result<bool, String> {
        let directory = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([&["lws-fuse"], arguments].concat());
        let environment = Environment {
            token: token.map(str::to_owned),
            client_secret: None,
            refresh_token: None,
            directory: directory.path().to_owned(),
        };
        let url = Url::parse("https://storage.example/").unwrap();
        let sign_in = cli.map_err(|e| e.to_string())?.sign_in;
        let made = sign_in.authenticator(&url, environment).await;
        made.map(|made| made.is_some()).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn nobody_has_to_sign_in() {
        assert_eq!(with(&[], None).await, Ok(false));
        assert_eq!(with(&[], Some("a-token")).await, Ok(true));
        assert_eq!(with(&["--auth", "did-key"], None).await, Ok(true));
        let cid = ["--auth", "cid", "--cid", "https://id.example/me"];
        assert_eq!(with(&cid, None).await, Ok(true));
    }

    #[tokio::test]
    async fn what_is_missing_is_said() {
        for (arguments, missing) in [
            (&["--auth", "token"][..], "--token-file"),
            (&["--auth", "openid"], "--issuer"),
            (
                &["--auth", "openid", "--issuer", "https://op.example"],
                "--client-id",
            ),
            (&["--auth", "cid"], "--cid"),
            (&["--auth", "saml"], "--saml-assertion"),
            (
                &["--auth", "saml", "--saml-assertion", "missing.xml"],
                "missing.xml",
            ),
            (&["--auth", "cid", "--cid", "me"], "no URL"),
            (&["--auth", "something"], "did-key"),
        ] {
            let error = with(arguments, None).await.unwrap_err();
            assert!(error.contains(missing), "{arguments:?}: {error}");
        }
    }

    #[tokio::test]
    async fn a_damaged_note_of_authorization_servers_is_an_error_before_logging_in() {
        let directory = tempfile::tempdir().unwrap();
        let noted = directory.path().join("authorization-servers.json");
        std::fs::write(&noted, "{").unwrap();
        let assertion = directory.path().join("assertion.xml");
        std::fs::write(&assertion, "<assertion/>").unwrap();
        let assertion = assertion.to_str().unwrap();
        // The provider is not even asked: there is none.
        let openid = [
            "--auth",
            "openid",
            "--issuer",
            "https://op.invalid",
            "--client-id",
            "c",
        ];
        let saml = ["--auth", "saml", "--saml-assertion", assertion];
        for arguments in [&openid[..], &saml] {
            let cli = Cli::try_parse_from([&["lws-fuse"], arguments].concat()).unwrap();
            let environment = Environment {
                token: None,
                client_secret: None,
                refresh_token: None,
                directory: directory.path().to_owned(),
            };
            let url = Url::parse("https://storage.example/").unwrap();
            let made = cli.sign_in.authenticator(&url, environment).await;
            let error = made.err().unwrap().to_string();
            assert!(error.contains("is damaged"), "{arguments:?}: {error}");
        }
    }

    /// Such as an issuer without `--auth openid`: the storage would be mounted without signing in.
    #[tokio::test]
    async fn an_option_that_would_do_nothing_is_an_error() {
        for (arguments, expected) in [
            (&["--issuer", "https://op.example"][..], "--auth openid"),
            (
                &["--auth", "saml", "--saml-assertion", "x", "--key-file", "y"],
                "--auth did-key or --auth cid",
            ),
            (&["--auth", "did-key", "--token-file", "x"], "--auth token"),
            (&["--auth-server", "https://as.example"], "--auth openid or"),
            (&["--auth", "did-key", "--log-in-again"], "--auth openid"),
        ] {
            let error = with(arguments, Some("a-token")).await.unwrap_err();
            assert!(error.contains(expected), "{arguments:?}: {error}");
        }
    }
}
