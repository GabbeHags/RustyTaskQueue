//! Commands that only start another command, such as `nohup` or `Start-Process`,
//! and the condition of an `if` in a batch file. What they run is what counts.

use std::iter::Peekable;

use crate::script::{self, Dialect};

/// The command that is run in the end.
pub(crate) struct Inner {
    /// Empty when nothing is run.
    pub(crate) words: Vec<String>,
    /// It runs in another folder.
    pub(crate) moved: bool,
    /// It runs as a process of its own, whatever it is.
    pub(crate) process: bool,
    /// More arguments are added that cannot be read from the line.
    pub(crate) more: bool,
    /// It runs where its processes are not seen.
    pub(crate) elsewhere: bool,
    /// What was started, when the arguments that say what it runs cannot be
    /// read.
    pub(crate) hidden: Option<String>,
}

/// Options of a wrapper: those in `valued` take the next word, and those in
/// `moving` also change the folder.
struct Options {
    valued: &'static [&'static str],
    moving: &'static [&'static str],
}

/// Peels every wrapper off a command.
pub(crate) fn inner(words: &[String], dialect: Dialect) -> Inner {
    let mut inner = Inner {
        words: words.to_vec(),
        moved: false,
        process: false,
        more: false,
        elsewhere: false,
        hidden: None,
    };
    // Each step drops at least the wrapper's own name, so there are fewer steps
    // than letters. The limit also ends a step that drops nothing.
    for _ in 0..words.iter().map(String::len).sum::<usize>() {
        if inner.hidden.is_some() || !peel(&mut inner, dialect) {
            break;
        }
    }
    inner
}

fn peel(inner: &mut Inner, dialect: Dialect) -> bool {
    let Some(first) = inner.words.first() else {
        return false;
    };
    let name = first.trim_start_matches('@').to_ascii_lowercase();
    match dialect {
        Dialect::Cmd if name == "start" => start(inner),
        Dialect::PowerShell if matches!(name.as_str(), "start-process" | "saps" | "start") => {
            start_process(inner)
        }
        Dialect::PowerShell if matches!(name.as_str(), "invoke-command" | "icm") => {
            return invoke_command(inner);
        }
        Dialect::Sh | Dialect::Direct => {
            let name = name.rsplit('/').next().unwrap_or_default().to_string();
            return unix(inner, &name);
        }
        _ => return false,
    }
    true
}

/// `start ["title"] [/switches] [/d folder] command`. The title is already gone,
/// as only quotes tell it from a command.
fn start(inner: &mut Inner) {
    let mut words = std::mem::take(&mut inner.words).into_iter().skip(1);
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("/d") {
            inner.moved = true;
            words.next();
        } else if !(word.is_empty() || word == "\"\"" || word.starts_with('/')) {
            inner.words.push(word);
            break;
        }
    }
    inner.words.extend(words);
    inner.process = true;
}

/// PowerShell takes any start of a parameter's name. A comma shows that the word
/// is part of a list, such as `-File,a.ps1`.
fn parameter(word: &str) -> Option<String> {
    let name = word.strip_prefix('-')?.to_ascii_lowercase();
    (!name.is_empty() && !name.contains(',')).then_some(name)
}

fn start_process(inner: &mut Inner) {
    let mut words = std::mem::take(&mut inner.words)
        .into_iter()
        .skip(1)
        .peekable();
    let mut program = None;
    let mut arguments: Vec<String> = Vec::new();
    while let Some(word) = words.next() {
        let Some(name) = parameter(&word) else {
            if program.is_none() {
                program = Some(word);
            } else {
                list(word, &mut words, &mut arguments);
            }
            continue;
        };
        let is = |full: &str| full.starts_with(&name);
        if is("filepath") || name == "path" {
            program = words.next();
        } else if is("argumentlist") || name == "args" {
            if let Some(first) = words.next() {
                list(first, &mut words, &mut arguments);
            }
        } else if is("workingdirectory") {
            inner.moved = true;
            words.next();
        } else if [
            "verb",
            "windowstyle",
            "redirectstandardinput",
            "redirectstandardoutput",
            "redirectstandarderror",
            "credential",
            "environment",
        ]
        .iter()
        .any(|full| is(full))
        {
            words.next();
        }
    }
    inner.process = true;
    let Some(program) = program else {
        return;
    };
    // An array that is written out or kept in a variable.
    let unread = arguments.iter().any(|a| a == "@" || a.starts_with('$'));
    if unread && runs_scripts(&program) {
        inner.hidden = Some(format!("Start-Process {program}"));
        return;
    }
    let mut arguments: Vec<String> = arguments
        .iter()
        .flat_map(|a| a.split(','))
        .filter(|a| !a.is_empty())
        .map(|a| unquoted(a).to_string())
        .collect();
    // One word with spaces is the whole command line.
    if let [line] = &arguments[..]
        && line.contains(char::is_whitespace)
    {
        arguments = script::split(line, Dialect::PowerShell).concat();
    }
    if !unread {
        inner.words.push(program);
        inner.words.append(&mut arguments);
    } else {
        inner.words.push(program);
        inner.more = true;
    }
}

