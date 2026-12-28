//! What a task's exit code usually means. The code is the task's own, so this
//! goes by the conventions of programs, never by the exit codes of `rtq`. No side
//! effects.

use crate::model::{Spec, State};

/// The exit code of a task as its view shows it: the number, in hex too for a
/// Windows status, and what it usually means when that is known.
pub(crate) fn shown(spec: &Spec, state: State, code: i32) -> String {
    let bits = code.cast_unsigned();
    // Small negative numbers, such as -1, are not statuses.
    let mut text = if (0x8000_0000..0xF000_0000).contains(&bits) {
        format!("{code} (0x{bits:08X})")
    } else {
        code.to_string()
    };
    // A cancelled task was ended by rtq, so its code says nothing about it.
    if matches!(state, State::Succeeded | State::Failed)
        && let Some(meaning) = meaning(spec, code)
    {
        text.push_str(": ");
        text.push_str(meaning);
    }
    text
}

fn meaning(spec: &Spec, code: i32) -> Option<&'static str> {
    let shells = ["cmd", "sh", "bash", "dash", "zsh", "powershell", "pwsh"];
    let program = spec.command.first().map(|word| name(word));
    // A shell passes on the code of what it runs, so look at all of its words.
    let through_shell = spec.shell
        || program.as_ref().is_some_and(|(stem, ext)| {
            shells.contains(&stem.as_str()) || ["cmd", "bat", "sh"].contains(&ext.as_str())
        });
    let line = spec.command_line();
    let words: Vec<(String, String)> = if through_shell {
        line.split(|c: char| c.is_whitespace() || "&|;()<>\"'".contains(c))
            .filter(|word| !word.is_empty())
            .map(name)
            .collect()
    } else {
        program.into_iter().collect()
    };
    let runs = |stems: &[&str], exts: &[&str]| {
        words
            .iter()
            .any(|(stem, ext)| stems.contains(&stem.as_str()) || exts.contains(&ext.as_str()))
    };
    let cmd = || (cfg!(windows) && spec.shell) || runs(&["cmd"], &["cmd", "bat"]);
    let unix =
        || (cfg!(not(windows)) && spec.shell) || runs(&["sh", "bash", "dash", "zsh"], &["sh"]);

    Some(match code.cast_unsigned() {
        0 => "succeeded",
        1 => "usually a general failure; see the output",
        8 if runs(&["ctest"], &[]) => "usually some tests failed",
        101 => "usually a Rust panic, or a cargo build or test that failed",
        126 if unix() => "usually a command that could not be run",
        127 if unix() => "usually a command that was not found",
        9009 if cmd() => "usually a command that was not found",
        0xC000_0005 => "usually a crash: access violation",
        0xC000_00FD => "usually a crash: stack overflow",
        0xC000_0135 => "usually a needed DLL that was not found",
        0xC000_013A => "usually stopped with Ctrl+C",
        0xC000_0409 => "usually a crash: fail-fast, for example abort",
        _ => return None,
    })
}

/// The name and extension of the file a word names, in lower case. `.exe` is
/// left out, as it says nothing about the program.
fn name(word: &str) -> (String, String) {
    let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let file = file.to_ascii_lowercase();
    let file = file.strip_suffix(".exe").unwrap_or(&file);
    match file.rsplit_once('.') {
        Some((stem, ext)) => (stem.into(), ext.into()),
        None => (file.into(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: &[&str], shell: bool) -> Spec {
        Spec {
            command: command.iter().map(ToString::to_string).collect(),
            shell,
            ..Spec::default()
        }
    }

    fn failed(command: &[&str], shell: bool, code: i32) -> String {
        shown(&spec(command, shell), State::Failed, code)
    }

    #[test]
    fn explains_common_codes() {
        assert_eq!(
            failed(&["cargo", "test"], false, 101),
            "101: usually a Rust panic, or a cargo build or test that failed"
        );
        assert_eq!(
            failed(&["x"], false, 1),
            "1: usually a general failure; see the output"
        );
        assert_eq!(
            shown(&spec(&["x"], false), State::Succeeded, 0),
            "0: succeeded"
        );
    }

    #[test]
    fn says_nothing_about_other_codes() {
        for code in [2, 42, 121, 124, 125, 127, -1] {
            assert_eq!(failed(&["x.exe"], false, code), code.to_string());
        }
    }

    #[test]
    fn shows_windows_statuses_in_hex() {
        assert_eq!(
            failed(&["x"], false, -1_073_741_819),
            "-1073741819 (0xC0000005): usually a crash: access violation"
        );
        // A C++ exception, which has no reason listed.
        assert_eq!(
            failed(&["x"], false, -529_697_949),
            "-529697949 (0xE06D7363)"
        );
    }

    #[test]
    fn some_codes_depend_on_the_program() {
        let tests = "8: usually some tests failed";
        assert_eq!(failed(&[r"C:\cmake\bin\CTest.exe"], false, 8), tests);
        assert_eq!(failed(&["cmake --build . && ctest"], true, 8), tests);
        assert_eq!(failed(&["cmd", "/c", "ctest"], false, 8), tests);
        // A word that is only an argument of the program says nothing.
        assert_eq!(failed(&["grep", "ctest"], false, 8), "8");

        let missing = "usually a command that was not found";
        assert!(failed(&["build.cmd"], false, 9009).ends_with(missing));
        assert!(failed(&["bash", "-c", "nope"], false, 127).ends_with(missing));
        assert!(failed(&["./build.sh"], false, 127).ends_with(missing));
        assert_eq!(failed(&["x"], false, 9009), "9009");
        assert_eq!(failed(&["x"], false, 126), "126");

        let unknown = failed(&["nope"], true, if cfg!(windows) { 127 } else { 9009 });
        assert!(!unknown.contains(':'), "{unknown}");
    }

    #[test]
    fn a_cancelled_task_has_no_reason() {
        assert_eq!(shown(&spec(&["x"], false), State::Cancelled, 1), "1");
    }
}
