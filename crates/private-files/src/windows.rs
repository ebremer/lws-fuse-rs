//! What the standard library cannot do: creating files and directories with access rules of their own, and files with
//! gaps.

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Full access for the user running this, the system and administrators, and nothing for anybody else,
/// in the language that Windows has for that (SDDL). If `inherited` is set, what is created in the
/// directory later gets the same.
pub fn access_rules(inherited: bool) -> io::Result<String> {
    let me = current_user()?;
    let flags = if inherited { "OICI" } else { "" };
    let rule = |who: &str| format!("(A;{flags};FA;;;{who})");
    Ok(format!("D:P{}{}{}", rule("SY"), rule("BA"), rule(&me)))
}

/// The security identifier of the user running this, such as `S-1-5-21-…-1001`.
pub fn current_user() -> io::Result<String> {
    let mut token: HANDLE = null_mut();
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

    let mut text = null_mut();
    // SAFETY: the call above filled the buffer, which is aligned, with a TOKEN_USER that points into
    // it. The text is allocated by Windows, ends with a NUL, and is copied before it is freed.
    unsafe {
        let user = &*user.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let copy = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(copy)
    }
}

pub fn create_new(path: &Path) -> io::Result<File> {
    let path = with_nul(path)?;
    let rules = Rules::new(&access_rules(false)?)?;
    let attributes = rules.attributes();
    // SAFETY: the path ends with a NUL, and the attributes and what they point to live until the call
    // is over.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, // as the standard library
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is open, and nobody else has it.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) }.into())
}

pub fn create_dir(directory: &Path) -> io::Result<()> {
    let path = with_nul(directory)?;
    let rules = Rules::new(&access_rules(true)?)?;
    // SAFETY: as above.
    let created = unsafe { CreateDirectoryW(path.as_ptr(), &rules.attributes()) };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A path as Windows takes it. One that is absolute may be longer than 260 characters.
/// Has a file take no space for what is never written to it.
pub fn make_sparse(file: &File) -> io::Result<()> {
    let mut returned = 0;
    // SAFETY: the handle is open, the call needs no buffers, and the last pointer but one is valid.
    let made = unsafe {
        let (file, none) = (file.as_raw_handle(), null_mut());
        DeviceIoControl(
            file,
            FSCTL_SET_SPARSE,
            null(),
            0,
            none,
            0,
            &mut returned,
            null_mut(),
        )
    };
    if made == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn with_nul(path: &Path) -> io::Result<Vec<u16>> {
    let path = std::path::absolute(path)?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let plain = wide.get(1) == Some(&u16::from(b':'));
    if plain && wide.len() > 240 {
        wide.splice(0..0, r"\\?\".encode_utf16());
    }
    wide.push(0);
    Ok(wide)
}

/// Access rules as Windows wants them for a new file or directory.
struct Rules(PSECURITY_DESCRIPTOR);

impl Rules {
    fn new(text: &str) -> io::Result<Self> {
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut rules = null_mut();
        // SAFETY: the text ends with a NUL, and the pointers are valid. The size is not asked for.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut rules,
                null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(rules))
    }

    /// Only to be used as long as this lives.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Rules {
    fn drop(&mut self) {
        // SAFETY: Windows allocated it for this, and nothing uses it any more.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_with_gaps_takes_no_space_for_them() {
        use std::io::{Seek, SeekFrom, Write};
        use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large");
        let mut file = create_new(&path).unwrap();
        crate::set_len_sparse(&file, 1 << 33).unwrap();
        file.seek(SeekFrom::Start(1 << 32)).unwrap();
        file.write_all(b"here").unwrap();
        file.sync_all().unwrap();
        let mut high = 0;
        let name = with_nul(&path).unwrap();
        // SAFETY: the name ends with a zero, and the pointer is valid.
        let low = unsafe { GetCompressedFileSizeW(name.as_ptr(), &mut high) };
        assert_eq!(high, 0);
        assert!(low < 1 << 20, "{low}");
        assert_eq!(file.metadata().unwrap().len(), 1 << 33);
    }

    #[test]
    fn the_current_user_is_who_windows_says() {
        let out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        let whoami = String::from_utf8_lossy(&out.stdout);
        let me = current_user().unwrap();
        assert!(me.starts_with("S-1-"), "{me}");
        assert!(whoami.contains(&format!("\"{me}\"")), "{me} in {whoami}");
    }

    #[test]
    fn a_long_path_can_be_used() {
        let directory = tempfile::tempdir().unwrap();
        let deep = directory.path().join("d".repeat(120)).join("e".repeat(120));
        crate::create_dir_all(&deep).unwrap();
        crate::write_new(&deep.join("file"), b"x").unwrap();
        crate::replace(&deep.join("file"), b"y").unwrap();
        assert_eq!(std::fs::read(deep.join("file")).unwrap(), b"y");
        assert!(with_nul(Path::new("a\0b")).is_err());
    }
}
