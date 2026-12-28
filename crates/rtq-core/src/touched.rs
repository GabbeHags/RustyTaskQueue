//! Which variables of a task it seems to use, out of the many it was given.
//!
//! Nothing tells what a program reads from its own environment, so this is a
//! guess, and every variable comes with why it is listed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;

use crate::model::Spec;
use crate::processes::{Tree, name_key};
use crate::script::Script;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Touched {
    pub name: String,
    pub reasons: Vec<String>,
}

/// How a text names a variable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    /// `%NAME%` and `!NAME!`.
    Cmd,
    /// `$NAME` and `${NAME}`.
    Sh,
    /// `$env:NAME`. A plain `$NAME` is a variable of PowerShell's own.
    PowerShell,
    Python,
    JavaScript,
}

/// A command line may be read by any shell.
const ANY_SHELL: &[Syntax] = &[Syntax::Cmd, Syntax::Sh, Syntax::PowerShell];

/// Variables that programs read by themselves, so that no command names them. A
/// `*` stands for any ending.
const KNOWN: &[(&[&str], &[&str])] = &[
    (
        &["cargo"],
        &[
            "CARGO_*",
            "RUSTUP_*",
            "RUSTFLAGS",
            "RUSTDOCFLAGS",
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUST_BACKTRACE",
        ],
    ),
    (&["rustc"], &["RUSTC_*", "RUSTUP_*", "RUST_BACKTRACE"]),
    (&["rustup"], &["RUSTUP_*", "CARGO_HOME"]),
    (&["git"], &["GIT_*", "HOME", "USERPROFILE"]),
    (&["node", "npm", "npx"], &["NODE_*", "npm_config_*"]),
    (&["python", "pythonw", "py"], &["PYTHON*", "VIRTUAL_ENV"]),
    (&["go"], &["GO*", "CGO_*"]),
    (
        &["cmake"],
        &["CMAKE_*", "CC", "CXX", "CFLAGS", "CXXFLAGS", "LDFLAGS"],
    ),
    (
        &["make"],
        &["MAKEFLAGS", "CC", "CXX", "CFLAGS", "CXXFLAGS", "LDFLAGS"],
    ),
    (&["ninja"], &["NINJA_STATUS"]),
    (&["cl"], &["CL", "INCLUDE", "LIB"]),
    (&["link"], &["LINK", "LIB"]),
    (&["cmd"], &["COMSPEC", "PATHEXT"]),
    (&["sh", "bash"], &["HOME"]),
    (&["powershell", "pwsh"], &["PSModulePath"]),
];

/// Where a variable comes in the list, by the surest reason for it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Given,
    Mentioned,
    Known,
    Changed,
}

struct Found<'a> {
    /// The names that can be listed, by key.
    names: HashMap<String, &'a str>,
    listed: BTreeMap<&'a str, (Rank, Vec<String>)>,
}

impl<'a> Found<'a> {
    fn add(&mut self, name: &str, rank: Rank, reason: String) {
        let Some(&name) = self.names.get(&name_key(name)) else {
            return;
        };
        let entry = self.listed.entry(name).or_insert((rank, Vec::new()));
        entry.0 = entry.0.min(rank);
        if !entry.1.contains(&reason) {
            entry.1.push(reason);
        }
    }

    fn mentions(&mut self, text: &str, syntaxes: &[Syntax], place: &str) {
        for &syntax in syntaxes {
            for name in names_in(text, syntax) {
                self.add(name, Rank::Mentioned, format!("mentioned in {place}"));
            }
        }
    }

    fn script(&mut self, script: &Script) {
        let file = script.path.rsplit(['/', '\\']).next().unwrap_or_default();
        let extension = file.rsplit('.').next().unwrap_or_default();
        let syntax = match extension.to_ascii_lowercase().as_str() {
            "cmd" | "bat" => Some(Syntax::Cmd),
            "sh" | "bash" => Some(Syntax::Sh),
            "ps1" => Some(Syntax::PowerShell),
            "py" => Some(Syntax::Python),
            "js" => Some(Syntax::JavaScript),
            _ => None,
        };
        if let (Some(text), Some(syntax)) = (&script.text, syntax) {
            self.mentions(text, &[syntax], file);
        }
        for call in &script.calls {
            self.script(call);
        }
    }
}

/// A program's name as `KNOWN` has it: `C:\x\Python3.12.exe` is `python`.
fn program(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .to_string()
}

fn shells_of(program: &str) -> &'static [Syntax] {
    match program {
        // Its `$NAME` is not the environment.
        "powershell" | "pwsh" => &[Syntax::PowerShell],
        _ => ANY_SHELL,
    }
}

