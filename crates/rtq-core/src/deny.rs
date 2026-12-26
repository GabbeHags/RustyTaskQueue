//! The refusal file: patterns for commands that must not be added by mistake.
//! It guards against slips only. What a script does is not seen.

use anyhow::{Context, Result};
use regex_lite::Regex;

use crate::lookup::Found;

/// The first pattern in the file that matches the command line. The file has one
/// regular expression on each line; empty lines and lines starting with `#` are
/// skipped.
pub(crate) fn matching(file: &Found, command: &str) -> Result<Option<String>> {
    let mut found = None;
    // Editors and Windows PowerShell like to start a file with a byte order
    // mark, which would become part of the first pattern.
    let lines = file.text.trim_start_matches('\u{feff}').lines().enumerate();
    for (number, line) in lines {
        let pattern = line.trim();
        if pattern.is_empty() || pattern.starts_with('#') {
            continue;
        }
        // Every line is read, so that a mistake in one is found at once and not
        // only when the lines before it stop matching.
        let regex = Regex::new(pattern).with_context(|| {
            format!(
                "bad pattern on line {} of the refusal file {}",
                number + 1,
                file.path.display()
            )
        })?;
        if found.is_none() && regex.is_match(command) {
            found = Some(pattern.to_string());
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, command: &str) -> Result<Option<String>> {
        let file = Found {
            path: "refused".into(),
            text: text.into(),
        };
        matching(&file, command)
    }

    #[test]
    fn a_pattern_matches_anywhere_unless_it_is_anchored() {
        let text = "\u{feff}--all-targets\r\n# cargo\r\n\r\n  ^cargo build$  \r\n";
        let found = |command| check(text, command).unwrap();
        assert_eq!(found("cargo build").as_deref(), Some("^cargo build$"));
        assert_eq!(
            found("cargo test --all-targets").as_deref(),
            Some("--all-targets")
        );
        assert_eq!(found("cargo build -p rtq-core"), None);
    }

    #[test]
    fn a_bad_pattern_is_an_error() {
        let error = check("cargo\n(", "cargo build").unwrap_err();
        assert!(format!("{error:#}").contains("line 2"), "{error:#}");
    }
}
