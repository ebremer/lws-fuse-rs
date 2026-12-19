//! Who may use the drive.

use std::io;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use winfsp_wrs::{SecurityDescriptor, U16CStr, U16CString};

/// Lets the user who mounts the drive read it, and besides them only the system and administrators.
/// Other users of the computer would otherwise get at the storage with this user's credentials.
///
/// Only read, because writing is not implemented yet. WinFsp tells programs that the volume is
/// read-only, but leaves it to these rules to keep them from opening a file for writing.
pub fn private() -> io::Result<SecurityDescriptor> {
    let me = current_user()?;
    let rules = format!("O:{me}G:{me}D:P(A;;FRFX;;;SY)(A;;FRFX;;;BA)(A;;FRFX;;;{me})");
    let rules = U16CString::from_str(rules).map_err(io::Error::other)?;
    SecurityDescriptor::from_wstr(&rules).map_err(io::Error::other)
}

/// The security identifier of the user running this, such as `S-1-5-21-…-1001`.
fn current_user() -> io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle of the current process needs no closing, and the pointer is valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // A TOKEN_USER, followed by the identifier it points to, which has at most 68 bytes. As u64, so
    // that it is aligned.
    let mut user = [0u64; 32];
    let mut size = 0;
    // SAFETY: the token is open, and the buffer has the size stated.
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut size,
        )
    };
    let result = if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: the token is open, and not used after this.
    unsafe { CloseHandle(token) };
    result?;

    let mut text = std::ptr::null_mut();
    // SAFETY: the call above filled the buffer, which is aligned, with a TOKEN_USER that points into
    // it. The text is allocated by Windows, ends with a NUL, and is copied before it is freed.
    unsafe {
        let user = &*user.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let copy = U16CStr::from_ptr_str(text).to_string_lossy();
        LocalFree(text.cast());
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drive_belongs_to_the_current_user() {
        let out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let whoami = String::from_utf8_lossy(&out.stdout);
        let me = current_user().unwrap();
        assert!(me.starts_with("S-1-"), "{me}");
        assert!(whoami.contains(&format!("\"{me}\"")), "{me} in {whoami}");
        private().unwrap();
    }
}