fn matches(pattern: &str, name: &str) -> bool {
    let (pattern, name) = (name_key(pattern), name_key(name));
    match pattern.strip_suffix('*') {
        Some(start) => name.starts_with(start),
        None => name == pattern,
    }
}

/// The variables the task seems to use, the surest first.
pub fn touched(spec: &Spec, script: Option<&Script>, tree: Option<&Tree>) -> Vec<Touched> {
    let environment = spec.environment();
    let own: Vec<&str> = environment.iter().map(|(name, _)| name.as_str()).collect();
    let changed = tree.map(|tree| &tree.changed);
    let added = changed.into_iter().flat_map(BTreeMap::keys);
    let mut found = Found {
        // The task's own spelling of a name wins over a process's.
        names: added
            .map(String::as_str)
            .chain(own.iter().copied())
            .map(|name| (name_key(name), name))
            .collect(),
        listed: BTreeMap::new(),
    };

    let prepended = spec.prepended.iter().map(|(name, _)| name);
    for name in spec.set_env.keys().chain(prepended) {
        found.add(name, Rank::Given, "given to the task".into());
    }

    let first = spec.command.first().filter(|_| !spec.shell);
    let first = first.map(|word| program(word));
    let shells = first.as_deref().map_or(ANY_SHELL, shells_of);
    found.mentions(&spec.command_line(), shells, "the command");
    if let Some(script) = script {
        found.script(script);
    }

    let processes = tree.map_or(&[][..], |tree| &tree.processes);
    let mut programs: BTreeSet<String> = first.into_iter().collect();
    for process in processes {
        let name = program(&process.name);
        let place = format!("the command line of {}", process.name);
        found.mentions(&process.command, shells_of(&name), &place);
        programs.insert(name);
    }

    for (name, process) in changed.into_iter().flatten() {
        found.add(name, Rank::Changed, format!("set or changed for {process}"));
    }

    // Only of what the task was given: what a program sets for those it starts,
    // as `cargo` does, is listed as changed.
    for name in &own {
        if matches("PATH", name) {
            found.add(name, Rank::Known, "used to find programs".into());
        }
        for program in &programs {
            let known = KNOWN
                .iter()
                .filter(|(programs, _)| programs.contains(&program.as_str()))
                .flat_map(|(_, patterns)| patterns.iter());
            if known.into_iter().any(|pattern| matches(pattern, name)) {
                found.add(name, Rank::Known, format!("known to be used by {program}"));
            }
        }
    }

    let mut listed: Vec<_> = found.listed.into_iter().collect();
    listed.sort_by_key(|&(name, (rank, _))| (rank, name_key(name)));
    listed
        .into_iter()
        .map(|(name, (_, reasons))| Touched {
            name: name.to_string(),
            reasons,
        })
        .collect()
}

