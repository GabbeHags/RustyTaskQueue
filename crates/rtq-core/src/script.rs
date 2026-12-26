//! The script a task runs, so that it can be read: which file the command names,
//! and what is in it. Scripts are often temporary files, so a copy is kept from
//! when the task starts.

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Spec, State, Task};

/// A larger script is not shown, so that a task cannot fill the disk or the page.
const LIMIT: usize = 256 * 1024;

const TYPES: [&str; 7] = ["cmd", "bat", "ps1", "sh", "bash", "py", "js"];

/// A script as it is shown: its text, or a note on why there is none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    pub path: String,
    pub text: Option<String>,
    pub note: Option<String>,
    /// The file as it is now, rather than the copy from when the task started.
    #[serde(default)]
    pub as_now: bool,
}

impl Script {
    /// Reads the file as it is at this moment.
    pub(crate) fn read(path: &Path) -> Script {
        let (text, note) = match contents(path) {
            Ok(text) => (Some(text), None),
            Err(note) => (None, Some(note)),
        };
        Script {
            path: path.display().to_string(),
            text,
            note,
            as_now: true,
        }
    }
}

/// What to show for a task, given the copy kept when it started, if any.
pub(crate) fn shown(task: &Task, kept: Option<Script>) -> Option<Script> {
    if kept.is_some() {
        return kept;
    }
    let path = find(&task.spec)?;
    // A running task has no copy only for the moment before one is written.
    if matches!(task.state, State::Queued | State::Running) {
        return Some(Script::read(&path));
    }
    let note = if task.started_ms.is_none() {
        "The task never started, so there is no copy of the script."
    } else {
        "No copy of the script was kept for this task."
    };
    Some(Script {
        path: path.display().to_string(),
        text: None,
        note: Some(note.into()),
        as_now: false,
    })
}

fn contents(path: &Path) -> Result<String, String> {
    let failed = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => "There is no such file.".to_string(),
        _ => format!("The file cannot be read: {e}"),
    };
    // Opening something that is not a file, such as a pipe, could hang.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err("This is not a file.".into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(failed)?;
    if bytes.len() > LIMIT {
        return Err(format!(
            "The script is larger than {} KB, so it is not shown.",
            LIMIT / 1024
        ));
    }
    decode(&bytes).ok_or_else(|| "The file is not text, so it is not shown.".into())
}

fn decode(bytes: &[u8]) -> Option<String> {
    // Windows PowerShell writes UTF-16 by default.
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| unit(*c)).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match bytes {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        // A batch file may use an old code page. Its odd letters come out
        // wrong, and the rest can still be read.
        _ => String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
            .into_owned(),
    };
    (!text.contains('\0')).then_some(text)
}

/// How a command is split into words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialect {
    /// Arguments already apart, as given after `--`.
    Direct,
    Cmd,
    PowerShell,
    Sh,
}

#[derive(Clone)]
struct Ctx {
    cwd: PathBuf,
    /// The submitter's `PATH`, while it is still known.
    path: Option<OsString>,
    /// Set after a `cd`, when a relative path no longer means the task's folder.
    moved: bool,
}

/// The script file a task's command names. Scripts that it calls are not looked
/// for.
pub(crate) fn find(spec: &Spec) -> Option<PathBuf> {
    let ctx = Ctx {
        cwd: PathBuf::from(&spec.cwd),
        path: spec.search_path().map(OsString::from),
        moved: false,
    };
    if spec.shell {
        let dialect = if cfg!(windows) {
            Dialect::Cmd
        } else {
            Dialect::Sh
        };
        in_line(&spec.command_line(), dialect, ctx)
    } else {
        in_words(&spec.command, Dialect::Direct, &ctx)
    }
}

