//! Where a secret comes from. There is no option for one itself: other users of the computer can read
//! command lines.

use std::path::Path;

/// The secret in `file`, or else in the environment, with the space around it taken off. `what` it is
/// says the error.
pub fn read(
    what: &str,
    file: Option<&Path>,
    environment: Option<String>,
) -> Result<Option<String>, String> {
    let Some(file) = file else {
        let secret = environment.map(|s| s.trim().to_owned());
        return Ok(secret.filter(|s| !s.is_empty()));
    };
    let name = file.display();
    let secret = std::fs::read_to_string(file);
    let secret = secret.map_err(|e| format!("cannot read the {what} in {name}: {e}"))?;
    match secret.trim() {
        "" => Err(format!("there is no {what} in {name}, which is empty")),
        secret => Ok(Some(secret.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_comes_before_the_environment() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("token");
        std::fs::write(&file, "  from-file\n").unwrap();
        let environment = Some("from-environment ".to_owned());
        let found = read("token", Some(&file), environment.clone()).unwrap();
        assert_eq!(found.as_deref(), Some("from-file"));
        let found = read("token", None, environment).unwrap();
        assert_eq!(found.as_deref(), Some("from-environment"));
        assert_eq!(read("token", None, None), Ok(None));
        assert_eq!(read("token", None, Some(" ".into())), Ok(None));
    }

    /// Going on without it would be confusing at best.
    #[test]
    fn a_file_that_cannot_be_used_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let error = read("token", Some(&missing), Some("from-environment".into())).unwrap_err();
        assert!(error.contains("missing"), "{error}");
        let empty = directory.path().join("empty");
        std::fs::write(&empty, "\n").unwrap();
        assert!(read("token", Some(&empty), None).is_err());
    }
}
