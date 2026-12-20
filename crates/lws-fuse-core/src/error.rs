//! Failures, tagged with a kind that the adapters translate into an errno or an NTSTATUS.

use std::fmt;
use std::io;
use std::sync::Arc;

/// `Result` with [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Coarse failure categories. Each adapter maps every one of them to a code of its system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The target does not exist (HTTP 404 or 410).
    NotFound,
    /// Not authorized (HTTP 401, 403 or 405), or no credential could be obtained.
    Forbidden,
    /// The request conflicts with the server's state (HTTP 409).
    Conflict,
    /// A create-only request found something already there.
    Exists,
    /// The resource changed on the server since it was read (HTTP 412).
    Changed,
    /// The container is not empty, so it cannot be deleted or replaced.
    NotEmpty,
    /// There is a directory where a file was to be put.
    IsDirectory,
    /// There is a file where a directory was expected.
    NotDirectory,
    /// Too much to be moved in one step. The program is to do it piece by piece, as if to another drive.
    CrossesDevices,
    /// A malformed request or path (HTTP 400 or 415).
    Invalid,
    /// The resource is too large for the server (HTTP 413).
    TooLarge,
    /// The server is out of storage (HTTP 507), or there is no local room to buffer a file.
    NoSpace,
    /// The server is overloaded or limiting requests (HTTP 429 or 503), and retrying did not help.
    Busy,
    /// The server does not support the operation (HTTP 501).
    Unsupported,
    /// A network failure or an unexpected answer.
    Io,
}

impl ErrorKind {
    /// The kind of a non-success HTTP status. What a status means can depend on the request: a
    /// caller that knows more (a `409` to the deletion of a container, say) picks the kind itself.
    pub fn from_status(status: u16) -> Self {
        match status {
            401 | 403 | 405 => Self::Forbidden,
            404 | 410 => Self::NotFound,
            409 => Self::Conflict,
            412 => Self::Changed,
            400 | 415 => Self::Invalid,
            413 => Self::TooLarge,
            507 => Self::NoSpace,
            429 | 503 => Self::Busy,
            501 => Self::Unsupported,
            _ => Self::Io,
        }
    }
}

/// A failed operation: its [`ErrorKind`], and a message for the log.
#[derive(Debug, Clone)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    source: Option<Arc<lws_client::Error>>,
}

impl Error {
    /// A failure found by this client itself.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }

    /// A failure with a file on this computer; `what` says what could not be done.
    pub(crate) fn local(what: impl fmt::Display, error: &io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorKind::NoSpace,
            _ => ErrorKind::Io,
        };
        Self::new(kind, format!("{what}: {error}"))
    }

    /// The same failure, now that more is known about what it means.
    pub(crate) fn meaning(self, kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: self.source,
        }
    }

    /// The category that decides what the program using the filesystem sees.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The failure of the request behind this one, if there is one.
    pub(crate) fn request(&self) -> Option<&lws_client::Error> {
        self.source.as_deref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as _)
    }
}

impl From<lws_client::Error> for Error {
    fn from(e: lws_client::Error) -> Self {
        let kind = match &e {
            // Without a credential nothing can be done: permission denied, not an I/O error.
            lws_client::Error::Authentication { .. } => ErrorKind::Forbidden,
            lws_client::Error::InvalidInput(_) => ErrorKind::Invalid,
            other => other
                .http_error()
                .map_or(ErrorKind::Io, |h| ErrorKind::from_status(h.status.as_u16())),
        };
        let message = match &e {
            lws_client::Error::Transport(e) => format!("transport error: {}", causes(e)),
            _ => e.to_string(),
        };
        Self {
            kind,
            message,
            source: Some(Arc::new(e)),
        }
    }
}

/// An error with what has caused it, since the first of them only says that a request has failed.
pub(crate) fn causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        message = format!("{message}: {error}");
        cause = error.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, Method, StatusCode};
    use lws_client::{HttpError, Url};
    use std::error::Error as _;

    /// What `lws-client` returns for a response with this status.
    fn http(status: u16) -> lws_client::Error {
        lws_client::Error::from_http(HttpError {
            status: StatusCode::from_u16(status).unwrap(),
            method: Method::GET,
            url: Url::parse("https://storage.example/alice/a.txt").unwrap(),
            headers: HeaderMap::new(),
            problem: None,
            body: String::new(),
            challenges: Vec::new(),
        })
    }

    #[test]
    fn status_codes_map_to_specific_kinds() {
        for (status, kind) in [
            (400, ErrorKind::Invalid),
            (401, ErrorKind::Forbidden),
            (403, ErrorKind::Forbidden),
            (404, ErrorKind::NotFound),
            (405, ErrorKind::Forbidden),
            (409, ErrorKind::Conflict),
            (410, ErrorKind::NotFound),
            (412, ErrorKind::Changed),
            (413, ErrorKind::TooLarge),
            (415, ErrorKind::Invalid),
            (429, ErrorKind::Busy),
            (500, ErrorKind::Io),
            (501, ErrorKind::Unsupported),
            (503, ErrorKind::Busy),
            (507, ErrorKind::NoSpace),
        ] {
            assert_eq!(Error::from(http(status)).kind(), kind, "HTTP {status}");
        }
    }

    #[test]
    fn failing_to_obtain_credentials_is_permission_denied() {
        let e = Error::from(lws_client::Error::Authentication {
            message: "the token exchange was refused".into(),
            error: Some("invalid_grant".into()),
            error_description: None,
        });
        assert_eq!(e.kind(), ErrorKind::Forbidden);
    }

    #[test]
    fn a_failure_without_an_http_answer_is_an_io_error() {
        let e = Error::from(lws_client::Error::Protocol("no Location".into()));
        assert_eq!(e.kind(), ErrorKind::Io);
    }

    #[test]
    fn a_full_disk_is_told_from_other_local_failures() {
        for (found, kind) in [
            (io::ErrorKind::StorageFull, ErrorKind::NoSpace),
            (io::ErrorKind::QuotaExceeded, ErrorKind::NoSpace),
            (io::ErrorKind::PermissionDenied, ErrorKind::Io),
        ] {
            let e = Error::local("cannot write", &found.into());
            assert_eq!(e.kind(), kind, "{e}");
            assert!(e.to_string().starts_with("cannot write: "), "{e}");
        }
    }

    #[test]
    fn the_message_says_what_was_requested_and_the_cause_is_kept() {
        let e = Error::from(http(403));
        let message = e.to_string();
        assert!(message.contains("403"), "{message}");
        assert!(
            message.contains("https://storage.example/alice/a.txt"),
            "{message}"
        );
        assert!(e.source().is_some());
        assert!(
            Error::new(ErrorKind::Invalid, "bad path")
                .source()
                .is_none()
        );
    }
}
