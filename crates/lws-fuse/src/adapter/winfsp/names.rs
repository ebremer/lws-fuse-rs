//! Names on Windows, which allows fewer characters in them than an LWS storage.
//!
//! A character that Windows forbids is shown as the one U+F000 further on, in Unicode's private use
//! area. WinFsp's own FUSE layer does the same, and so do Cygwin and WSL, whose programs show the
//! original.

use lws_fuse_core::StoragePath;
use winfsp_wrs::U16CStr;

const PRIVATE_USE: u32 = 0xF000;
/// The most UTF-16 units a name can have.
const LONGEST: usize = 255;

fn is_forbidden(c: char) -> bool {
    matches!(
        c,
        '\u{1}'..='\u{1f}' | '"' | '*' | ':' | '<' | '>' | '?' | '\\' | '|'
    )
}

/// How Windows is to show a name, or `None` if it is too long for it.
///
/// A `.` or space at the end is replaced too. Windows allows it, but most programs cannot open such a
/// file, since the system takes it off the names they give.
pub fn to_windows(name: &str) -> Option<String> {
    let last = name.chars().count() - 1;
    let shown = name.chars().enumerate().map(|(i, c)| {
        if is_forbidden(c) || (i == last && matches!(c, '.' | ' ')) {
            char::from_u32(PRIVATE_USE + u32::from(c)).unwrap_or(c)
        } else {
            c
        }
    });
    let shown: String = shown.collect();
    (shown.encode_utf16().count() <= LONGEST).then_some(shown)
}

/// The name that Windows shows as `shown`.
pub fn from_windows(shown: &str) -> String {
    let original = |c: char| {
        let replaced = u32::from(c)
            .checked_sub(PRIVATE_USE)
            .and_then(char::from_u32);
        replaced.filter(|o| is_forbidden(*o) || matches!(o, '.' | ' '))
    };
    shown.chars().map(|c| original(c).unwrap_or(c)).collect()
}

/// The path of a file that Windows calls `path`, such as `\docs\notes.txt`; `None` if there can be no
/// such file.
pub fn path_from_windows(path: &U16CStr) -> Option<StoragePath> {
    let path = path.to_string().ok()?;
    let mut found = StoragePath::root();
    for name in path.split('\\').filter(|name| !name.is_empty()) {
        found = found.child(&from_windows(name)).ok()?;
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use winfsp_wrs::{STATUS_SUCCESS, U16CString};

    #[test]
    fn forbidden_characters_are_replaced_and_restored() {
        for (name, shown) in [
            ("notes.txt", "notes.txt"),
            ("a:b.txt", "a\u{f03a}b.txt"),
            (
                r#"\"*<>?|"#,
                "\u{f05c}\u{f022}\u{f02a}\u{f03c}\u{f03e}\u{f03f}\u{f07c}",
            ),
            ("tab\t", "tab\u{f009}"),
            ("etc.", "etc\u{f02e}"),
            ("a b ", "a b\u{f020}"),
            (".hidden", ".hidden"),
            ("café 日本", "café 日本"),
        ] {
            assert_eq!(to_windows(name).as_deref(), Some(shown), "{name:?}");
            assert_eq!(from_windows(shown), name, "{shown:?}");
        }
    }

    /// So that a storage looks the same here as through the Java client, which uses that layer.
    #[test]
    fn the_same_characters_are_replaced_as_by_winfsps_fuse_layer() {
        super::super::load_driver().unwrap();
        for c in (1..=0x7f).map(char::from).filter(|c| *c != '/') {
            let name = format!("a{c}b");
            let path = CString::new(format!("/{name}")).unwrap();
            let mut shown = std::ptr::null_mut();
            // SAFETY: WinFsp's DLL is loaded. The path ends with a NUL, and the result, which WinFsp
            // allocates and ends with one too, is copied before it is given back.
            let shown = unsafe {
                let status =
                    winfsp_wrs_sys::FspPosixMapPosixToWindowsPathEx(path.as_ptr(), &mut shown, 1);
                assert_eq!(status, STATUS_SUCCESS);
                let copy = U16CStr::from_ptr_str(shown).to_string().unwrap();
                winfsp_wrs_sys::FspPosixDeletePath(shown.cast());
                copy
            };
            assert_eq!(format!(r"\{}", to_windows(&name).unwrap()), shown, "{c:?}");
        }
    }

    #[test]
    fn a_name_too_long_for_windows_is_not_shown() {
        assert!(to_windows(&"x".repeat(255)).is_some());
        assert!(to_windows(&"x".repeat(256)).is_none());
        assert!(to_windows(&"😀".repeat(128)).is_none(), "two units each");
    }

    #[test]
    fn paths_lead_to_the_storage() {
        for (path, expected) in [
            (r"\", "/"),
            (r"\docs\notes.txt", "/docs/notes.txt"),
            ("\\x\u{f03a}\\a\u{f05c}b", r"/x:/a\b"),
        ] {
            let path = U16CString::from_str(path).unwrap();
            let found = path_from_windows(&path).unwrap();
            assert_eq!(found.as_str(), expected);
        }
        let dots = U16CString::from_str(r"\a\..\b").unwrap();
        assert_eq!(path_from_windows(&dots), None);
        let half_a_character = U16CString::from_vec(vec![0x5c, 0xd83d]).unwrap();
        assert_eq!(path_from_windows(&half_a_character), None);
    }
}
