//! Paths in the mounted storage, and how they relate to URLs.

use std::fmt;

use lws_client::Url;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::{Error, ErrorKind, Result};

/// What a path segment may hold as it is (RFC 3986 `pchar`). A `%` is always encoded, so that a file
/// called `a%41` is not taken for `aA`.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

/// A path in the mounted storage, such as `/docs/notes.txt`; `/` is the root of the mount. Every name
/// in it is one a file can have: not empty, `.` or `..`, and without a `/` or NUL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoragePath(String);

impl StoragePath {
    /// The root of the mount.
    pub fn root() -> Self {
        Self("/".into())
    }

    /// Reads an absolute path with `/` between its names.
    pub fn parse(path: &str) -> Result<Self> {
        let names = path
            .strip_prefix('/')
            .ok_or_else(|| Error::new(ErrorKind::Invalid, format!("not absolute: {path:?}")))?;
        let mut parsed = Self::root();
        if !names.is_empty() {
            for name in names.split('/') {
                parsed = parsed.child(name)?;
            }
        }
        Ok(parsed)
    }

    /// The path of `name` in this directory.
    pub fn child(&self, name: &str) -> Result<Self> {
        if !is_name(name) {
            let message = format!("not a file name: {name:?}");
            return Err(Error::new(ErrorKind::Invalid, message));
        }
        let parent = if self.is_root() { "" } else { &self.0 };
        Ok(Self(format!("{parent}/{name}")))
    }

    /// Whether this is the root of the mount.
    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    /// The directory it is in, and its name there; `None` for the root.
    pub fn split(&self) -> Option<(Self, &str)> {
        let (parent, name) = self.0.rsplit_once('/').filter(|_| !self.is_root())?;
        let parent = if parent.is_empty() { "/" } else { parent };
        Some((Self(parent.into()), name))
    }

