//! The refusal file: patterns for commands that must not be added by mistake.
//! It guards against slips only. What a script does is not seen.

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::lookup::Found;

/// A larger file is not kept, so that a task cannot fill the disk or the page.
const LIMIT: usize = 256 * 1024;

/// The refusal file that a command was checked against, as it was then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub path: String,
    /// `None` when the file is too large to keep.
    pub text: Option<String>,
    /// The task was added with `--force`.
    pub forced: bool,
    /// The line, counted from 1, of the pattern that matched.
    pub matched: Option<usize>,
}

impl Refusal {
    pub(crate) fn new(file: &Found, forced: bool, matched: Option<usize>) -> Refusal {
        let text = without_mark(&file.text);
        Refusal {
            path: file.path.display().to_string(),
            text: (text.len() <= LIMIT).then(|| text.to_string()),
            forced,
            matched,
        }
    }
}

/// Editors and Windows PowerShell like to start a file with a byte order mark,
/// which would become part of the first pattern.
fn without_mark(text: &str) -> &str {
    text.trim_start_matches('\u{feff}')
}

/// The first pattern in the file that matches the command line, with its line
/// number. The file has one regular expression on each line; empty lines and
/// lines starting with `#` are skipped.
pub(crate) fn matching(file: &Found, command: &str) -> Result<Option<(usize, String)>> {
    let mut found = None;
    let lines = without_mark(&file.text).lines().enumerate();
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
            found = Some((number + 1, pattern.to_string()));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, command: &str) -> Result<Option<(usize, String)>> {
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
        assert_eq!(found("cargo build"), Some((4, "^cargo build$".into())));
        assert_eq!(
            found("cargo test --all-targets"),
            Some((1, "--all-targets".into()))
        );
        assert_eq!(found("cargo build -p rtq-core"), None);
    }

    #[test]
    fn the_text_is_kept_up_to_256_kib() {
        // Written out, so that a change to the limit is noticed.
        let largest = 256 * 1024;
        let kept = |length| {
            let file = Found {
                path: "refused".into(),
                text: "a".repeat(length),
            };
            Refusal::new(&file, false, None).text.map(|text| text.len())
        };
        assert_eq!(kept(largest), Some(largest));
        assert_eq!(kept(largest + 1), None);
    }

    #[test]
    fn a_bad_pattern_is_an_error() {
        let error = check("cargo\n(", "cargo build").unwrap_err();
        assert!(format!("{error:#}").contains("line 2"), "{error:#}");
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use regex::Regex;

    use super::*;

    const PIECES: &[&str] = &[
        "cargo", "build", " ", "\n", "\r\n", "#", "^", "$", ".", "*", "+", "(", ")", "[", "]", "{",
        "}", "|", "\\", "?", "\u{feff}", "ö", "\\w", "\\b", "(?i)",
    ];

    /// Lines that are good patterns, comments or empty, so that some match.
    const LINES: &[&str] = &[
        "cargo",
        "^cargo",
        "build$",
        "  --release  ",
        ".*",
        "a|b",
        "(?i)örn",
        r"\w+",
        r"\brm\b",
        "# cargo",
        "",
        "\t",
    ];

    fn check(text: &str, command: &str) -> Result<Option<(usize, String)>> {
        let file = Found {
            path: "refused".into(),
            text: text.into(),
        };
        matching(&file, command)
    }

    proptest! {
        // The texts are large, so a few cases are enough.
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn a_file_is_kept_whole_and_without_its_mark_or_not_at_all(
            // It also has to compile with a mutant that makes the limit tiny.
            length in LIMIT.saturating_sub(4)..LIMIT + 4,
            mark in prop_oneof![Just(""), Just("\u{feff}")],
        ) {
            let text = "a".repeat(length);
            let file = Found {
                path: "refused".into(),
                text: format!("{mark}{text}"),
            };
            let kept = Refusal::new(&file, false, None).text;
            prop_assert_eq!(kept, (length <= LIMIT).then_some(text));
        }
    }

    proptest! {
        #[test]
        fn any_file_and_command_are_checked_or_refused(
            text in crate::testing::text(PIECES),
            command in crate::testing::text(PIECES),
        ) {
            let _ = check(&text, &command);
        }

        #[test]
        fn the_line_number_points_at_the_first_pattern_that_matches(
            lines in proptest::collection::vec(proptest::sample::select(LINES), 0..8),
            end in prop_oneof![Just("\n"), Just("\r\n")],
            mark in prop_oneof![Just(""), Just("\u{feff}")],
            command in "(cargo|build| |a|b|--release|x|rm|ärm|ÖRN){0,6}",
        ) {
            let found = check(&format!("{mark}{}", lines.join(end)), &command).unwrap();
            let first = lines.iter().position(|line| {
                let pattern = line.trim();
                !pattern.is_empty()
                    && !pattern.starts_with('#')
                    && Regex::new(pattern).unwrap().is_match(&command)
            });
            let expected = first.map(|at| (at + 1, lines[at].trim().to_string()));
            prop_assert_eq!(found, expected);
        }
    }
}