/// The commands of one line, each as its words.
fn split(line: &str, dialect: Dialect) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    // After `<` or `>` come file names that are written or read, not run.
    let mut redirected = false;
    let mut chars = line.chars().peekable();
    loop {
        let c = chars.next();
        match (c, quote) {
            (Some(c), Some(q)) if c == q => quote = None,
            (Some('\\'), q) if dialect == Dialect::Sh && q != Some('\'') => match chars.peek() {
                Some(&next) if q.is_none() || matches!(next, '"' | '\\') => {
                    word.push(next);
                    chars.next();
                }
                _ => word.push('\\'),
            },
            (Some(c), Some(_)) => word.push(c),
            (Some('"'), None) => quote = Some('"'),
            (Some('\''), None) if dialect != Dialect::Cmd => quote = Some('\''),
            (c, _) => {
                let ends_command = match c {
                    None | Some('&' | '|' | '\n' | '(' | ')') => true,
                    Some(';') => dialect != Dialect::Cmd,
                    _ => false,
                };
                let redirects = matches!(c, Some('<' | '>'));
                if !(ends_command || redirects || c.is_some_and(char::is_whitespace)) {
                    word.extend(c);
                    continue;
                }
                if !word.is_empty() {
                    let done = std::mem::take(&mut word);
                    if !redirected {
                        words.push(done);
                    }
                }
                redirected |= redirects;
                if ends_command {
                    redirected = false;
                    if !words.is_empty() {
                        commands.push(std::mem::take(&mut words));
                    }
                }
                if c.is_none() {
                    return commands;
                }
            }
        }
    }
}

/// The first script run by a command line.
fn in_line(line: &str, dialect: Dialect, mut ctx: Ctx) -> Option<PathBuf> {
    for words in split(line, dialect) {
        let first = words[0].trim_start_matches('@').to_ascii_lowercase();
        if matches!(first.as_str(), "cd" | "chdir" | "pushd" | "set-location") {
            ctx.moved = true;
        } else if let Some(script) = in_words(&words, dialect, &ctx) {
            return Some(script);
        }
    }
    None
}

fn is_script(word: &str) -> bool {
    Path::new(word)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| TYPES.iter().any(|t| e.eq_ignore_ascii_case(t)))
}

/// The file behind a word, unless it cannot be told.
fn locate(word: &str, ctx: &Ctx) -> Option<PathBuf> {
    if !is_script(word) || (ctx.moved && !Path::new(word).is_absolute()) {
        return None;
    }
    // Collected again to drop the `.` of `./x`.
    Some(ctx.cwd.join(word).components().collect())
}

/// The file run when a command starts with `word`.
fn program(word: &str, dialect: Dialect, ctx: &Ctx) -> Option<PathBuf> {
    let here = locate(word, ctx)?;
    let bare = !word.contains(['/', '\\']);
    // `cmd` looks in the folder before `PATH`; the others only in `PATH`.
    if !bare || (dialect == Dialect::Cmd && here.is_file()) {
        return Some(here);
    }
    Some(which::which_in(word, ctx.path.as_ref(), &ctx.cwd).unwrap_or(here))
}

/// The script run by one command: itself, or one given to an interpreter.
fn in_words(words: &[String], dialect: Dialect, ctx: &Ctx) -> Option<PathBuf> {
    let (first, rest) = words.split_first()?;
    let first = first.trim_start_matches('@');
    // Words that only say how to run what follows.
    if matches!(first, "call" | "." | "source" | "exec")
        || (dialect == Dialect::Sh && first.contains('=') && !first.contains('/'))
    {
        return in_words(rest, dialect, ctx);
    }
    if is_script(first) {
        return program(first, dialect, ctx);
    }
    let name = first.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let versioned = |base: &str| {
        name.strip_prefix(base)
            .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
    };
    match name {
        "cmd" => after_cmd(rest, ctx),
        "powershell" | "pwsh" => after_powershell(rest, ctx),
        "sh" | "bash" => after_sh(rest, ctx),
        "node" => argument(
            rest,
            &["-e", "--eval", "-p", "--print"],
            &["-r", "--require", "--import", "--loader"],
            ctx,
        ),
        "py" => argument(rest, &["-c", "-m"], &["-W", "-X"], ctx),
        _ if versioned("python") || versioned("pythonw") => {
            argument(rest, &["-c", "-m"], &["-W", "-X"], ctx)
        }
        _ => None,
    }
}