    /// Whether `other` is this path or below it.
    pub fn contains(&self, other: &Self) -> bool {
        self.is_root()
            || other
                .0
                .strip_prefix(&self.0)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// This path, after what is at `from` was moved to `to`; `None` if it is neither `from` nor below it.
    /// The root does not move.
    pub fn moved(&self, from: &Self, to: &Self) -> Option<Self> {
        let moves = from.contains(self) && !from.is_root() && !to.is_root();
        moves.then(|| Self(format!("{to}{}", &self.0[from.0.len()..])))
    }

    /// The path as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StoragePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// Where a server whose URLs mirror the hierarchy would keep `path`, in a mount of `root`. LWS
/// servers need not do that, so this is only a guess, for when the server does not say.
///
/// The encoded names are appended to the root's path. Resolving them as a relative reference instead
/// would take a first name such as `x:` for a scheme, and leave the mount.
pub(crate) fn conventional_url(root: &Url, path: &StoragePath, container: bool) -> Url {
    let mut url = root.clone();
    if !path.is_root() {
        let mut target = root.path().trim_end_matches('/').to_owned();
        for name in path.0.split('/').skip(1) {
            target.push('/');
            target.extend(utf8_percent_encode(name, ENCODED));
        }
        if container {
            target.push('/');
        }
        url.set_query(None);
        url.set_path(&target);
    }
    url
}

/// The name a resource is shown under: the last segment of its URL that is not empty, decoded. One whose decoded
/// form no file can have, or is not UTF-8, is shown encoded. `None` if the URL has no such segment: then it is the
/// root of the server, which is no member of anything in a storage.
pub(crate) fn name_of(url: &Url) -> Option<String> {
    let mut segments = url.path().split('/').rev();
    let encoded = segments.find(|segment| !segment.is_empty())?;
    let decoded = percent_decode_str(encoded).decode_utf8().ok();
    let name = decoded.filter(|name| is_name(name));
    name.map(String::from)
        .or_else(|| is_name(encoded).then(|| encoded.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "https://lws.example/alice/";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }
    fn path(s: &str) -> StoragePath {
        StoragePath::parse(s).unwrap()
    }
    fn resource(p: &str) -> String {
        conventional_url(&url(ROOT), &path(p), false).into()
    }
    fn container(p: &str) -> String {
        conventional_url(&url(ROOT), &path(p), true).into()
    }

    #[test]
    fn what_is_in_a_directory_moves_with_it() {
        let moved = |p: &str, from: &str, to: &str| path(p).moved(&path(from), &path(to));
        assert_eq!(moved("/a", "/a", "/b/c"), Some(path("/b/c")));
        assert_eq!(moved("/a/x/y", "/a", "/b/c"), Some(path("/b/c/x/y")));
        assert_eq!(moved("/ab", "/a", "/b"), None);
        assert_eq!(moved("/", "/a", "/b"), None);
        assert_eq!(moved("/a", "/", "/b"), None);
    }

    #[test]
    fn maps_ordinary_paths_under_the_root() {
        assert_eq!(resource("/"), ROOT);
        assert_eq!(container("/"), ROOT);
        assert_eq!(resource("/notes.txt"), format!("{ROOT}notes.txt"));
        assert_eq!(
            resource("/dir/sub/file.ttl"),
            format!("{ROOT}dir/sub/file.ttl")
        );
        assert_eq!(container("/dir/sub"), format!("{ROOT}dir/sub/"));
    }

    #[test]
    fn a_root_without_a_trailing_slash_is_kept_and_gets_a_separator() {
        let root = url("https://lws.example/c/7f3a");
        assert_eq!(conventional_url(&root, &path("/"), true), root);
        let notes = conventional_url(&root, &path("/notes.txt"), false);
        assert_eq!(notes.as_str(), "https://lws.example/c/7f3a/notes.txt");
    }

    #[test]
    fn percent_encodes_each_name() {
        for (name, encoded) in [
            ("my file é.txt", "my%20file%20%C3%A9.txt"),
            ("q?#.txt", "q%3F%23.txt"),
            ("100%.txt", "100%25.txt"),
            ("a%41.txt", "a%2541.txt"), // not the escape for 'A'
            (r"a\b", "a%5Cb"),          // the URL standard takes a '\' for a '/'
            ("a[1]|.txt", "a%5B1%5D%7C.txt"),
        ] {
            let url = resource(&format!("/{name}"));
            assert_eq!(url, format!("{ROOT}{encoded}"));
            assert_eq!(name_of(&Url::parse(&url).unwrap()).as_deref(), Some(name));
        }
    }

    #[test]
    fn a_colon_in_the_first_name_is_not_a_scheme() {
        assert_eq!(resource("/a:b.txt"), format!("{ROOT}a:b.txt"));
        assert_eq!(resource("/x:/etc/passwd"), format!("{ROOT}x:/etc/passwd"));
        assert_eq!(container("/x:"), format!("{ROOT}x:/"));
    }

    #[test]
    fn never_leaves_the_mount() {
        for p in [
            "/a:b",
            "/x:/etc/passwd",
            "/http:/evil.example/x",
            "/mailto:a@b",
            "/@host/x",
            "/;x",
            "/~user",
            // The URL standard takes these, if not encoded again, for dot segments.
            "/%2e%2e/x",
            "/%2E%2E/%2e%2e/x",
            "/.%2e/x",
            r"/..\..\x",
            r"/\evil.example\x",
        ] {
            for url in [resource(p), container(p)] {
                assert!(url.starts_with(ROOT), "{p} went to {url}");
            }
        }
    }

    #[test]
    fn rejects_dot_and_empty_names() {
        for p in [
            "/..", "/a/../b", "/.", "/a/./b", "/a//b", "/a/", "a", "", "/a\0b",
        ] {
            let e = StoragePath::parse(p).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Invalid, "{p:?}");
        }
        assert!(StoragePath::root().child("a/b").is_err());
    }

    #[test]
    fn a_path_splits_into_its_directory_and_name() {
        assert_eq!(path("/a/b").split(), Some((path("/a"), "b")));
        assert_eq!(path("/a").split(), Some((StoragePath::root(), "a")));
        assert_eq!(path("/").split(), None);
    }

    #[test]
    fn a_path_contains_what_is_below_it() {
        assert!(path("/a").contains(&path("/a")));
        assert!(path("/a").contains(&path("/a/b")));
        assert!(!path("/a").contains(&path("/ab")));
        assert!(path("/").contains(&path("/ab")));
    }

    #[test]
    fn names_are_the_last_segment_of_the_url() {
        for (u, name) in [
            ("http://h/x/a%20b.txt", Some("a b.txt")),
            ("http://h/x/dir/", Some("dir")),
            ("http://h/x/caf%C3%A9", Some("café")),
            // An encoded '/' does not split the name, and cannot be part of one.
            ("http://h/x/a%2Fb", Some("a%2Fb")),
            ("http://h/x/a%00b", Some("a%00b")),
            // Not UTF-8: shown as it is, so that two of them stay apart.
            ("http://h/x/caf%E9", Some("caf%E9")),
            ("http://h/x/100%", Some("100%")),
            // Where the last segment is empty, the one before counts.
            ("http://h/x//", Some("x")),
            ("http://h/x/y/?a=b", Some("y")),
            ("http://h/", None),
            ("http://h//", None),
        ] {
            assert_eq!(name_of(&url(u)).as_deref(), name, "{u}");
        }
    }
}
