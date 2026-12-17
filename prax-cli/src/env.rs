//! Variable lookup for `${VAR}` references in `prax.toml`: the process
//! environment first, then a `.env` file in the project directory.
//!
//! `.env` is read, never loaded into the process environment, so a value
//! the environment already sets always wins and nothing else changes.

use std::path::Path;

/// The value of `name` from the environment, else from `<dir>/.env`. An
/// empty value counts as unset.
pub fn var_in(dir: &Path, name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name)
        && !value.is_empty()
    {
        return Some(value);
    }
    dotenv_var(&dir.join(".env"), name)
}

/// The value `name` has in the `.env` file at `path`, if it sets one.
pub fn dotenv_var(path: &Path, name: &str) -> Option<String> {
    let entries = dotenvy::from_path_iter(path).ok()?;
    let mut found = None;
    for (key, value) in entries.flatten() {
        if key == name && !value.is_empty() {
            // The last assignment wins, as when the file is sourced.
            found = Some(value);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_values_are_read_and_the_last_assignment_wins() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "# comment\nPRAX_ENV_TEST_A=one\nexport PRAX_ENV_TEST_B=\"two words\"\n\
             PRAX_ENV_TEST_A=three\nPRAX_ENV_TEST_EMPTY=\n",
        )
        .unwrap();
        assert_eq!(
            var_in(dir.path(), "PRAX_ENV_TEST_A").as_deref(),
            Some("three")
        );
        assert_eq!(
            var_in(dir.path(), "PRAX_ENV_TEST_B").as_deref(),
            Some("two words")
        );
        assert_eq!(var_in(dir.path(), "PRAX_ENV_TEST_EMPTY"), None);
        assert_eq!(var_in(dir.path(), "PRAX_ENV_TEST_MISSING"), None);
        // No .env at all.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(var_in(empty.path(), "PRAX_ENV_TEST_A"), None);
    }
}