/// Without the quotes that a script puts around a path for the program that is
/// started. With a space in it they stay, as they keep it one argument.
fn unquoted(argument: &str) -> &str {
    argument
        .strip_prefix('"')
        .and_then(|a| a.strip_suffix('"'))
        .filter(|a| !a.contains(char::is_whitespace))
        .unwrap_or(argument)
}

/// Adds the values of a list, which commas hold together, from `word` on.
fn list(
    mut word: String,
    rest: &mut Peekable<impl Iterator<Item = String>>,
    list: &mut Vec<String>,
) {
    loop {
        let more = word.ends_with(',') || rest.peek().is_some_and(|next| next.starts_with(','));
        list.push(word);
        match rest.next_if(|_| more) {
            Some(next) => word = next,
            None => break,
        }
    }
}

/// Whether a program takes a script as an argument.
fn runs_scripts(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    ["cmd", "powershell", "pwsh", "sh", "bash", "py", "node"].contains(&name)
        || name.starts_with("python")
}

/// `Invoke-Command -FilePath x`, which runs a script in a session, on this
/// computer or another.
fn invoke_command(inner: &mut Inner) -> bool {
    let file = inner.words.iter().position(|word| {
        parameter(word).is_some_and(|name| name.len() > 1 && "filepath".starts_with(&name))
    });
    let Some(file) = file.and_then(|at| inner.words.get(at + 1)) else {
        return false;
    };
    inner.words = vec![file.clone()];
    inner.elsewhere = true;
    true
}

/// The wrappers of `sh`.
fn unix(inner: &mut Inner, name: &str) -> bool {
    const NONE: &[&str] = &[];
    let options = match name {
        "nohup" | "time" | "command" => Options {
            valued: NONE,
            moving: NONE,
        },
        "env" => Options {
            valued: &["-u", "--unset", "-S"],
            moving: &["-C", "--chdir"],
        },
        "timeout" => Options {
            valued: &["-s", "--signal", "-k", "--kill-after"],
            moving: NONE,
        },
        "sudo" => Options {
            valued: &[
                "-u", "--user", "-g", "--group", "-p", "-h", "-C", "-r", "-t", "-U",
            ],
            moving: &["-D", "--chdir", "-i"],
        },
        "nice" => Options {
            valued: &["-n", "--adjustment"],
            moving: NONE,
        },
        "xargs" => Options {
            valued: &[
                "-n",
                "-I",
                "-P",
                "-d",
                "-E",
                "-L",
                "-s",
                "-a",
                "--max-args",
                "--max-procs",
            ],
            moving: NONE,
        },
        _ => return false,
    };
    let mut words = std::mem::take(&mut inner.words)
        .into_iter()
        .skip(1)
        .peekable();
    while let Some(word) = words.peek() {
        // `command -v x` only says where x is.
        if name == "command" && matches!(word.as_str(), "-v" | "-V") {
            return false;
        }
        if options.moving.contains(&word.as_str()) {
            inner.moved = true;
            // `sudo -i` takes no value.
            if word != "-i" {
                words.next();
            }
        } else if options.valued.contains(&word.as_str()) {
            words.next();
        } else if !(word.starts_with('-') || (matches!(name, "env" | "sudo") && word.contains('=')))
        {
            break;
        }
        words.next();
    }
    // How long it may take comes before the command.
    if name == "timeout" {
        words.next();
    }
    inner.words = words.collect();
    inner.process = true;
    inner.more |= name == "xargs";
    true
}

