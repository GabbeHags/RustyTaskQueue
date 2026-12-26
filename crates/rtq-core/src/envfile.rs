//! The `NAME=VALUE` lines of an env file.
//!
//! Values are taken as written, without escapes or `$NAME` expansion, so that a
//! Windows path keeps its backslashes.

use anyhow::{Result, bail};

/// The variables of a file, in its order. An error names the line and never
/// repeats it, as it may hold a secret.
pub fn parse(text: &str) -> Result<Vec<(&str, &str)>> {
    let mut variables = Vec::new();
    // Windows editors and PowerShell start UTF-8 files with a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = variable(line) else {
            bail!("line {} is not NAME=VALUE", number + 1);
        };
        variables.push((name, value));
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
    use super::parse;

    #[test]
    fn values_are_taken_as_written() {
        let text = "\u{feff}# a comment\r\n\r\nPLAIN=one two\r\nexport EXPORTED = x=y \r\n\
                    WRAPPER=C:\\tools\\sccache.exe\r\nREF=$HOME/%USERPROFILE%\r\nEMPTY=\r\n\
                    HASH=a#b # comment\r\nQUOTED=\" a # b \" # comment\r\nSINGLE='say \"hi\"'\r\n";
        assert_eq!(
            parse(text).unwrap(),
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
