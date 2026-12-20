//! Delay-loads WinFsp's DLL. It is not on the `PATH`, and may not be installed at all: linked the
//! usual way, the program would not even start, and Windows would show a loader error. Delayed, the
//! program starts, and `adapter::winfsp::load_driver` finds the DLL or says what is missing.
//!
//! It also gives the threads that WinFsp starts, and the main thread, more stack than the 1 MiB of a program on
//! Windows. They wait there for the work of each call, which takes many steps, each with what it keeps: in a build
//! for debugging, more than that.

use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let target = |name: &str| env::var(format!("CARGO_CFG_TARGET_{name}")).unwrap_or_default();
    if target("OS") != "windows" || target("ENV") != "msvc" {
        return;
    }
    let dll = match target("ARCH").as_str() {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        other => panic!("WinFsp has no DLL for {other}"),
    };
    println!("cargo::rustc-link-lib=dylib=delayimp");
    println!("cargo::rustc-link-arg-bins=/DELAYLOAD:{dll}");
    // Only reserved: memory is taken as it is used.
    println!("cargo::rustc-link-arg-bins=/STACK:{}", 8 << 20);
}
