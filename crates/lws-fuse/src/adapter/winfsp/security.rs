//! Who may use the drive.

use std::io;

use private_files::{access_rules, current_user};
use winfsp_wrs::{SecurityDescriptor, U16CString};

/// Lets the user who mounts the drive use it, and besides them only the system and administrators.
/// Other users of the computer would otherwise get at the storage with this user's credentials. What
/// this user may do in the storage is up to the server.
pub fn private() -> io::Result<SecurityDescriptor> {
    let (me, rules) = (current_user()?, access_rules(false)?);
    let rules = U16CString::from_str(format!("O:{me}G:{me}{rules}")).map_err(io::Error::other)?;
    SecurityDescriptor::from_wstr(&rules).map_err(io::Error::other)
}