/// What may be variable names in a text. Most of what this gives is not: only
/// the names that the task has are kept.
fn names_in<'a>(text: &'a str, syntax: Syntax) -> Vec<&'a str> {
    let word = |rest: &str| {
        rest.find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len())
    };
    let mut names = Vec::new();
    let mut take = |name: &'a str| {
        if !name.is_empty() {
            names.push(name);
        }
    };
    match syntax {
        Syntax::Cmd => {
            for mark in ['%', '!'] {
                // Any mark may open a name, so `%%i %X%` needs no pairing up.
                for (at, _) in text.match_indices(mark) {
                    let rest = &text[at + 1..];
                    // A `:` starts a replacement, as in `%X:a=b%`.
                    let end = rest.find([mark, ':', '\n', '"', '=']);
                    if let Some(end) = end.filter(|&end| !rest[end..].starts_with(['\n', '"', '=']))
                    {
                        take(&rest[..end]);
                    }
                }
            }
        }
        Syntax::Sh => {
            for (at, _) in text.match_indices('$') {
                let rest = &text[at + 1..];
                let rest = rest.strip_prefix('{').unwrap_or(rest);
                let rest = rest.strip_prefix(['#', '!']).unwrap_or(rest);
                take(&rest[..word(rest)]);
            }
        }
        Syntax::PowerShell => {
            // Lowercasing ASCII keeps every position.
            let lower = text.to_ascii_lowercase();
            for (at, _) in lower.match_indices("env:") {
                let rest = &text[at + 4..];
                if text[..at].ends_with("${") {
                    take(&rest[..rest.find('}').unwrap_or(0)]);
                } else if text[..at].ends_with('$') {
                    take(&rest[..word(rest)]);
                }
            }
        }
        Syntax::Python | Syntax::JavaScript => {
            let calls: &[&str] = if syntax == Syntax::Python {
                &["environ[", "environ.get(", "getenv("]
            } else {
                &["process.env["]
            };
            for call in calls {
                for (at, _) in text.match_indices(call) {
                    let rest = &text[at + call.len()..];
                    let mut chars = rest.chars();
                    if let Some(quote @ ('"' | '\'')) = chars.next() {
                        let rest = chars.as_str();
                        take(&rest[..rest.find(quote).unwrap_or(0)]);
                    }
                }
            }
            if syntax == Syntax::JavaScript {
                for (at, dot) in text.match_indices("process.env.") {
                    let rest = &text[at + dot.len()..];
                    take(&rest[..word(rest)]);
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes::Entry;

    #[test]
    fn finds_names_in_each_syntax() {
        let found = |syntax, text: &'static str| names_in(text, syntax);
        let cmd = found(
            Syntax::Cmd,
            "for %%i in (1) do echo %ONE% !TWO! %ProgramFiles(x86):a=b%",
        );
        for name in ["ONE", "TWO", "ProgramFiles(x86)"] {
            assert!(cmd.contains(&name), "{cmd:?}");
        }
        assert_eq!(
            found(Syntax::Sh, "$ONE ${TWO:-x} ${#THREE} $(four)"),
            ["ONE", "TWO", "THREE"]
        );
        assert_eq!(
            found(Syntax::PowerShell, "$Env:ONE ${env:TWO(x86)} $three"),
            ["ONE", "TWO(x86)"]
        );
        assert_eq!(
            found(
                Syntax::Python,
                "os.environ['ONE'] os.environ.get(\"TWO\") os.getenv('THREE')"
            ),
            ["ONE", "TWO", "THREE"]
        );
        assert_eq!(
            found(Syntax::JavaScript, "process.env['ONE'] process.env.TWO"),
            ["ONE", "TWO"]
        );
    }

    #[test]
    fn lists_what_is_given_mentioned_changed_or_known_with_why() {
        let names = [
            "GIVEN",
            "IN_COMMAND",
            "IN_SCRIPT",
            "IN_CALLED",
            "PATH",
            "RUSTFLAGS",
            "UNUSED",
        ];
        let spec = Spec {
            command: vec!["echo %IN_COMMAND% %NOT_THERE%".into()],
            shell: true,
            env: Some(names.map(|n| (n.into(), "v".into())).into()),
            set_env: [("GIVEN".into(), "v".into())].into(),
            ..Spec::default()
        };
        let script = |path: &str, text: &str, calls| Script {
            path: path.into(),
            text: Some(text.into()),
            note: None,
            as_now: false,
            calls,
        };
        let called = script("sub/b.ps1", "$env:IN_CALLED", Vec::new());
        let script = script("a.cmd", "echo %IN_SCRIPT% $UNUSED", vec![called]);
        let tree = Tree {
            processes: vec![Entry {
                pid: 1,
                parent: None,
                name: "cargo.exe".into(),
                command: "cargo test".into(),
                started_ms: 0,
                ended_ms: None,
                left_running: false,
            }],
            changed: [("CARGO_PKG_NAME".into(), "rustc.exe".into())].into(),
            ..Tree::default()
        };

        let listed: Vec<_> = touched(&spec, Some(&script), Some(&tree))
            .into_iter()
            .map(|t| format!("{}: {}", t.name, t.reasons.join(", ")))
            .collect();
        assert_eq!(
            listed,
            [
                "GIVEN: given to the task",
                "IN_CALLED: mentioned in b.ps1",
                "IN_COMMAND: mentioned in the command",
                "IN_SCRIPT: mentioned in a.cmd",
                "PATH: used to find programs",
                "RUSTFLAGS: known to be used by cargo",
                "CARGO_PKG_NAME: set or changed for rustc.exe",
            ]
        );
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Syntax, names_in};

    /// Letters of more than one byte, so that a wrong byte position shows.
    const PIECES: &[&str] = &[
        "NAME",
        "å",
        "€",
        "𝕏",
        "İ",
        "%",
        "!",
        "$",
        "{",
        "}",
        "#",
        ":",
        "=",
        "\"",
        "'",
        "\n",
        " ",
        ".",
        "env:",
        "ENV:",
        "$env:",
        "${env:",
        "environ[",
        "environ.get(",
        "getenv(",
        "process.env[",
        "process.env.",
    ];

    proptest! {
        #[test]
        fn any_text_is_searched_in_every_syntax(text in crate::testing::text(PIECES)) {
            for syntax in [
                Syntax::Cmd,
                Syntax::Sh,
                Syntax::PowerShell,
                Syntax::Python,
                Syntax::JavaScript,
            ] {
                let names = names_in(&text, syntax);
                prop_assert!(names.iter().all(|name| !name.is_empty()), "{names:?}");
            }
        }
    }
}
