//! Where an access token comes from. There is no option for the token itself: other users of the
//! computer can read command lines.

use std::path::Path;

/// The token in `file`, or else in the environment, with the space around it taken off.
pub fn find(file: Option<&Path>, environment: Option<String>) -> Result<Option<String>, String> {
    let Some(file) = file else {
        let token = environment.map(|t| t.trim().to_owned());
        return Ok(token.filter(|t| !t.is_empty()));
    };
    let name = file.display();
    let token = std::fs::read_to_string(file);
    let token = token.map_err(|e| format!("cannot read the token file {name}: {e}"))?;
    match token.trim() {
        "" => Err(format!("the token file {name} is empty")),
        token => Ok(Some(token.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_file_comes_before_the_environment() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("token");
        std::fs::write(&file, "  from-file\n").unwrap();
        let environment = Some("from-environment ".to_owned());
        let found = find(Some(&file), environment.clone()).unwrap();
        assert_eq!(found.as_deref(), Some("from-file"));
        let found = find(None, environment).unwrap();
        assert_eq!(found.as_deref(), Some("from-environment"));
    }

    #[test]
    fn without_a_token_access_is_anonymous() {
        assert_eq!(find(None, None), Ok(None));
        assert_eq!(find(None, Some(" ".into())), Ok(None));
    }

    /// Going on without it would be confusing at best.
    #[test]
    fn a_token_file_that_cannot_be_used_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let error = find(Some(&missing), Some("from-environment".into())).unwrap_err();
        assert!(error.contains("missing"), "{error}");
        let empty = directory.path().join("empty");
        std::fs::write(&empty, "\n").unwrap();
        assert!(find(Some(&empty), None).is_err());
    }
}
