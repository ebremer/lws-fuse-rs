//! Starting the program itself.

use std::process::Command;

fn lws_fuse() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lws-fuse"))
}

#[test]
fn says_its_version() {
    let out = lws_fuse().arg("--version").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let version = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        version.trim(),
        concat!("lws-fuse ", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_log_that_is_not_on_a_terminal_has_no_color_codes() {
    let out = lws_fuse().env_remove("RUST_LOG").output().unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log.contains("ERROR"), "{log}");
    assert!(!log.contains('\u{1b}'), "{log:?}");
}

/// Where WinFsp's DLL cannot be found, as on a machine without WinFsp, the program must still start,
/// or it could not say what is missing. Without the delayed loading of `build.rs`, Windows refuses to
/// start it (`STATUS_DLL_NOT_FOUND`).
#[cfg(windows)]
#[test]
fn starts_where_the_winfsp_dll_cannot_be_found() {
    let system = std::env::var("SystemRoot").unwrap();
    let out = lws_fuse()
        .arg("--version")
        .env("PATH", format!(r"{system}\System32"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// WinFsp is needed to build the program on Windows, so it is there when this runs.
#[cfg(windows)]
#[test]
fn finds_the_installed_winfsp() {
    let out = lws_fuse().env_remove("RUST_LOG").output().unwrap();
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log.contains("Found WinFsp 2."), "{log}");
}
