//! Starting the program itself.

use std::process::Command;

fn lws_fuse() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lws-fuse"));
    command.env_remove("RUST_LOG").env_remove("LWS_TOKEN");
    command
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

/// A URL with nothing behind it, which is found out before anything is mounted.
#[test]
fn what_goes_wrong_is_logged_without_color_codes() {
    let out = lws_fuse()
        .args(["mount", "ftp://storage.example/"])
        .output();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(1));
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log.contains("ERROR"), "{log}");
    assert!(log.contains("ftp://storage.example/"), "{log}");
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

/// A condition of WinFsp's licence.
#[cfg(windows)]
#[test]
fn the_help_names_winfsp() {
    for arguments in [&["--help"][..], &["mount", "--help"]] {
        let out = lws_fuse().args(arguments).output().unwrap();
        let help = String::from_utf8(out.stdout).unwrap();
        let notice = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos";
        assert!(help.contains(notice), "{help}");
        assert!(help.contains("https://github.com/winfsp/winfsp"), "{help}");
    }
}
