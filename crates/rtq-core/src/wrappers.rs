//! Commands that only start another command, such as `nohup` or `Start-Process`,
//! and the condition of an `if` in a batch file. What they run is what counts.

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
    // Each step drops at least the wrapper's own name, so this ends.
    while inner.hidden.is_none() && peel(&mut inner, dialect) {}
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
    let mut at = 1;
    while let Some(word) = inner.words.get(at) {
        if word.eq_ignore_ascii_case("/d") {
            inner.moved = true;
            at += 2;
        } else if word.is_empty() || word == "\"\"" || word.starts_with('/') {
            at += 1;
        } else {
            break;
        }
    }
    inner.words.drain(..at.min(inner.words.len()));
    inner.process = true;
}

/// PowerShell takes any start of a parameter's name. A comma shows that the word
/// is part of a list, such as `-File,a.ps1`.
fn parameter(word: &str) -> Option<String> {
    let name = word.strip_prefix('-')?.to_ascii_lowercase();
    (!name.is_empty() && !name.contains(',')).then_some(name)
}

fn start_process(inner: &mut Inner) {
    let words = std::mem::take(&mut inner.words);
    let mut program = None;
    let mut arguments: Vec<String> = Vec::new();
    let mut at = 1;
    // The values of a list, which commas hold together.
    let list = |at: &mut usize, list: &mut Vec<String>| {
        while let Some(word) = words.get(*at) {
            list.push(word.clone());
            *at += 1;
            let more =
                word.ends_with(',') || words.get(*at).is_some_and(|next| next.starts_with(','));
            if !more {
                break;
            }
        }
    };
    while let Some(word) = words.get(at) {
        at += 1;
        let Some(name) = parameter(word) else {
            if program.is_none() {
                program = Some(word.clone());
            } else {
                at -= 1;
                list(&mut at, &mut arguments);
            }
            continue;
        };
        let is = |full: &str| full.starts_with(&name);
        if is("filepath") || name == "path" {
            program = words.get(at).cloned();
            at += 1;
        } else if is("argumentlist") || name == "args" {
            list(&mut at, &mut arguments);
        } else if is("workingdirectory") {
            inner.moved = true;
            at += 1;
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
            at += 1;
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
        .map(str::to_string)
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
    let mut at = 1;
    while let Some(word) = inner.words.get(at) {
        // `command -v x` only says where x is.
        if name == "command" && matches!(word.as_str(), "-v" | "-V") {
            inner.words.clear();
            return false;
        }
        if options.moving.contains(&word.as_str()) {
            inner.moved = true;
            // `sudo -i` takes no value.
            at += if word == "-i" { 1 } else { 2 };
        } else if options.valued.contains(&word.as_str()) {
            at += 2;
        } else if word.starts_with('-') || (matches!(name, "env" | "sudo") && word.contains('=')) {
            at += 1;
        } else {
            break;
        }
    }
    // How long it may take comes before the command.
    if name == "timeout" {
        at += 1;
    }
    inner.words.drain(..at.min(inner.words.len()));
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
    let mut at = 1;
    while is(at, &["/i", "not"]) {
        at += 1;
    }
    let taken = if is(at, &["errorlevel", "exist", "defined", "cmdextversion"]) {
        2
    } else {
        match words
            .get(at)
            .and_then(|word| Some((word, word.find("==")?)))
        {
            // `a== b`
            Some((word, from)) if from > 0 && from + 2 == word.len() => 2,
            // `a==b`
            Some((_, from)) if from > 0 => 1,
            // `== b`, after a left side that was lost.
            Some((word, _)) => 1 + usize::from(word == "=="),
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

    proptest! {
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
