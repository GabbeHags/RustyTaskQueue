//! The `NAME=VALUE` and `prepend NAME=FOLDER` lines of an env file.
//!
//! Values are taken as written, without escapes or `$NAME` expansion, so that a
//! Windows path keeps its backslashes.

use anyhow::{Result, bail};

use crate::model::is_secret_name;
use crate::platform::PATH_LIST_SEPARATOR;

/// What a line does to the variable it names.
#[derive(Debug, PartialEq, Eq)]
pub enum Change<'a> {
    Set(&'a str),
    /// A folder to put in front of a list of folders, such as `PATH`.
    Prepend(&'a str),
}

/// The lines of a file, in its order: the name of each and what it does. An
/// error names the line and never repeats it, as it may hold a secret.
pub fn parse(text: &str) -> Result<Vec<(&str, Change<'_>)>> {
    let mut variables = Vec::new();
    // Windows editors and PowerShell start UTF-8 files with a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        // The space keeps this apart from any `NAME=VALUE` line.
        let (line, prepend) = match line.strip_prefix("prepend ") {
            Some(rest) => (rest.trim_start(), true),
            None => (line, false),
        };
        let number = number + 1;
        let Some((name, value)) = variable(line) else {
            bail!("line {number} is not NAME=VALUE");
        };
        if !prepend {
            variables.push((name, Change::Set(value)));
            continue;
        }
        // An empty entry in `PATH` means the current folder.
        if value.is_empty() || value.contains(PATH_LIST_SEPARATOR) {
            bail!("line {number} needs one folder");
        }
        // What is added is saved and shown, so it must not be a secret.
        if is_secret_name(name) {
            bail!("line {number} adds to a variable that is hidden as a secret");
        }
        variables.push((name, Change::Prepend(value)));
    }
    Ok(variables)
}

fn variable(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    if name.is_empty() || name.contains(|c: char| c.is_whitespace() || c == '\0') {
        return None;
    }
    let value = value.trim();
    if value.contains('\0') {
        return None;
    }
    for quote in ['"', '\''] {
        if let Some(rest) = value.strip_prefix(quote) {
            let (inside, after) = rest.split_once(quote)?;
            let after = after.trim_start();
            return (after.is_empty() || after.starts_with('#')).then_some((name, inside));
        }
    }
    // A comment needs a space before it: `#` is common inside a value.
    let end = value
        .match_indices('#')
        .find(|(at, _)| value[..*at].ends_with(char::is_whitespace))
        .map_or(value.len(), |(at, _)| at);
    Some((name, value[..end].trim_end()))
}

#[cfg(test)]
mod tests {
    use super::{Change, PATH_LIST_SEPARATOR, parse};

    #[test]
    fn values_are_taken_as_written() {
        let text = "\u{feff}# a comment\r\n\r\nPLAIN=one two\r\nexport EXPORTED = x=y \r\n\
                    WRAPPER=C:\\tools\\sccache.exe\r\nREF=$HOME/%USERPROFILE%\r\nEMPTY=\r\n\
                    HASH=a#b # comment\r\nQUOTED=\" a # b \" # comment\r\nSINGLE='say \"hi\"'\r\n";
        let set: Vec<_> = parse(text)
            .unwrap()
            .into_iter()
            .map(|(name, change)| match change {
                Change::Set(value) => (name, value),
                Change::Prepend(_) => panic!("{name} was not set"),
            })
            .collect();
        assert_eq!(
            set,
            [
                ("PLAIN", "one two"),
                ("EXPORTED", "x=y"),
                ("WRAPPER", "C:\\tools\\sccache.exe"),
                ("REF", "$HOME/%USERPROFILE%"),
                ("EMPTY", ""),
                ("HASH", "a#b"),
                ("QUOTED", " a # b "),
                ("SINGLE", "say \"hi\""),
            ]
        );
    }

    #[test]
    fn a_folder_can_be_added_in_front() {
        let text = "prepend PATH=tools\\bin # ours\nprepend  LIB = \"a b\"\nprepend=1";
        assert_eq!(
            parse(text).unwrap(),
            [
                ("PATH", Change::Prepend("tools\\bin")),
                ("LIB", Change::Prepend("a b")),
                ("prepend", Change::Set("1")),
            ]
        );
    }

    #[test]
    fn an_added_folder_is_one_and_not_a_secret() {
        for (bad, says) in [
            ("prepend PATH".to_string(), "is not NAME=VALUE"),
            ("prepend PATH=".to_string(), "needs one folder"),
            (
                format!("prepend PATH=a{PATH_LIST_SEPARATOR}b"),
                "needs one folder",
            ),
            (
                "prepend API_KEY=hidden-text".to_string(),
                "adds to a variable that is hidden as a secret",
            ),
        ] {
            let said = parse(&bad).unwrap_err().to_string();
            assert_eq!(said, format!("line 1 {says}"), "{bad}");
        }
    }

    #[test]
    fn a_bad_line_is_named_without_its_text() {
        for bad in [
            "hidden-text",
            "=hidden-text",
            "A B=hidden-text",
            "A=\"hidden-text",
            "A='hidden-text' more",
        ] {
            let said = parse(&format!("OK=1\n{bad}\n")).unwrap_err().to_string();
            assert_eq!(said, "line 2 is not NAME=VALUE", "{bad}");
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Change, parse};

    const PIECES: &[&str] = &[
        "A", "TOKEN", "=", " ", "\t", "\n", "\r\n", "#", "\"", "'", "export ", "prepend ", ";",
        ":", "\0", "\u{feff}",
    ];

    /// A value as a line can hold it, and the line's text for it.
    fn value() -> impl Strategy<Value = (String, String)> {
        let any = || "[^\\n\\x00]{0,20}";
        let quoted = (any(), prop_oneof![Just('"'), Just('\'')])
            .prop_filter("the quote ends the value", |(value, quote)| {
                !value.contains(*quote)
            })
            .prop_map(|(value, quote)| (value.clone(), format!("{quote}{value}{quote}")));
        let bare = any()
            .prop_filter("has to be quoted", |value: &String| {
                let comment = value
                    .match_indices('#')
                    .any(|(at, _)| value[..at].ends_with(char::is_whitespace));
                value.trim() == value && !value.starts_with(['"', '\'']) && !comment
            })
            .prop_map(|value| (value.clone(), value));
        prop_oneof![quoted, bare]
    }

    proptest! {
        #[test]
        fn a_written_line_reads_back(
            // A `#` in front makes the line a comment.
            name in "[\\p{L}_][^\\s=\\x00]{0,12}",
            (value, written) in value(),
            export in prop_oneof![Just(""), Just("export ")],
        ) {
            let line = format!("{export}{name}={written}");
            let read = parse(&line);
            prop_assert!(read.is_ok(), "{line:?}: {read:?}");
            prop_assert_eq!(
                read.unwrap(),
                vec![(name.as_str(), Change::Set(value.as_str()))]
            );
        }

        /// The text of a line may hold a secret, so an error is one of these
        /// and nothing else.
        #[test]
        fn an_error_never_repeats_the_line(text in crate::testing::text(PIECES)) {
            let Err(error) = parse(&text) else {
                return Ok(());
            };
            let said = error.to_string();
            let known = (1..=text.lines().count()).any(|line| {
                [
                    "is not NAME=VALUE",
                    "needs one folder",
                    "adds to a variable that is hidden as a secret",
                ]
                .iter()
                .any(|what| said == format!("line {line} {what}"))
            });
            prop_assert!(known, "{said}");
        }
    }
}