/// The script among an interpreter's arguments: the first that is not an option.
/// After one of `no_file` the code is not in a file. One of `valued` takes the
/// next word as its value.
fn argument(args: &[String], no_file: &[&str], valued: &[&str], ctx: &Ctx) -> Option<PathBuf> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if no_file.contains(&arg.as_str()) {
            return None;
        }
        if valued.contains(&arg.as_str()) {
            args.next();
        } else if !arg.starts_with('-') {
            return locate(arg, ctx);
        }
    }
    None
}

/// A command given to a shell, as one word or as several.
fn command_text(words: &[String], dialect: Dialect, ctx: &Ctx) -> Option<PathBuf> {
    match words {
        [one] => locate(one, ctx)
            // The whole word may be a path with spaces.
            .filter(|path| path.is_file())
            .or_else(|| in_line(one, dialect, ctx.clone())),
        _ => in_words(words, dialect, ctx),
    }
}

fn after_cmd(args: &[String], ctx: &Ctx) -> Option<PathBuf> {
    for (i, arg) in args.iter().enumerate() {
        if !arg.starts_with('/') {
            continue;
        }
        let lower = arg.to_ascii_lowercase();
        let Some(at) = lower.find("/c").or_else(|| lower.find("/k")) else {
            continue;
        };
        let glued = arg[at + 2..].to_string();
        let words: Vec<String> = std::iter::once(glued)
            .filter(|word| !word.is_empty())
            .chain(args[i + 1..].iter().cloned())
            .collect();
        return command_text(&words, Dialect::Cmd, ctx);
    }
    None
}

fn after_powershell(args: &[String], ctx: &Ctx) -> Option<PathBuf> {
    let mut ctx = ctx.clone();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let Some(option) = arg.strip_prefix('-') else {
            // Without `-File`, what is left is the command to run.
            return command_text(&args[i..], Dialect::PowerShell, &ctx);
        };
        let option = option.to_ascii_lowercase();
        // PowerShell takes any start of a name, and a few short forms.
        let is = |name: &str| !option.is_empty() && name.starts_with(&option);
        if is("file") {
            return locate(args.get(i + 1)?, &ctx);
        }
        if is("command") {
            return command_text(&args[i + 1..], Dialect::PowerShell, &ctx);
        }
        if is("encodedcommand") || option == "ec" {
            return None;
        }
        if is("workingdirectory") || option == "wd" {
            ctx.moved = true;
            i += 1;
        } else if is("executionpolicy")
            || is("windowstyle")
            || is("version")
            || is("inputformat")
            || is("outputformat")
            || is("configurationname")
            || is("settingsfile")
            || matches!(option.as_str(), "ep" | "of")
        {
            i += 1;
        }
        i += 1;
    }
    None
}

