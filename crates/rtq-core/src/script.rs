//! The script a task runs, so that it can be read: which file the command names,
//! and what is in it. Scripts are often temporary files, so a copy is kept from
//! when the task starts. `calls` follows the scripts that it calls in turn.

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Asked, State, Task};
use crate::platform::SHELL_DIALECT;
use crate::wrappers;

/// A larger script is not shown, so that a task cannot fill the disk or the page.
const LIMIT: usize = 256 * 1024;

/// Stands for the folder of the script being read, in a word of that script.
pub(crate) const OWN: char = '\u{1}';

const MOVED: &str = "rtq cannot tell which file this is, as it follows a change of folder.";
const VARIABLE: &str = "rtq cannot tell which file this is, as its name uses a variable.";
const HIDDEN: &str = "rtq cannot tell which script this starts, as it cannot read the arguments.";

/// Said of a script that was read because the processes showed which it was.
pub(crate) const FOUND: &str = "Found from the processes after the task ran, as the text does not \
                                say which file this is. The file may have changed since.";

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
    /// The scripts that this one calls, in the order they are first named.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<Script>,
    /// The line of the caller that first calls this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The later lines of the caller that call this one too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub again: Vec<usize>,
    /// Whether the caller runs it as a process of its own, which cannot change
    /// the caller's variables.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_process: bool,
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
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    /// Whether the text does not say which file this is, so that only the
    /// processes can.
    pub(crate) fn unresolved(&self) -> bool {
        self.text.is_none() && matches!(self.note.as_deref(), Some(MOVED | VARIABLE))
    }

    /// Marks a tree read just now as the copy. Not read as one, as a file that
    /// is missing would then be said to be missing when the task started.
    pub(crate) fn keep(&mut self) {
        self.as_now = false;
        self.calls.iter_mut().for_each(Script::keep);
    }
}

/// The script that the line of an estimator names, with those that it calls, as
/// a copy to keep. Read before the line runs, which may change or remove them.
pub(crate) fn of_estimator(asked: &impl Asked) -> Option<Script> {
    let spec = asked.spec();
    let mut ctx = context(asked);
    let target = in_line(spec.estimator_shell.as_ref()?, SHELL_DIALECT, ctx.clone())?;
    ctx.moved = target.moved;
    let mut script = crate::calls::tree(&target.file.ok()?, ctx, true);
    script.keep();
    Some(script)
}

/// What to show for a task, given the copy kept when it started, if any.
pub(crate) fn shown(task: &Task, kept: Option<Script>) -> Option<Script> {
    if kept.is_some() {
        return kept;
    }
    // A running task has no copy only for the moment before one is written.
    if matches!(task.state(), State::Queued | State::Running) {
        return read(task, true);
    }
    let (path, _) = find(task)?;
    let note = if task.started_ms().is_none() {
        "The task never started, so there is no copy of the script."
    } else {
        "No copy of the script was kept for this task."
    };
    Some(Script {
        path: path.display().to_string(),
        text: None,
        note: Some(note.into()),
        as_now: false,
        calls: Vec::new(),
        line: None,
        again: Vec::new(),
        own_process: false,
    })
}

