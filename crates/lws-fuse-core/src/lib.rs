//! A [W3C Linked Web Storage](https://w3c.github.io/lws-protocol/lws10-core/) storage as a
//! filesystem, independent of any FUSE driver.
//!
//! All of the client's behavior belongs here. The adapters in the `lws-fuse` crate only translate
//! between this crate and the operating system's filesystem driver, so everything here can be
//! tested without one.

#![forbid(unsafe_code)]

pub mod auth;
mod error;
mod path;
pub mod storage;
pub mod vfs;

pub use error::{Error, ErrorKind, Result};
pub use path::StoragePath;