fn after_sh(args: &[String], ctx: &Ctx) -> Option<PathBuf> {
    let mut args = args.iter();
    let mut line = false;
    while let Some(arg) = args.next() {
        if arg == "-o" {
            args.next();
        } else if arg.starts_with('-') && !arg.starts_with("--") {
            // Options may be bundled, as in `-ec`.
            line |= arg.contains('c');
        } else if !arg.starts_with('-') {
            return if line {
                in_line(arg, Dialect::Sh, ctx.clone())
            } else {
                locate(arg, ctx)
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: &[&str], shell: bool) -> Spec {
        Spec {
            command: command.iter().map(|w| w.to_string()).collect(),
            shell,
            cwd: "task-folder".into(),
            ..Spec::default()
        }
    }

    fn found(command: &[&str]) -> Option<PathBuf> {
        find(&spec(command, false))
    }

    fn here(name: &str) -> Option<PathBuf> {
        Some(Path::new("task-folder").join(name))
    }

    #[test]
    fn finds_a_script_given_to_an_interpreter() {
        for command in [
            &["cmd", "/c", "x.cmd"][..],
            &[
                "C:\\Windows\\System32\\cmd.exe",
                "/d",
                "/s",
                "/C",
                "x.cmd arg",
            ],
            &["cmd", "/cx.cmd"],
            &["cmd", "/c", "call", "x.cmd", "more.py"],
        ] {
            assert_eq!(found(command), here("x.cmd"), "{command:?}");
        }
        for command in [
            &["powershell", "-File", "x.ps1"][..],
            &[
                "pwsh",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-f",
                "x.ps1",
                "a.py",
            ],
            &["powershell.exe", "x.ps1"],
            &["powershell", "-Command", "& 'x.ps1' -Verbose"],
        ] {
            assert_eq!(found(command), here("x.ps1"), "{command:?}");
        }
        assert_eq!(found(&["sh", "x.sh"]), here("x.sh"));
        assert_eq!(
            found(&["bash", "-eu", "-o", "pipefail", "x.sh"]),
            here("x.sh")
        );
        assert_eq!(found(&["bash", "-c", "FOO=1 ./x.sh"]), here("./x.sh"));
        assert_eq!(found(&["python3.12", "-u", "x.py", "y.py"]), here("x.py"));
        assert_eq!(found(&["py", "-3", "-X", "utf8", "x.py"]), here("x.py"));
        assert_eq!(found(&["node", "--require", "a.js", "x.js"]), here("x.js"));
    }

    #[test]
    fn finds_a_script_that_is_run_directly() {
        assert_eq!(found(&["./x.sh", "a"]), here("./x.sh"));
        assert_eq!(found(&["tools/X.CMD"]), here("tools/X.CMD"));
    }

    #[test]
    fn finds_a_script_in_a_command_line() {
        let in_shell = |line: &str| find(&spec(&[line], true));
        assert_eq!(
            in_shell("echo a > log.py && python \"my x.py\" 2>&1"),
            here("my x.py")
        );
        assert_eq!(in_shell("python x.py>out.js"), here("x.py"));
        // After a `cd`, a relative path is in another folder.
        assert_eq!(in_shell("cd sub && python x.py"), None);
    }

    #[test]
    fn leaves_out_what_runs_no_script() {
        for command in [
            &["cargo", "test"][..],
            &["notepad", "x.cmd"],
            &["git", "add", "x.py"],
            &["python", "-m", "pytest", "x.py"],
            &["node", "-e", "1", "x.js"],
            &["powershell", "-EncodedCommand", "eC5wczE="],
            &["cmd", "/c", "echo x.cmd"],
            &["sh", "run"],
        ] {
            assert_eq!(found(command), None, "{command:?}");
        }
    }

    #[test]
    fn reads_text_and_says_why_it_cannot() {
        assert_eq!(decode(b"\xef\xbb\xbfecho"), Some("echo".into()));
        assert_eq!(decode(b"\xff\xfeh\0i\0"), Some("hi".into()));
        assert_eq!(decode(b"caf\xe9"), Some("caf\u{fffd}".into()));
        assert_eq!(decode(b"MZ\0\0"), None);

        let file = std::env::temp_dir().join(format!("rtq-script-{}", std::process::id()));
        let note = || Script::read(&file).note.unwrap_or_default();
        std::fs::write(&file, vec![b'a'; LIMIT + 1]).unwrap();
        assert!(note().contains("larger than 256 KB"), "{}", note());
        std::fs::write(&file, vec![b'a'; LIMIT]).unwrap();
        assert_eq!(Script::read(&file).text.map(|t| t.len()), Some(LIMIT));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(note(), "There is no such file.");
    }
}