/// The script a task's command names, with those that it calls, read from disk
/// now. `as_now` is false for the copy that is kept.
pub(crate) fn read(asked: &impl Asked, as_now: bool) -> Option<Script> {
    let (path, moved) = find(asked)?;
    let mut ctx = context(asked);
    ctx.moved = moved;
    Some(crate::calls::tree(&path, ctx, as_now))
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
pub(crate) enum Dialect {
    /// Arguments already apart, as given after `--`.
    Direct,
    Cmd,
    PowerShell,
    Sh,
}

#[derive(Clone)]
pub(crate) struct Ctx {
    cwd: PathBuf,
    /// The submitter's `PATH`, while it is still known.
    path: Option<OsString>,
    /// Set after a `cd`, when a relative path no longer means the task's folder.
    pub(crate) moved: bool,
    /// The folder of the script being read. `None` for the command of a task,
    /// where a `%` or `$` is taken as part of the file's name.
    pub(crate) own: Option<PathBuf>,
}

/// A script that a command names.
pub(crate) struct Target {
    /// As written, for when the file cannot be told.
    pub(crate) word: String,
    /// The file, or why it cannot be told.
    pub(crate) file: Result<PathBuf, &'static str>,
    /// Whether it runs after a change of folder.
    pub(crate) moved: bool,
}

impl Ctx {
    /// Whether a file is in a folder that programs are looked for in.
    pub(crate) fn on_path(&self, file: &Path) -> bool {
        let folder = file.parent();
        self.path
            .as_ref()
            .is_some_and(|path| std::env::split_paths(path).any(|p| Some(p.as_path()) == folder))
    }

    /// A word that names a file, as a path from the task's folder.
    pub(crate) fn file(&self, word: &str) -> PathBuf {
        self.cwd.join(word).components().collect()
    }
}

pub(crate) fn context(asked: &impl Asked) -> Ctx {
    Ctx {
        cwd: PathBuf::from(&asked.spec().cwd),
        path: asked.search_path().map(OsString::from),
        moved: false,
        own: None,
    }
}

/// The script file a task's command names, and whether it runs after a `cd`.
fn find(asked: &impl Asked) -> Option<(PathBuf, bool)> {
    let spec = asked.spec();
    let ctx = context(asked);
    let target = if spec.shell {
        in_line(&spec.command_line(), SHELL_DIALECT, ctx)
    } else {
        in_words(&spec.command, Dialect::Direct, &ctx)
    }?;
    Some((target.file.ok()?, target.moved))
}

/// The commands of one line, each as its words.
pub(crate) fn split(line: &str, dialect: Dialect) -> Vec<Vec<String>> {
    let mut read = Words::default();
    let mut quote = None;
    let mut chars = line.chars().peekable();
    // Ends with the characters, however each one is read.
    while let Some(c) = chars.next() {
        match (c, quote) {
            // The escape of PowerShell, such as a quote within quotes.
            ('`', q) if dialect == Dialect::PowerShell && q != Some('\'') => {
                read.word.extend(chars.next());
            }
            (c, Some(q)) if c == q => {
                quote = None;
                // `""` on its own is a word too, as in `if "%X%"==""`.
                if dialect == Dialect::Cmd
                    && (read.word.is_empty() || read.word.ends_with("=="))
                    && chars.peek().is_none_or(|c| c.is_whitespace())
                {
                    read.word.push_str("\"\"");
                }
            }
            ('\\', q) if dialect == Dialect::Sh && q != Some('\'') => match chars.peek() {
                Some(&next) if q.is_none() || matches!(next, '"' | '\\') => {
                    read.word.push(next);
                    chars.next();
                }
                _ => read.word.push('\\'),
            },
            (c, Some(_)) => read.word.push(c),
            ('"', None) => {
                read.quoted |= read.word.is_empty();
                quote = Some('"');
            }
            ('\'', None) if dialect != Dialect::Cmd => quote = Some('\''),
            // A block of PowerShell holds commands of its own, while `${x}` is
            // a variable.
            ('{', None) if dialect == Dialect::PowerShell && read.word.ends_with('$') => {
                read.word.push('{');
                for c in chars.by_ref() {
                    read.word.push(c);
                    if c == '}' {
                        break;
                    }
                }
            }
            // A comment, which may hold quotes that are never closed.
            ('#', None)
                if read.word.is_empty() && matches!(dialect, Dialect::Sh | Dialect::PowerShell) =>
            {
                while chars.next_if(|&c| c != '\n').is_some() {}
            }
            (c, _) => {
                let ends_command = match c {
                    '&' | '|' | '\n' | '(' | ')' => true,
                    ';' => dialect != Dialect::Cmd,
                    '{' | '}' => dialect == Dialect::PowerShell,
                    _ => false,
                };
                let redirects = matches!(c, '<' | '>');
                if !(ends_command || redirects || c.is_whitespace()) {
                    read.word.push(c);
                    continue;
                }
                read.end_word(dialect);
                read.redirected |= redirects;
                if ends_command {
                    read.end_command();
                }
            }
        }
    }
    read.end_word(dialect);
    read.end_command();
    read.commands
}

/// What `split` has read so far.
#[derive(Default)]
struct Words {
    commands: Vec<Vec<String>>,
    words: Vec<String>,
    word: String,
    /// After `<` or `>` come file names that are written or read, not run.
    redirected: bool,
    /// Only quotes tell the title that `start` takes from a command.
    quoted: bool,
    titled: bool,
}

impl Words {
    fn end_word(&mut self, dialect: Dialect) {
        if !self.word.is_empty() {
            let done = std::mem::take(&mut self.word);
            if !self.redirected {
                if dialect == Dialect::Cmd
                    && self.quoted
                    && !self.titled
                    && awaits_title(&self.words)
                {
                    self.titled = true;
                } else {
                    self.words.push(done);
                }
            }
        }
        self.quoted = false;
    }

    fn end_command(&mut self) {
        self.redirected = false;
        self.titled = false;
        if !self.words.is_empty() {
            self.commands.push(std::mem::take(&mut self.words));
        }
    }
}

/// Whether the words so far are a `start` with nothing to run yet.
fn awaits_title(words: &[String]) -> bool {
    let start = words
        .iter()
        .rposition(|w| w.trim_start_matches('@').eq_ignore_ascii_case("start"));
    start.is_some_and(|at| {
        let mut rest = words[at + 1..].iter();
        while let Some(word) = rest.next() {
            if word.eq_ignore_ascii_case("/d") {
                rest.next();
            } else if !word.starts_with('/') {
                return false;
            }
        }
        true
    })
}

/// Words that a shell carries out itself, so no file and no process is ever seen
/// for them.
pub(crate) fn builtin(word: &str, dialect: Dialect) -> bool {
    let word = word.to_ascii_lowercase();
    let list: &[&str] = match dialect {
        Dialect::Cmd => &[
            "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir",
            "echo", "echo.", "else", "endlocal", "erase", "exit", "for", "ftype", "goto", "if",
            "md", "mkdir", "mklink", "move", "path", "pause", "popd", "prompt", "pushd", "rd",
            "rem", "ren", "rename", "rmdir", "set", "setlocal", "shift", "start", "time", "title",
            "type", "ver", "verify", "vol",
        ],
        Dialect::PowerShell => &[
            ".", "break", "catch", "cd", "continue", "default", "echo", "else", "elseif", "exit",
            "finally", "for", "foreach", "function", "if", "param", "popd", "pushd", "return",
            "switch", "throw", "try", "while",
        ],
        _ => &[
            ".", ":", "[", "[[", "case", "cd", "do", "done", "echo", "elif", "else", "esac",
            "eval", "exec", "exit", "export", "false", "fi", "for", "function", "if", "local",
            "popd", "printf", "pushd", "pwd", "read", "return", "set", "shift", "source", "test",
            "then", "trap", "true", "unset", "wait", "while",
        ],
    };
    // PowerShell's own commands are named as a verb and a noun.
    let cmdlet = dialect == Dialect::PowerShell
        && word.split_once('-').is_some_and(|(verb, _)| {
            [
                "add",
                "clear",
                "convertfrom",
                "convertto",
                "copy",
                "export",
                "foreach",
                "get",
                "import",
                "invoke",
                "join",
                "measure",
                "move",
                "new",
                "out",
                "push",
                "pop",
                "read",
                "remove",
                "rename",
                "resolve",
                "select",
                "set",
                "sort",
                "split",
                "start",
                "stop",
                "test",
                "wait",
                "where",
                "write",
            ]
            .contains(&verb)
        });
    // The labels of a `switch` are often numbers.
    let number = dialect == Dialect::PowerShell && word.parse::<f64>().is_ok();
    cmdlet || number || list.contains(&word.as_str()) || word.starts_with(['{', '}', '['])
}

pub(crate) fn changes_folder(word: &str) -> bool {
    let word = word.trim_start_matches('@').to_ascii_lowercase();
    matches!(
        word.as_str(),
        "cd" | "chdir" | "pushd" | "set-location" | "push-location" | "sl"
    )
}

/// The first script run by a command line whose file can be told.
fn in_line(line: &str, dialect: Dialect, mut ctx: Ctx) -> Option<Target> {
    for words in crate::calls::statements(line, dialect) {
        if changes_folder(&words[0]) {
            ctx.moved = true;
        } else if let Some(target) = in_words(&words, dialect, &ctx)
            && (target.file.is_ok() || ctx.own.is_some())
        {
            return Some(target);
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

/// The file behind a word, if it is a script.
fn locate(word: &str, ctx: &Ctx) -> Option<Target> {
    if !is_script(word) {
        return None;
    }
    let word = match &ctx.own {
        Some(own) => word.replace(OWN, &own.display().to_string()),
        None => word.to_string(),
    };
    // Collected again to drop the `.` of `./x`.
    let path: PathBuf = ctx.cwd.join(&word).components().collect();
    let variable = ctx.own.is_some()
        && (word.starts_with('~') || word.contains(['$', '%', '!']))
        && !path.is_file();
    if variable {
        return Some(Target {
            word,
            file: Err(VARIABLE),
            moved: ctx.moved,
        });
    }
    Some(target(word, path, ctx))
}

/// A script that is named without its extension, or has none. It has to be
/// there, as the word could as well name a program.
fn unnamed(word: &str, dialect: Dialect, sourced: bool, ctx: &Ctx) -> Option<Target> {
    let word = match &ctx.own {
        Some(own) => word.replace(OWN, &own.display().to_string()),
        None => word.to_string(),
    };
    let separated = word.contains(['/', '\\']);
    let extensions: &[&str] = match dialect {
        // `cmd` runs its own commands even where a file has the same name.
        Dialect::Cmd if !builtin(&word, dialect) && !word.starts_with(':') => &["bat", "cmd"],
        // These run nothing from the folder by a name alone.
        Dialect::PowerShell if separated => &["ps1", "bat", "cmd"],
        Dialect::Sh if sourced || separated => &[""],
        // Arguments already apart are not looked up: no shell reads them.
        _ => return None,
    };
    let path: PathBuf = ctx.cwd.join(&word).components().collect();
    if path.extension().is_some() {
        return None;
    }
    let extension = extensions.iter().copied().find(|extension| {
        let file = path.with_extension(extension);
        // A program of the same name is run before a batch file.
        let program = matches!(*extension, "bat" | "cmd")
            && ["com", "exe"]
                .iter()
                .any(|e| path.with_extension(e).is_file());
        file.is_file() && !program && (!extension.is_empty() || sourced || has_shebang(&file))
    })?;
    let word = if extension.is_empty() {
        word
    } else {
        format!("{word}.{extension}")
    };
    Some(target(word, path.with_extension(extension), ctx))
}

fn has_shebang(path: &Path) -> bool {
    let mut start = [0; 2];
    File::open(path).is_ok_and(|mut file| file.read_exact(&mut start).is_ok()) && &start == b"#!"
}

fn target(word: String, path: PathBuf, ctx: &Ctx) -> Target {
    let file = if ctx.moved && !Path::new(&word).is_absolute() {
        Err(MOVED)
    } else {
        Ok(path)
    };
    Target {
        word,
        file,
        moved: ctx.moved,
    }
}

/// The file run when a command starts with `word`.
fn program(word: &str, dialect: Dialect, ctx: &Ctx) -> Option<Target> {
    let mut target = locate(word, ctx)?;
    let bare = !word.contains(['/', '\\', OWN]);
    if let Ok(here) = &target.file
        && bare
        // `cmd` looks in the folder before `PATH`; the others only in `PATH`.
        && !(dialect == Dialect::Cmd && here.is_file())
        && let Ok(found) = which::which_in(word, ctx.path.as_ref(), &ctx.cwd)
    {
        target.file = Ok(found);
    }
    Some(target)
}

/// The script run by one command: itself, or one given to an interpreter.
pub(crate) fn in_words(words: &[String], dialect: Dialect, ctx: &Ctx) -> Option<Target> {
    run(words, dialect, false, ctx)
}

/// `sourced` is set after `.` or `source`.
fn run(words: &[String], dialect: Dialect, sourced: bool, ctx: &Ctx) -> Option<Target> {
    let (first, rest) = words.split_first()?;
    let first = first.trim_start_matches('@');
    // Words that only say how to run what follows.
    if matches!(first, "." | "source") {
        return run(rest, dialect, true, ctx);
    }
    if matches!(first, "call" | "exec")
        || (dialect == Dialect::Sh && first.contains('=') && !first.contains('/'))
    {
        return run(rest, dialect, sourced, ctx);
    }
    if is_script(first) {
        return program(first, dialect, ctx);
    }
    let inner = wrappers::inner(words, dialect);
    if let Some(word) = inner.hidden {
        return Some(Target {
            word,
            file: Err(HIDDEN),
            moved: ctx.moved,
        });
    }
    if inner.words != words {
        let mut ctx = ctx.clone();
        ctx.moved |= inner.moved;
        return run(&inner.words, dialect, sourced, &ctx);
    }
    // The name of the variable that holds where `cmd` is.
    if ["%comspec%", "!comspec!", "$env:comspec"]
        .iter()
        .any(|x| first.eq_ignore_ascii_case(x))
    {
        return after_cmd(rest, ctx);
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
        _ => unnamed(first, dialect, sourced, ctx),
    }
}

/// The script among an interpreter's arguments: the first that is not an option.
/// After one of `no_file` the code is not in a file. One of `valued` takes the
/// next word as its value.
fn argument(args: &[String], no_file: &[&str], valued: &[&str], ctx: &Ctx) -> Option<Target> {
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
fn command_text(words: &[String], dialect: Dialect, ctx: &Ctx) -> Option<Target> {
    match words {
        [one] => locate(one, ctx)
            // The whole word may be a path with spaces.
            .filter(|target| target.file.as_ref().is_ok_and(|path| path.is_file()))
            .or_else(|| in_line(one, dialect, ctx.clone())),
        _ => in_words(words, dialect, ctx),
    }
}

fn after_cmd(args: &[String], ctx: &Ctx) -> Option<Target> {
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

fn after_powershell(args: &[String], ctx: &Ctx) -> Option<Target> {
    let mut ctx = ctx.clone();
    let mut rest = args;
    // Each step shortens what is left, so this ends.
    while let [arg, after @ ..] = rest {
        let Some(option) = arg.strip_prefix('-') else {
            // Without `-File`, what is left is the command to run.
            return command_text(rest, Dialect::PowerShell, &ctx);
        };
        let option = option.to_ascii_lowercase();
        // PowerShell takes any start of a name, and a few short forms.
        let is = |name: &str| !option.is_empty() && name.starts_with(&option);
        if is("file") {
            return locate(after.first()?, &ctx);
        }
        if is("command") {
            return command_text(after, Dialect::PowerShell, &ctx);
        }
        if is("encodedcommand") || option == "ec" {
            return None;
        }
        let moves = is("workingdirectory") || option == "wd";
        ctx.moved |= moves;
        let valued = moves
            || is("executionpolicy")
            || is("windowstyle")
            || is("version")
            || is("inputformat")
            || is("outputformat")
            || is("configurationname")
            || is("settingsfile")
            || matches!(option.as_str(), "ep" | "of");
        rest = after.get(usize::from(valued)..).unwrap_or_default();
    }
    None
}

fn after_sh(args: &[String], ctx: &Ctx) -> Option<Target> {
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
                // `sh` runs a file whatever it is called.
                locate(arg, ctx).or_else(|| unnamed(arg, Dialect::Sh, true, ctx))
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Spec;
    use crate::testing::{self, Folder};

    #[test]
    fn only_a_name_that_cannot_be_told_is_left_to_the_processes() {
        let mut script = Script::read(Path::new("no-such-file.cmd"));
        assert!(!script.unresolved());
        for note in [MOVED, VARIABLE] {
            script.note = Some(note.into());
            assert!(script.unresolved());
        }
        script.text = Some(String::new());
        assert!(!script.unresolved());
    }

    #[test]
    fn a_backtick_of_powershell_escapes_a_quote() {
        let words = |line| split(line, Dialect::PowerShell).concat();
        assert_eq!(words(r#"a "`"$x`"" b"#), ["a", "\"$x\"", "b"]);
        assert_eq!(words(r#"a `" b"#), ["a", "\"", "b"]);
        // Within single quotes it is a letter like any other.
        assert_eq!(words("a '`' b"), ["a", "`", "b"]);
    }

    #[test]
    fn only_a_file_that_the_text_does_not_tell_is_unresolved() {
        let script = |text: Option<&str>, note: &str| Script {
            path: "a.ps1".into(),
            text: text.map(String::from),
            note: Some(note.into()),
            as_now: false,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        };
        assert!(script(None, MOVED).unresolved());
        assert!(script(None, VARIABLE).unresolved());
        assert!(!script(None, "There is no such file.").unresolved());
        assert!(!script(Some("zq"), MOVED).unresolved());
    }

    fn spec(command: &[&str], shell: bool) -> Spec {
        Spec {
            shell,
            cwd: "task-folder".into(),
            ..testing::spec(command)
        }
    }

    fn found(command: &[&str]) -> Option<PathBuf> {
        find(&crate::model::Submission::from(spec(command, false))).map(|(path, _)| path)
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
        let in_shell = |line: &str| {
            find(&crate::model::Submission::from(spec(&[line], true))).map(|(path, _)| path)
        };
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
    fn keeps_the_copy_or_says_why_there_is_none() {
        // Cancelled while it waited, so that it ended without starting.
        let mut task = testing::task(1, State::Cancelled, spec(&["x.sh"], false));
        let kept = Script::read(Path::new("kept.sh"));
        assert_eq!(shown(&task, Some(kept.clone())), Some(kept));
        let note = |task: &Task| shown(task, None).and_then(|script| script.note);
        assert_eq!(
            note(&task).as_deref(),
            Some("The task never started, so there is no copy of the script.")
        );
        task.force_started(Some(1));
        assert_eq!(
            note(&task).as_deref(),
            Some("No copy of the script was kept for this task.")
        );
        task.force_state(State::Running);
        assert_eq!(note(&task).as_deref(), Some("There is no such file."));
    }

    /// The words of each command, joined with `,`, and the commands with `;`.
    fn words(line: &str, dialect: Dialect) -> String {
        let commands = split(line, dialect).into_iter();
        let commands: Vec<String> = commands.map(|words| words.join(",")).collect();
        commands.join(";")
    }

    #[test]
    fn splits_quotes_and_escapes_as_each_shell_does() {
        use Dialect::{Cmd, PowerShell, Sh};
        for (dialect, line, left) in [
            (Cmd, r#"if "%X%"=="" a"#, r#"if,%X%=="",a"#),
            (Cmd, r#"a "" b"#, r#"a,"",b"#),
            (Cmd, r#"a """#, r#"a,"""#),
            (Cmd, r#"a x"""#, "a,x"),
            (Cmd, r#"a ""x"#, "a,x"),
            (Sh, r#"a "" b"#, "a,b"),
            (Sh, r"a\ b", "a b"),
            (Sh, r#"\"a b\""#, r#""a,b""#),
            (Sh, r#""a\"b\\c\d""#, r#"a"b\c\d"#),
            (Sh, r"'a\ b'", r"a\ b"),
            (Cmd, r"a\ b", r"a\,b"),
            (Sh, "echo 'a b'", "echo,a b"),
            (Cmd, "echo 'a b'", "echo,'a,b'"),
            (PowerShell, "${a b} c", "${a b},c"),
            (PowerShell, "f {a}", "f;a"),
            (Sh, "echo ${x y}", "echo,${x,y}"),
            (Sh, "a # b\nc", "a;c"),
            (PowerShell, "a # b", "a"),
            (Sh, "a b#c", "a,b#c"),
            (Cmd, "a # b", "a,#,b"),
            (Sh, "a>x b;c", "a;c"),
            (Cmd, "a;b", "a;b"),
        ] {
            assert_eq!(words(line, dialect), left, "{dialect:?} {line}");
        }
    }

    #[test]
    fn leaves_out_the_title_that_start_takes() {
        for (line, left) in [
            (r#"start "a title" x.cmd"#, "start,x.cmd"),
            (
                r#"@start /wait /d sub "t" x.cmd"#,
                "@start,/wait,/d,sub,x.cmd",
            ),
            (r#"start x "y z""#, "start,x,y z"),
            (r#"start "t" "x y""#, "start,x y"),
        ] {
            assert_eq!(words(line, Dialect::Cmd), left, "{line}");
        }
    }

    #[test]
    fn knows_the_words_a_shell_carries_out_itself() {
        use Dialect::{Cmd, PowerShell, Sh};
        for word in ["param", "catch", "Get-Item", "12", "{x", "}", "["] {
            assert!(builtin(word, PowerShell), "{word}");
        }
        for word in ["param", "get-item", "12"] {
            assert!(!builtin(word, Sh), "{word}");
            assert!(!builtin(word, Cmd), "{word}");
        }
        assert!(!builtin("tools-get", PowerShell));
    }

    fn in_folder(folder: &Path) -> Ctx {
        Ctx {
            cwd: folder.to_path_buf(),
            path: None,
            moved: false,
            own: None,
        }
    }

    #[test]
    fn finds_a_script_named_without_its_extension() {
        let temporary = Folder::new();
        let folder = temporary.path().to_path_buf();
        for name in ["build.cmd", "build.ps1"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        std::fs::write(folder.join("plain"), "echo").unwrap();
        std::fs::write(folder.join("marked"), "#!/bin/sh").unwrap();
        let ctx = in_folder(&folder);
        let name = |word: &str, dialect, sourced| {
            unnamed(word, dialect, sourced, &ctx).map(|target| target.word)
        };
        // As in the command of a task, where no script's folder is known.
        assert_eq!(
            name("build", Dialect::Cmd, false).as_deref(),
            Some("build.cmd")
        );
        assert_eq!(name("build", Dialect::PowerShell, false), None);
        assert_eq!(
            name("./build", Dialect::PowerShell, false).as_deref(),
            Some("./build.ps1")
        );
        assert_eq!(name("./build", Dialect::Direct, false), None);
        assert_eq!(name("./plain", Dialect::Sh, false), None);
        assert_eq!(name("plain", Dialect::Sh, true).as_deref(), Some("plain"));
        assert_eq!(
            name("./marked", Dialect::Sh, false).as_deref(),
            Some("./marked")
        );
    }

    #[test]
    fn takes_a_bare_name_from_path_as_each_shell_does() {
        let temporary = Folder::new();
        let folder = temporary.path().to_path_buf();
        let bin = folder.join("bin");
        std::fs::create_dir(&bin).unwrap();
        // A copy of a program, as only those are looked up in `PATH` everywhere.
        let program = std::env::current_exe().unwrap();
        for name in ["both.cmd", "there.cmd"] {
            std::fs::copy(&program, bin.join(name)).unwrap();
        }
        std::fs::write(folder.join("both.cmd"), "").unwrap();
        let mut ctx = in_folder(&folder);
        ctx.path = Some(bin.clone().into_os_string());
        let file = |word: &str, dialect| program_file(word, dialect, &ctx);
        assert_eq!(file("both.cmd", Dialect::Cmd), folder.join("both.cmd"));
        assert_eq!(file("both.cmd", Dialect::Sh), bin.join("both.cmd"));
        assert_eq!(file("there.cmd", Dialect::Cmd), bin.join("there.cmd"));
        // A name with a folder is not looked up.
        assert_eq!(file("./there.cmd", Dialect::Sh), folder.join("there.cmd"));
    }

    fn program_file(word: &str, dialect: Dialect, ctx: &Ctx) -> PathBuf {
        program(word, dialect, ctx).unwrap().file.unwrap()
    }

    #[test]
    fn follows_a_wrapper_into_another_folder() {
        assert_eq!(found(&["env", "X=1", "sh", "x.sh"]), here("x.sh"));
        assert_eq!(found(&["env", "-C", "sub", "sh", "x.sh"]), None);
    }

    #[test]
    fn skips_the_values_of_powershell_options() {
        for option in [
            "-ExecutionPolicy",
            "-ep",
            "-WindowStyle",
            "-Version",
            "-InputFormat",
            "-OutputFormat",
            "-of",
            "-ConfigurationName",
            "-SettingsFile",
        ] {
            let command = ["powershell", option, "value", "x.ps1"];
            assert_eq!(found(&command), here("x.ps1"), "{option}");
        }
        for command in [
            &["powershell", "-ec", "x.ps1"][..],
            &["powershell", "-wd", "sub", "x.ps1"],
            &["powershell", "-WorkingDirectory", "sub", "-File", "x.ps1"],
            &["powershell", "-File"],
            &["powershell", "-wd"],
            &["powershell", "-", "x.ps1"],
        ] {
            let expected = if command[1] == "-" {
                here("x.ps1")
            } else {
                None
            };
            assert_eq!(found(command), expected, "{command:?}");
        }
    }

    #[test]
    fn marks_a_script_after_a_working_directory_as_moved() {
        for option in ["-wd", "-WorkingDirectory"] {
            let command = ["powershell", option, "sub", "-File", "x.ps1"].map(String::from);
            let ctx = context(&crate::model::Submission::from(Spec::default()));
            let target = in_words(&command, Dialect::Direct, &ctx).unwrap();
            assert_eq!(
                (target.word.as_str(), target.moved),
                ("x.ps1", true),
                "{option}"
            );
        }
    }

    #[test]
    fn reads_text_and_says_why_it_cannot() {
        assert_eq!(decode(b"\xef\xbb\xbfecho"), Some("echo".into()));
        assert_eq!(decode(b"\xff\xfeh\0i\0"), Some("hi".into()));
        assert_eq!(decode(b"\xfe\xff\0h\0i"), Some("hi".into()));
        assert_eq!(decode(b"caf\xe9"), Some("caf\u{fffd}".into()));
        assert_eq!(decode(b"MZ\0\0"), None);

        let temporary = Folder::new();
        let file = temporary.path().join("script");
        let note = || Script::read(&file).note.unwrap_or_default();
        std::fs::write(&file, vec![b'a'; LIMIT + 1]).unwrap();
        assert!(note().contains("larger than 256 KB"), "{}", note());
        std::fs::write(&file, vec![b'a'; LIMIT]).unwrap();
        assert_eq!(Script::read(&file).text.map(|t| t.len()), Some(LIMIT));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(note(), "There is no such file.");
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Dialect, find, split};
    use crate::model::Spec;

    const PIECES: &[&str] = &[
        "a", "start", "/d", "if", "==", " ", "\t", "\n", "\"", "'", "\\", "#", "&", "|", "(", ")",
        "{", "}", "$", "<", ">", ";", "@", "^", "`", "%",
    ];

    const OPTIONS: &[&[&str]] = &[
        &["-NoProfile"],
        &["-NonInteractive"],
        &["-ExecutionPolicy", "Bypass"],
        &["-ep", "Bypass"],
        &["-WindowStyle", "Hidden"],
        &["-OutputFormat", "Text"],
    ];

    proptest! {
        #[test]
        fn any_line_splits_in_every_dialect(line in crate::testing::text(PIECES)) {
            for dialect in [Dialect::Direct, Dialect::Cmd, Dialect::PowerShell, Dialect::Sh] {
                let commands = split(&line, dialect);
                prop_assert!(commands.iter().all(|words| !words.is_empty()), "{commands:?}");
            }
        }

        #[test]
        fn quoted_words_come_back_as_they_were(
            words in proptest::collection::vec("[a-z &|;<>#(){}]{1,8}", 1..6),
        ) {
            let line: Vec<String> = words.iter().map(|word| format!("\"{word}\"")).collect();
            for dialect in [Dialect::Cmd, Dialect::PowerShell, Dialect::Sh] {
                prop_assert_eq!(split(&line.join(" "), dialect), vec![words.clone()]);
            }
        }

        #[test]
        fn finds_the_script_after_any_powershell_options(
            options in proptest::collection::vec(
                proptest::sample::select(OPTIONS),
                0..6,
            ),
            file in any::<bool>(),
        ) {
            let mut command = vec!["powershell"];
            command.extend(options.concat());
            command.extend(file.then_some("-File"));
            command.push("x.ps1");
            let spec = Spec {
                command: command.iter().map(|word| word.to_string()).collect(),
                cwd: "task-folder".into(),
                ..Spec::default()
            };
            let found = find(&crate::model::Submission::from(spec.clone())).map(|(path, _)| path);
            prop_assert_eq!(found, Some(std::path::Path::new("task-folder").join("x.ps1")));
        }
    }
}
