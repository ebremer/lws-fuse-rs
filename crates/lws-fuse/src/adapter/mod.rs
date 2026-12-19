//! The operating systems' filesystem drivers. An adapter only translates types and error codes;
//! what the filesystem does is up to `lws-fuse-core`.

#[cfg(unix)]
pub mod fuse;
#[cfg(windows)]
pub mod winfsp;