/// How many words the condition of an `if` takes in a batch file, the `if`
/// itself included. `words` starts with the `if`.
pub(crate) fn condition(words: &[String]) -> usize {
    let is = |at: usize, wanted: &[&str]| {
        words
            .get(at)
            .is_some_and(|word| wanted.iter().any(|w| word.eq_ignore_ascii_case(w)))
    };
    let switches = words
        .iter()
        .skip(1)
        .take_while(|word| word.eq_ignore_ascii_case("/i") || word.eq_ignore_ascii_case("not"))
        .count();
    let at = 1 + switches;
    let taken = if is(at, &["errorlevel", "exist", "defined", "cmdextversion"]) {
        2
    } else {
        match words
            .get(at)
            .and_then(|word| Some((word, word.find("==")?)))
        {
            // `a==b` is one word. `a== b`, and `== b` after a left side that
            // was lost, are two.
            Some((word, from)) => 1 + usize::from(from + 2 == word.len()),
            None if words.get(at + 1).is_some_and(|w| w == "==") => 3,
            None if words.get(at + 1).is_some_and(|w| w.starts_with("==")) => 2,
            None if is(at + 1, &["equ", "neq", "lss", "leq", "gtr", "geq"]) => 3,
            None => 1,
        }
    };
    (at + taken).min(words.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    fn peeled(line: &str, dialect: Dialect) -> String {
        inner(&words(line), dialect).words.join(" ")
    }

    #[test]
    fn peels_wrappers() {
        for (line, left) in [
            ("nohup ./a.sh", "./a.sh"),
            ("/usr/bin/time -p cargo build", "cargo build"),
            ("env -i X=1 ./a.sh", "./a.sh"),
            ("timeout -k 5 60 cargo build", "cargo build"),
            ("sudo -u me -E ./a.sh", "./a.sh"),
            ("nice -n 5 cargo build", "cargo build"),
            ("command -p cargo build", "cargo build"),
            ("command -v cargo", ""),
            ("xargs -n 1 sh a.sh", "sh a.sh"),
            ("nohup timeout 60 nice ./a.sh", "./a.sh"),
            ("timeout 60", ""),
        ] {
            assert_eq!(peeled(line, Dialect::Sh), left, "{line}");
        }
        // Windows has another `timeout`.
        assert_eq!(peeled("timeout /t 5", Dialect::Cmd), "timeout /t 5");
        assert_eq!(peeled("start /wait /b cmd /c a", Dialect::Cmd), "cmd /c a");
        for (line, left) in [
            ("Start-Process a.cmd -Wait", "a.cmd"),
            ("Start-Process -Wait -FilePath a.cmd", "a.cmd"),
            ("start cargo -ArgumentList build -Wait", "cargo build"),
            (
                "Start-Process powershell -ArgumentList -File, a.ps1 -Wait",
                "powershell -File a.ps1",
            ),
            (
                "saps powershell -File,a.ps1 -NoNewWindow",
                "powershell -File a.ps1",
            ),
        ] {
            assert_eq!(peeled(line, Dialect::PowerShell), left, "{line}");
        }
    }

    #[test]
    fn knows_where_a_condition_ends() {
        for (line, taken) in [
            ("if exist x a", 3),
            ("if not errorlevel 1 a", 4),
            ("if defined X a", 3),
            ("if /i %X%==y a", 3),
            ("if %X% == y a", 4),
            ("if %X%== y a", 3),
            ("if %X% equ 1 a", 4),
            ("if exist", 2),
        ] {
            assert_eq!(condition(&words(line)), taken, "{line}");
        }
    }

    #[test]
    fn tells_apart_every_way_to_write_a_condition() {
        for (line, taken) in [
            ("if /I not exist x a", 5),
            ("if cmdextversion 2 a", 3),
            ("if a==b c", 2),
            ("if a== b c", 3),
            ("if == b c", 3),
            ("if ==b c", 2),
            ("if a == b c", 4),
            ("if a ==b c", 3),
            ("if not a == b c", 5),
            ("if not a ==b c", 4),
            ("if not a neq b c", 5),
            ("if a b c", 2),
        ] {
            assert_eq!(condition(&words(line)), taken, "{line}");
        }
    }

    /// The command left, then which of `moved`, `process`, `more` and
    /// `elsewhere` hold.
    fn told(line: &str, dialect: Dialect) -> (String, [bool; 4]) {
        let inner = inner(&words(line), dialect);
        assert_eq!(inner.hidden, None, "{line}");
        let flags = [inner.moved, inner.process, inner.more, inner.elsewhere];
        (inner.words.join(" "), flags)
    }

    const NO: bool = false;
    const YES: bool = true;

    #[test]
    fn says_how_a_wrapper_runs_its_command() {
        use Dialect::{Cmd, PowerShell, Sh};
        for (dialect, line, left, flags) in [
            (Sh, "a b", "a b", [NO, NO, NO, NO]),
            (Sh, "nohup a", "a", [NO, YES, NO, NO]),
            (Sh, "xargs a", "a", [NO, YES, YES, NO]),
            (Sh, "xargs nohup a", "a", [NO, YES, YES, NO]),
            (Sh, "xargs -I x --max-args 1 a", "a", [NO, YES, YES, NO]),
            (Sh, "command -V a", "", [NO, NO, NO, NO]),
            (Sh, "env -v a", "a", [NO, YES, NO, NO]),
            (Sh, "env -u X -S Y a", "a", [NO, YES, NO, NO]),
            (Sh, "env -C d a", "a", [YES, YES, NO, NO]),
            (Sh, "sudo -i a", "a", [YES, YES, NO, NO]),
            (Sh, "sudo -D d X=1 a b", "a b", [YES, YES, NO, NO]),
            (Sh, "nohup X=1 a", "X=1 a", [NO, YES, NO, NO]),
            (Cmd, "@START \"\" /b /D d a /x", "a /x", [YES, YES, NO, NO]),
            (Cmd, "start /wait", "", [NO, YES, NO, NO]),
            (PowerShell, "start a b c", "a b c", [NO, YES, NO, NO]),
            (PowerShell, "start a b, c -Wait", "a b c", [NO, YES, NO, NO]),
            (PowerShell, "start a b ,c", "a b c", [NO, YES, NO, NO]),
            (
                PowerShell,
                "start -Path a -Args b, c",
                "a b c",
                [NO, YES, NO, NO],
            ),
            (
                PowerShell,
                "start -Fi a -Arg b -Wait c",
                "a b c",
                [NO, YES, NO, NO],
            ),
            (
                PowerShell,
                "start -WorkingDirectory d a",
                "a",
                [YES, YES, NO, NO],
            ),
            (
                PowerShell,
                "start -WindowStyle Hidden a",
                "a",
                [NO, YES, NO, NO],
            ),
            (
                PowerShell,
                "start a -ArgumentList $x",
                "a",
                [NO, YES, YES, NO],
            ),
            // Each of these would read the same by position alone, were the
            // parameter or the comma missed, so the order is turned around.
            (PowerShell, "start x -Path a", "a", [NO, YES, NO, NO]),
            (PowerShell, "start -Args b a", "a b", [NO, YES, NO, NO]),
            (
                PowerShell,
                "start a -Args -x, -y",
                "a -x -y",
                [NO, YES, NO, NO],
            ),
            (
                PowerShell,
                "start a -Args -x ,-y",
                "a -x -y",
                [NO, YES, NO, NO],
            ),
            (PowerShell, "start -Wait", "", [NO, YES, NO, NO]),
            (
                PowerShell,
                "icm -ScriptBlock x -File a.ps1",
                "a.ps1",
                [NO, NO, NO, YES],
            ),
            (
                PowerShell,
                "Invoke-Command -fi a.ps1",
                "a.ps1",
                [NO, NO, NO, YES],
            ),
            (PowerShell, "icm -f a.ps1", "icm -f a.ps1", [NO, NO, NO, NO]),
            (
                PowerShell,
                "icm -Session s",
                "icm -Session s",
                [NO, NO, NO, NO],
            ),
            (
                PowerShell,
                "icm -FilePath",
                "icm -FilePath",
                [NO, NO, NO, NO],
            ),
        ] {
            assert_eq!(told(line, dialect), (left.to_string(), flags), "{line}");
        }
    }

    #[test]
    fn says_what_was_started_when_a_script_is_given_unread_arguments() {
        for (line, hidden) in [
            ("start cmd -ArgumentList $x", Some("Start-Process cmd")),
            ("start a.cmd -Args @", None),
            (
                "start C:\\py\\Python3.exe -Args @",
                Some("Start-Process C:\\py\\Python3.exe"),
            ),
        ] {
            let inner = inner(&words(line), Dialect::PowerShell);
            assert_eq!(inner.hidden.as_deref(), hidden, "{line}");
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;

    /// The wrappers, their options, and what comes near them.
    const WORDS: &[&str] = &[
        "start",
        "@start",
        "/d",
        "/b",
        "\"\"",
        "",
        "Start-Process",
        "saps",
        "-FilePath",
        "-Path",
        "-ArgumentList",
        "-Args",
        "-WorkingDirectory",
        "-Verb",
        "-Wait",
        "-",
        ",",
        "@",
        "$list",
        "Invoke-Command",
        "icm",
        "nohup",
        "/usr/bin/time",
        "command",
        "-v",
        "env",
        "X=1",
        "-C",
        "timeout",
        "-k",
        "sudo",
        "-i",
        "-u",
        "nice",
        "-n",
        "xargs",
        "cmd",
        "powershell",
        "python3.exe",
        "a.cmd",
        "-File,a.ps1",
        "\"-c a b\"",
        "a b",
    ];

    /// The words that a condition is told apart by.
    const CONDITION: &[&str] = &[
        "if",
        "/i",
        "not",
        "errorlevel",
        "exist",
        "defined",
        "cmdextversion",
        "==",
        "a==",
        "==b",
        "a==b",
        "equ",
        "geq",
        "a",
        "\"\"==\"\"",
        "",
    ];

    const PIECES: &[&str] = &[
        "a", "start", "-", "/", "\\", "=", "==", ",", " ", "\"", "'", "@", "$", ";", "&", "|", "{",
        "}",
    ];

    /// Words of a command, mostly ones that mean something in `known`.
    fn words(known: &'static [&'static str]) -> impl Strategy<Value = Vec<String>> {
        let word = prop_oneof![
            4 => select(known).prop_map(str::to_string),
            1 => crate::testing::text(PIECES),
        ];
        proptest::collection::vec(word, 0..12)
    }

    /// Wrappers of `sh`, each with options of its own.
    const WRAPPERS: &[&str] = &[
        "nohup",
        "/usr/bin/time -p",
        "command -p",
        "env -C d X=1",
        "timeout -k 5 60",
        "sudo -u me -i",
        "nice -n 5",
        "xargs -n 1",
    ];

    proptest! {
        #[test]
        fn any_stack_of_wrappers_leaves_the_command_it_wraps(
            wrappers in proptest::collection::vec(select(WRAPPERS), 0..6),
        ) {
            let line: Vec<String> = wrappers
                .iter()
                .copied()
                .chain(["cargo build --release"])
                .flat_map(|part| part.split(' '))
                .map(str::to_string)
                .collect();
            let inner = inner(&line, Dialect::Sh);
            prop_assert_eq!(inner.words.join(" "), "cargo build --release");
            prop_assert_eq!(inner.process, !wrappers.is_empty());
            prop_assert_eq!(inner.more, wrappers.contains(&"xargs -n 1"));
        }

        #[test]
        fn any_words_are_peeled_in_every_dialect(words in words(WORDS)) {
            for dialect in [Dialect::Direct, Dialect::Cmd, Dialect::PowerShell, Dialect::Sh] {
                inner(&words, dialect);
            }
        }

        /// A condition that took no word, or more than there are, would stop or
        /// break whoever skips past it.
        #[test]
        fn any_condition_ends_within_its_words(
            start in select(&["if", "IF", "@if"][..]),
            rest in words(CONDITION),
        ) {
            let mut words = vec![start.to_string()];
            words.extend(rest);
            let taken = condition(&words);
            prop_assert!((1..=words.len()).contains(&taken), "{taken} of {words:?}");
        }
    }
}
