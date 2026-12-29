//! The scripts that a script calls, as a tree. They are read and never run, so a
//! call in a branch that is not taken is listed too. A relative path is relative
//! to the folder the task runs in, not to the folder of the script that calls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::platform;
use crate::script::{self, Ctx, Dialect, OWN, Script, Target};
use crate::wrappers;

/// A call further down than this is named and not read.
const DEPTH: usize = 5;
/// So that a tree cannot fill the disk or the page.
const COUNT: usize = 32;
const TOTAL: usize = 1024 * 1024;

struct Walk {
    as_now: bool,
    /// Files already read, so that one is not shown twice and loops end, each
    /// with the name it was shown by and whether it changes the folder.
    seen: HashMap<PathBuf, (String, bool)>,
    count: usize,
    bytes: usize,
}

/// The script at `path` with everything it calls.
pub(crate) fn tree(path: &Path, ctx: Ctx, as_now: bool) -> Script {
    let mut script = Script::read(path);
    script.as_now = as_now;
    let mut walk = Walk {
        as_now,
        seen: HashMap::from([(identity(path), (script.path.clone(), false))]),
        count: 1,
        bytes: script.text.as_ref().map_or(0, String::len),
    };
    walk.follow(&mut script, path, ctx, 1);
    script
}

/// The same file by another name is the same script.
fn identity(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

impl Walk {
    /// Reads the calls of a script, and says whether it leaves whoever runs it
    /// in another folder.
    fn follow(&mut self, script: &mut Script, path: &Path, mut ctx: Ctx, depth: usize) -> bool {
        let Some(text) = script.text.clone() else {
            return false;
        };
        let Some(dialect) = language(path, &text) else {
            return false;
        };
        ctx.own = path.parent().map(Path::to_path_buf);
        // Where in `calls` each name that was called is.
        let mut listed = HashMap::new();
        let mut full = false;
        let mut changed = false;
        // The folder as it was before each `pushd` and `setlocal`.
        let mut pushed = Vec::new();
        let mut local = Vec::new();
        for (number, line) in numbered_lines(&text, dialect) {
            for words in statements(&line, dialect) {
                let first = words[0].trim_start_matches('@').to_ascii_lowercase();
                let before = (ctx.moved, changed);
                let restored = match first.as_str() {
                    "popd" | "pop-location" => Some(pushed.pop()),
                    // Only a batch file has anything saved here.
                    "endlocal" => Some(local.pop()),
                    _ => None,
                };
                if let Some(restored) = restored {
                    if let Some((moved, was)) = restored {
                        (ctx.moved, changed) = (moved, was);
                    }
                    continue;
                }
                if dialect == Dialect::Cmd && first == "setlocal" {
                    local.push(before);
                    continue;
                }
                if script::changes_folder(&first) {
                    if matches!(first.as_str(), "pushd" | "push-location") {
                        pushed.push(before);
                    }
                    (ctx.moved, changed) = (true, true);
                    continue;
                }
                let Some(target) = called(&words, dialect, &ctx) else {
                    continue;
                };
                let carries = carries(&words, dialect, &target);
                let own_process = !shares_variables(&words, dialect, &target);
                let name = match &target.file {
                    Ok(file) => file.display().to_string(),
                    Err(_) => target.word.clone(),
                };
                let identity = target.file.as_ref().ok().map(|file| identity(file));
                if let Some(&at) = listed.get(&name) {
                    let call: &mut Script = &mut script.calls[at];
                    // One line may call it twice.
                    if call.again.last().copied().or(call.line) != Some(number) {
                        call.again.push(number);
                    }
                } else if !full {
                    listed.insert(name.clone(), script.calls.len());
                    let limit = if depth == DEPTH {
                        Some(format!("scripts are followed {DEPTH} levels deep"))
                    } else if self.count == COUNT {
                        Some(format!("a task shows at most {COUNT} scripts"))
                    } else if self.bytes >= TOTAL {
                        Some(format!("a task shows at most {} KB", TOTAL / 1024))
                    } else {
                        None
                    };
                    if let Some(limit) = limit {
                        let note = format!("Not read, and nor are later calls here: {limit}.");
                        let mut unread = self.unread(name, note);
                        unread.line = Some(number);
                        script.calls.push(unread);
                        full = true;
                    } else {
                        self.count += 1;
                        let mut child = self.child(target, name, &ctx, depth + 1);
                        (child.line, child.own_process) = (Some(number), own_process);
                        script.calls.push(child);
                    }
                }
                let moves = identity.and_then(|identity| self.seen.get(&identity));
                if carries && moves.is_some_and(|(_, moves)| *moves) {
                    (ctx.moved, changed) = (true, true);
                }
            }
        }
        // What `setlocal` saved comes back when the batch file ends.
        local.first().map_or(changed, |(_, was)| *was)
    }

    fn unread(&self, path: String, note: String) -> Script {
        Script {
            path,
            text: None,
            note: Some(note),
            as_now: self.as_now,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    fn child(&mut self, target: Target, name: String, ctx: &Ctx, depth: usize) -> Script {
        let file = match target.file {
            Ok(file) => file,
            Err(why) => return self.unread(name, why.into()),
        };
        let identity = identity(&file);
        if let Some((first, _)) = self.seen.get(&identity) {
            // Under the first name, so that both are known to be one script.
            return self.unread(first.clone(), "Shown elsewhere in this tree.".into());
        }
        self.seen.insert(identity.clone(), (name.clone(), false));
        let mut script = Script::read(&file);
        script.as_now = self.as_now;
        if !self.as_now && !file.exists() {
            // Such as one that another script writes while the task runs.
            script.note = Some("There was no such file when the task started.".into());
        }
        let length = script.text.as_ref().map_or(0, String::len);
        if self.bytes + length > TOTAL {
            let note = format!("Not shown: a task shows at most {} KB.", TOTAL / 1024);
            return self.unread(name, note);
        }
        self.bytes += length;
        let mut ctx = ctx.clone();
        ctx.moved = target.moved;
        if self.follow(&mut script, &file, ctx, depth)
            && let Some(seen) = self.seen.get_mut(&identity)
        {
            seen.1 = true;
        }
        script
    }
}

/// The language of a script whose calls can be read. Calls inside other
/// languages are not looked for.
pub(crate) fn dialect_of(path: &Path) -> Option<Dialect> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "cmd" | "bat" => Some(Dialect::Cmd),
        "ps1" => Some(Dialect::PowerShell),
        "sh" | "bash" => Some(Dialect::Sh),
        _ => None,
    }
}

/// The language of a script, going by its first line when its name does not say.
pub(crate) fn language(path: &Path, text: &str) -> Option<Dialect> {
    if path.extension().is_some() {
        return dialect_of(path);
    }
    // Without a `#!` it was read into the shell that called it.
    let shell = text.strip_prefix("#!").is_none_or(|rest| {
        let line = rest.lines().next().unwrap_or_default();
        line.split(['/', ' ', '\t'])
            .any(|word| matches!(word, "sh" | "bash" | "dash" | "zsh"))
    });
    shell.then_some(Dialect::Sh)
}

/// Whether the folder that the called script ends in is the caller's too.
fn carries(words: &[String], dialect: Dialect, target: &Target) -> bool {
    let first = words[0].trim_start_matches('@').to_ascii_lowercase();
    let kind = target.file.as_ref().ok().and_then(|file| dialect_of(file));
    match dialect {
        // Without `call` the caller does not go on at all.
        Dialect::Cmd => first == "call" && kind == Some(Dialect::Cmd),
        // A script runs in the session of its caller, however it is named.
        Dialect::PowerShell => {
            kind == Some(Dialect::PowerShell)
                && wrappers::inner(words, dialect).words == words
                && !["powershell", "pwsh"]
                    .iter()
                    .any(|x| first.trim_end_matches(".exe").ends_with(x))
        }
        _ => matches!(first.as_str(), "." | "source"),
    }
}

/// Whether the called script changes the variables of whoever calls it.
fn shares_variables(words: &[String], dialect: Dialect, target: &Target) -> bool {
    if carries(words, dialect, target) {
        return true;
    }
    // Without `call` the batch file goes on in the same `cmd`.
    let first = words[0].trim_start_matches('@').to_ascii_lowercase();
    let file = first.rsplit(['/', '\\']).next().unwrap_or_default();
    dialect == Dialect::Cmd
        && target.file.as_ref().ok().and_then(|file| dialect_of(file)) == Some(Dialect::Cmd)
        && !matches!(file, "cmd" | "cmd.exe")
        && wrappers::inner(words, dialect).words == words
}

/// The commands of one line of a script, each without its conditions, and with
/// what `eval` and `Invoke-Expression` are given read as commands too.
pub(crate) fn statements(line: &str, dialect: Dialect) -> Vec<Vec<String>> {
    let mut statements = Vec::new();
    for words in script::split(line, dialect) {
        let words = command(words, dialect);
        let Some(first) = words.first() else {
            continue;
        };
        let text = match dialect {
            Dialect::Sh if first == "eval" => Some(words[1..].join(" ")),
            Dialect::PowerShell
                if first.eq_ignore_ascii_case("iex")
                    || first.eq_ignore_ascii_case("invoke-expression") =>
            {
                words[1..]
                    .iter()
                    .find(|word| !word.starts_with('-'))
                    .cloned()
            }
            _ => None,
        };
        match text {
            // The text is shorter than the line it was in, so this ends.
            Some(text) => statements.extend(self::statements(&text, dialect)),
            None => statements.push(words),
        }
    }
    statements
}

/// The lines of a script that may run something, with the ways to name its own
/// folder replaced by `OWN`.
pub(crate) fn lines(text: &str, dialect: Dialect) -> Vec<String> {
    let lines = numbered_lines(text, dialect).into_iter();
    lines.map(|(_, line)| line).collect()
}

/// `lines`, each with the number of the line that ends it.
pub(crate) fn numbered_lines(text: &str, dialect: Dialect) -> Vec<(usize, String)> {
    let continuation = match dialect {
        Dialect::Cmd => '^',
        Dialect::PowerShell => '`',
        _ => '\\',
    };
    let mut lines = Vec::new();
    let mut line = String::new();
    // The line that ends a block of text, which is not code.
    let mut until: Option<String> = None;
    for (at, raw) in text.lines().enumerate() {
        if let Some(end) = &until {
            let trimmed = raw.trim_start();
            let ended = match end.as_str() {
                "#>" => trimmed.contains("#>"),
                "'@" | "\"@" => trimmed.starts_with(end.as_str()),
                _ => trimmed.trim_end() == end,
            };
            if ended {
                until = None;
            }
            continue;
        }
        if let Some(start) = raw.trim_end().strip_suffix(continuation) {
            line.push_str(start);
            continue;
        }
        line.push_str(raw);
        let done = std::mem::take(&mut line);
        let start = done
            .trim_start()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        match dialect {
            Dialect::Cmd => {
                if start.starts_with("::") || start.split_whitespace().next() == Some("rem") {
                    continue;
                }
            }
            Dialect::PowerShell => {
                let end = done.trim_end();
                if start.starts_with("<#") {
                    if !start.contains("#>") {
                        until = Some("#>".into());
                    }
                    continue;
                } else if end.ends_with("@'") {
                    until = Some("'@".into());
                } else if end.ends_with("@\"") {
                    until = Some("\"@".into());
                }
            }
            _ => until = here_document(&done),
        }
        lines.push((at + 1, own_folder(&done, dialect)));
    }
    lines
}

/// The word that ends the here-document that a line of `sh` starts.
fn here_document(line: &str) -> Option<String> {
    let (before, after) = line.split_once("<<")?;
    // `<<<` gives a word, and a comment starts nothing.
    if after.starts_with('<') || before.trim_start().starts_with('#') {
        return None;
    }
    let after = after.trim_start_matches('-').trim_start();
    let word: String = after
        .trim_start_matches(['\'', '"', '\\'])
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    // A number is a shift, as in `$((1 << 2))`.
    word.starts_with(|c: char| !c.is_ascii_digit())
        .then_some(word)
}

fn own_folder(line: &str, dialect: Dialect) -> String {
    let own = OWN.to_string();
    // A script written for Windows names folders with `\`.
    let windows = platform::with_native_separators;
    match dialect {
        // It ends in a separator of its own.
        Dialect::Cmd => replace_any_case(&windows(line), "%~dp0", &format!("{own}/")),
        Dialect::PowerShell => {
            let line = replace_any_case(&windows(line), "${PSScriptRoot}", &own);
            replace_any_case(&line, "$PSScriptRoot", &own)
        }
        _ => {
            let mut line = line.replace("${0%/*}", &own);
            for name in ["$0", "${BASH_SOURCE[0]}", "$BASH_SOURCE"] {
                for form in [
                    format!("$(dirname \"{name}\")"),
                    format!("$(dirname -- \"{name}\")"),
                    format!("$(dirname {name})"),
                ] {
                    line = line.replace(&form, &own);
                }
            }
            line
        }
    }
}

fn replace_any_case(line: &str, from: &str, to: &str) -> String {
    // Lower case ASCII keeps every position.
    let lower = line.to_ascii_lowercase();
    let mut out = String::new();
    let mut done = 0;
    for (at, found) in lower.match_indices(&from.to_ascii_lowercase()) {
        out.push_str(&line[done..at]);
        out.push_str(to);
        done = at + found.len();
    }
    out.push_str(&line[done..]);
    out
}

/// The command among words that may start with a condition or a loop.
pub(crate) fn command(mut words: Vec<String>, dialect: Dialect) -> Vec<String> {
    // What a command gives may be kept in a variable.
    if dialect == Dialect::PowerShell
        && words.len() > 2
        && words[0].starts_with('$')
        && words[1] == "="
    {
        words.drain(..2);
    }
    while let Some(word) = words.first() {
        let taken = match word.to_ascii_lowercase().as_str() {
            "if" | "@if" if dialect == Dialect::Cmd => wrappers::condition(&words),
            "if" | "then" | "do" | "else" | "elif" | "while" | "until" | "!" | "{" | "}" => 1,
            _ => break,
        };
        // At least one word goes, so this ends.
        words.drain(..taken.max(1));
    }
    words
}

/// The script that one command of a script runs.
fn called(words: &[String], dialect: Dialect, ctx: &Ctx) -> Option<Target> {
    if dialect == Dialect::PowerShell
        && let [join, folder, file, ..] = words
        && join.eq_ignore_ascii_case("join-path")
        && folder.len() == 1
        && folder.starts_with(OWN)
    {
        return script::in_words(&[format!("{OWN}/{file}")], dialect, ctx);
    }
    script::in_words(words, dialect, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Spec;

    /// A folder of its own for one test, removed afterwards.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str, files: &[(&str, &str)]) -> Folder {
            let folder =
                std::env::temp_dir().join(format!("rtq-calls-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            for (file, text) in files {
                let file = folder.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            Folder(folder)
        }

        /// The tree of the script a command runs in this folder.
        fn read(&self, command: &[&str]) -> Script {
            self.read_as(command, false)
        }

        fn read_as(&self, command: &[&str], as_now: bool) -> Script {
            let spec = Spec {
                command: command.iter().map(|w| w.to_string()).collect(),
                cwd: self.0.display().to_string(),
                ..Spec::default()
            };
            script::read(&spec, as_now).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Each script below the first, indented by its depth, by file name, and
    /// with a `?` when it has no text.
    fn names(script: &Script) -> Vec<String> {
        let mut out = Vec::new();
        for call in &script.calls {
            let name = call.path.rsplit(['/', '\\']).next().unwrap();
            let unread = if call.text.is_none() { "?" } else { "" };
            out.push(format!("{name}{unread}"));
            out.extend(names(call).iter().map(|x| format!(" {x}")));
        }
        out
    }

    #[test]
    fn keeps_every_line_that_calls_a_script() {
        let folder = Folder::new(
            "lines",
            &[
                (
                    "job.sh",
                    "sh a.sh; sh a.sh\nsh b.sh\nsh a.sh\nsh b.sh\nsh a.sh\n",
                ),
                ("a.sh", "make"),
                ("b.sh", "make"),
            ],
        );
        let job = folder.read(&["sh", "job.sh"]);
        let lines = |call: &Script| (call.line, call.again.clone());
        assert_eq!(lines(&job.calls[0]), (Some(1), vec![3, 5]));
        assert_eq!(lines(&job.calls[1]), (Some(2), vec![4]));
    }

    #[test]
    fn follows_a_batch_file() {
        let folder = Folder::new(
            "cmd",
            &[
                (
                    "jobs/job.cmd",
                    "@echo off\n\
                     rem call no.cmd\n\
                     :: call no.cmd\n\
                     echo call no.cmd\n\
                     call \"%~dp0next.cmd\" arg\n\
                     if exist x.txt call branch.cmd\n\
                     if \"%A%\"==\"1\" (\n  powershell -File tool.ps1\n) else call other.bat\n\
                     call %~DP0next.cmd\n",
                ),
                ("jobs/next.cmd", "call here.cmd ^\n  arg\npython run.py\n"),
                ("branch.cmd", ""),
                ("here.cmd", ""),
                ("run.py", "import os\nos.system('call no.cmd')\n"),
            ],
        );
        let tree = folder.read(&["cmd", "/c", "jobs/job.cmd"]);
        assert_eq!(
            names(&tree),
            [
                "next.cmd",
                " here.cmd",
                " run.py",
                "branch.cmd",
                "tool.ps1?",
                "other.bat?",
            ]
        );
        assert_eq!(
            tree.calls[2].note.as_deref(),
            Some("There was no such file when the task started.")
        );
    }

    #[test]
    fn follows_powershell_and_sh() {
        let folder = Folder::new(
            "shells",
            &[
                (
                    "s/a.ps1",
                    "# don't call no.ps1\n\
                     <#\n .\\no.ps1\n#>\n\
                     $text = @'\n.\\no.ps1\n'@\n\
                     . \"$PSScriptRoot/b.ps1\"\n\
                     if ($x) { & .\\c.ps1 -Verbose }\n\
                     . (Join-Path $PSScriptRoot 'd.ps1')\n\
                     $out = sh e.sh\n",
                ),
                ("s/b.ps1", ""),
                ("c.ps1", ""),
                ("s/d.ps1", ""),
                (
                    "e.sh",
                    "cat <<EOF\n./no.sh\nEOF\n\
                     if true; then . \"$(dirname \"$0\")/f.sh\"; fi\n\
                     bash g.sh # ./no.sh\n",
                ),
                ("f.sh", ""),
                ("g.sh", ""),
            ],
        );
        assert_eq!(
            names(&folder.read(&["pwsh", "-File", "s/a.ps1"])),
            ["b.ps1", "c.ps1", "d.ps1", "e.sh", " f.sh", " g.sh"]
        );
    }

    #[test]
    fn says_when_the_file_cannot_be_told() {
        let folder = Folder::new(
            "unknown",
            &[
                (
                    "a.sh",
                    "\"$TOOLS/x.sh\"\ncd sub\n./y.sh\n\"$(dirname \"$0\")/z.sh\"\n",
                ),
                ("z.sh", ""),
            ],
        );
        let tree = folder.read(&["sh", "a.sh"]);
        assert_eq!(names(&tree), ["x.sh?", "y.sh?", "z.sh"]);
        assert!(tree.calls[0].note.as_ref().unwrap().contains("a variable"));
        assert!(tree.calls[1].note.as_ref().unwrap().contains("of folder"));
    }

    #[test]
    fn a_change_of_folder_carries_back_to_the_caller() {
        let folder = Folder::new(
            "carried",
            &[
                ("moves.cmd", "cd sub\n"),
                ("deeper.cmd", "call moves.cmd\n"),
                ("local.cmd", "setlocal\ncd sub\n"),
                ("ended.cmd", "setlocal\ncd sub\nendlocal\n"),
                ("back.cmd", "pushd sub\npopd\n"),
                ("x.cmd", ""),
                ("moves.sh", "cd sub\n"),
                ("x.sh", ""),
                ("moves.ps1", "Set-Location sub\n"),
                ("x.ps1", ""),
            ],
        );
        // Whether the file of the last call can still be told.
        let told = |file: &str, text: &str| {
            std::fs::write(folder.0.join(file), text).unwrap();
            let command: &[&str] = match dialect_of(Path::new(file)) {
                Some(Dialect::Cmd) => &["cmd", "/c", file],
                Some(Dialect::PowerShell) => &["pwsh", "-File", file],
                _ => &["sh", file],
            };
            let tree = folder.read(command);
            tree.calls.last().unwrap().text.is_some()
        };
        for (called, carried) in [
            ("call moves.cmd", true),
            ("call deeper.cmd", true),
            ("call local.cmd", false),
            ("call ended.cmd", false),
            ("call back.cmd", false),
            ("setlocal\ncd sub\nendlocal", false),
            ("cmd /c moves.cmd", false),
            ("start /wait moves.cmd", false),
        ] {
            let text = format!("{called}\ncall x.cmd\n");
            assert_eq!(told("job.cmd", &text), !carried, "{called}");
        }
        for (called, carried) in [
            (". ./moves.sh", true),
            ("source ./moves.sh", true),
            ("sh moves.sh", false),
            ("./moves.sh", false),
        ] {
            let text = format!("{called}\n./x.sh\n");
            assert_eq!(told("job.sh", &text), !carried, "{called}");
        }
        for (called, carried) in [
            (". .\\moves.ps1", true),
            ("& .\\moves.ps1", true),
            ("powershell -File moves.ps1", false),
            (
                "Start-Process powershell -ArgumentList '-File','moves.ps1'",
                false,
            ),
        ] {
            let text = format!("{called}\n.\\x.ps1\n");
            assert_eq!(told("job.ps1", &text), !carried, "{called}");
        }
    }

    #[test]
    fn says_which_scripts_run_with_variables_of_their_own() {
        let mut files = vec![
            (
                "job.cmd",
                "call a.cmd\nb.cmd\ncmd /c c.cmd\nCMD.EXE /c d.cmd\n\
                 tools/cmd.exe /c e.cmd\nstart /wait f.cmd\ng.ps1\n",
            ),
            ("job.sh", ". ./h.sh\n./i.sh\n"),
            ("job.ps1", "./j.ps1\ncmd /c k.cmd\n"),
        ];
        let called = [
            "a.cmd", "b.cmd", "c.cmd", "d.cmd", "e.cmd", "f.cmd", "g.ps1", "h.sh", "i.sh", "j.ps1",
            "k.cmd",
        ];
        files.extend(called.map(|name| (name, "")));
        let folder = Folder::new("variables", &files);
        let own = |command: &[&str]| -> Vec<bool> {
            let tree = folder.read(command);
            tree.calls.iter().map(|call| call.own_process).collect()
        };
        assert_eq!(
            own(&["cmd", "/c", "job.cmd"]),
            [false, false, true, true, true, true, true]
        );
        assert_eq!(own(&["sh", "job.sh"]), [false, true]);
        assert_eq!(own(&["pwsh", "-File", "job.ps1"]), [false, true]);
    }

    #[test]
    fn says_why_a_script_that_is_not_there_has_no_text() {
        let folder = Folder::new("gone", &[("a.sh", "sh b.sh\nsh gone.sh\n"), ("b.sh", "")]);
        for (as_now, note) in [
            (false, "There was no such file when the task started."),
            (true, "There is no such file."),
        ] {
            let tree = folder.read_as(&["sh", "a.sh"], as_now);
            assert_eq!(tree.calls[0].note, None, "as now: {as_now}");
            assert_eq!(tree.calls[1].note.as_deref(), Some(note));
        }
    }

    #[test]
    fn shows_a_script_that_just_fits() {
        let job = "sh a.sh\nsh b.sh\nsh c.sh\nsh d.sh\nsh e.sh\n";
        let full = "#".repeat(TOTAL / 4);
        // With the job itself this makes exactly the most that is shown.
        let rest = "#".repeat(TOTAL / 4 - job.len());
        let folder = Folder::new(
            "full",
            &[
                ("job.sh", job),
                ("a.sh", &full),
                ("b.sh", &full),
                ("c.sh", &full),
                ("d.sh", &rest),
                ("e.sh", ""),
            ],
        );
        let tree = folder.read(&["sh", "job.sh"]);
        let shown: Vec<bool> = tree.calls.iter().map(|call| call.text.is_some()).collect();
        assert_eq!(shown, [true, true, true, true, false]);
    }

    #[test]
    fn leaves_out_the_lines_that_run_nothing() {
        let check = |dialect, text, expected: &[(usize, &str)]| {
            let lines = numbered_lines(text, dialect);
            let lines: Vec<(usize, &str)> = lines.iter().map(|(n, l)| (*n, l.as_str())).collect();
            assert_eq!(lines, expected, "{dialect:?}");
        };
        check(
            Dialect::Cmd,
            "rem a\n:: b\n@REM c\necho <<d\ncall e ^\nf\n",
            &[(4, "echo <<d"), (6, "call e f")],
        );
        check(
            Dialect::PowerShell,
            "a `\nb\n<#\nc\nd #>\ne\n\
                 $f = @'\ng\n'@ | h\ni\n\
                 $j = @\"\nk\n\"@)\nl\n",
            &[
                (2, "a b"),
                (6, "e"),
                (7, "$f = @'"),
                (10, "i"),
                (11, "$j = @\""),
                (14, "l"),
            ],
        );
        check(
            Dialect::Sh,
            "cat <<A_1 >b\nc\nA_1\nread d <<<e\n# <<F\nls g\\ h \\\ni\n",
            &[
                (1, "cat <<A_1 >b"),
                (4, "read d <<<e"),
                (5, "# <<F"),
                (7, "ls g\\ h i"),
            ],
        );
    }

    #[test]
    fn takes_the_conditions_off_a_command() {
        let of = |words: &[&str], dialect| {
            command(words.iter().map(|w| w.to_string()).collect(), dialect)
        };
        assert_eq!(of(&["if", "a.sh"], Dialect::Sh), ["a.sh"]);
        assert_eq!(of(&["$x", "="], Dialect::PowerShell), ["$x", "="]);
    }

    #[test]
    fn says_when_start_process_hides_the_script() {
        let folder = Folder::new(
            "hidden",
            &[(
                "a.ps1",
                "Start-Process powershell -ArgumentList $arguments\n",
            )],
        );
        let tree = folder.read(&["pwsh", "-File", "a.ps1"]);
        let note = tree.calls[0].note.as_ref().unwrap();
        assert!(note.contains("cannot read the arguments"), "{note}");
    }

    #[test]
    fn a_word_without_an_extension_is_a_script_only_when_one_is_there() {
        let folder = Folder::new(
            "unnamed",
            &[
                ("job.cmd", "echo x\ncargo build\nbuild\nboth\ncall :label\n"),
                ("echo.cmd", ""),
                ("both.exe", ""),
                ("both.cmd", ""),
                ("job.sh", "./tool\n./data\nbuild\nsh data\n"),
                ("tool", "#!/bin/sh\n"),
                ("data", ""),
                ("build.cmd", ""),
                ("build", "#!/bin/sh\n"),
            ],
        );
        assert_eq!(
            names(&folder.read(&["cmd", "/c", "job.cmd"])),
            ["build.cmd"]
        );
        assert_eq!(names(&folder.read(&["sh", "job.sh"])), ["tool", "data"]);
    }

    #[test]
    fn ends_loops_and_stops_at_the_limits() {
        let many: String = (0..40).map(|i| format!("sh n{i}.sh\n")).collect();
        let large = "#".repeat(250 * 1024);
        let big: String = (0..6).map(|i| format!("sh big{i}.sh\n")).collect();
        let bigs: Vec<String> = (0..6).map(|i| format!("big{i}.sh")).collect();
        let mut files = vec![
            ("loop.sh", "sh loop2.sh\n"),
            ("loop2.sh", "sh loop.sh\n"),
            ("1.sh", "sh 2.sh\n"),
            ("2.sh", "sh 3.sh\n"),
            ("3.sh", "sh 4.sh\n"),
            ("4.sh", "sh 5.sh\n"),
            ("5.sh", "sh 6.sh\n"),
            ("6.sh", ""),
            ("many.sh", many.as_str()),
            ("big.sh", big.as_str()),
        ];
        files.extend(bigs.iter().map(|name| (name.as_str(), large.as_str())));
        let folder = Folder::new("limits", &files);

        let tree = folder.read(&["sh", "loop.sh"]);
        assert_eq!(names(&tree), ["loop2.sh", " loop.sh?"]);

        let tree = folder.read(&["sh", "1.sh"]);
        assert_eq!(
            names(&tree),
            ["2.sh", " 3.sh", "  4.sh", "   5.sh", "    6.sh?"]
        );

        let tree = folder.read(&["sh", "many.sh"]);
        assert_eq!(tree.calls.len(), COUNT);
        let last = tree.calls.last().unwrap().note.as_ref().unwrap();
        assert!(last.contains("at most 32 scripts"), "{last}");

        let tree = folder.read(&["sh", "big.sh"]);
        let shown = tree.calls.iter().filter(|c| c.text.is_some()).count();
        assert_eq!(shown, 4);
        let last = tree.calls.last().unwrap().note.as_ref().unwrap();
        assert!(last.contains("at most 1024 KB"), "{last}");
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Dialect, lines, statements, tree};
    use crate::model::Spec;
    use crate::script;
    use crate::testing::Folder;

    /// How each language calls the script `t<n>`, on one line and on two.
    const CALLS: [(&str, &str, &str); 3] = [
        ("cmd", "call t{}.cmd", "call ^\n t{}.cmd"),
        ("ps1", "& ./t{}.ps1", "& `\n ./t{}.ps1"),
        ("sh", "sh ./t{}.sh", "sh \\\n ./t{}.sh"),
    ];

    /// Lines that call nothing.
    const QUIET: [&str; 3] = ["", "# call t0.cmd", "echo t0"];

    const PIECES: &[&str] = &[
        "a",
        "call ",
        "rem ",
        "::",
        "if ",
        "not ",
        "exist ",
        "eval ",
        "iex ",
        "$x",
        " = ",
        " ",
        "\n",
        "\r\n",
        "\"",
        "'",
        "\\",
        "^",
        "`",
        "<<",
        "<<-",
        "<<<",
        "EOF",
        "<#",
        "#>",
        "@'",
        "'@",
        "@\"",
        "\"@",
        "%~dp0",
        "$PSScriptRoot",
        "${PSScriptRoot}",
        "$0",
        "${0%/*}",
        "$BASH_SOURCE",
        "$(dirname \"$0\")",
        "(",
        ")",
        "{",
        "}",
        "&",
        "|",
        ";",
        "==",
        "/i ",
    ];

    proptest! {
        /// Each script that is called knows every line of its caller that calls
        /// it, by the number that the page shows: that of the line which ends
        /// the command. The page marks these.
        #[test]
        fn a_called_script_has_the_lines_that_call_it(
            steps in proptest::collection::vec(
                prop_oneof![
                    (0..QUIET.len()).prop_map(Err),
                    // The last of the scripts is not there.
                    (0..4usize, any::<bool>()).prop_map(Ok),
                ],
                0..20,
            ),
            dialect in 0..CALLS.len(),
            crlf in any::<bool>(),
        ) {
            let (kind, one, two) = CALLS[dialect];
            let mut lines: Vec<String> = Vec::new();
            // Each script that is called, with the lines that do, in the order
            // they are first called.
            let mut expected: Vec<(usize, Vec<usize>)> = Vec::new();
            for step in &steps {
                match *step {
                    // `#` starts no comment in a batch file, where the line
                    // names a program called `#`.
                    Err(quiet) => lines.push(QUIET[quiet].into()),
                    Ok((target, split)) => {
                        let call = if split { two } else { one };
                        let call = call.replace("{}", &target.to_string());
                        lines.extend(call.split('\n').map(str::to_string));
                        match expected.iter_mut().find(|(t, _)| *t == target) {
                            Some((_, at)) => at.push(lines.len()),
                            None => expected.push((target, vec![lines.len()])),
                        }
                    }
                }
            }
            let folder = Folder::new();
            for target in 0..3 {
                folder.write(&format!("t{target}.{kind}"), "echo hello\n");
            }
            let text = lines.join(if crlf { "\r\n" } else { "\n" });
            let job = folder.write(&format!("job.{kind}"), &text);
            let spec = Spec {
                cwd: folder.path().display().to_string(),
                ..Spec::default()
            };
            let read = tree(&job, script::context(&spec), false);
            let found: Vec<(String, Vec<usize>)> = read
                .calls
                .iter()
                .map(|call| {
                    let name = call.path.rsplit(['/', '\\']).next().unwrap().to_string();
                    let at = call.line.into_iter().chain(call.again.iter().copied());
                    (name, at.collect())
                })
                .collect();
            let expected: Vec<(String, Vec<usize>)> = expected
                .into_iter()
                .map(|(target, at)| (format!("t{target}.{kind}"), at))
                .collect();
            prop_assert_eq!(found, expected, "{}", text);
        }

        /// With what reads the lines next, as that is given the same free text.
        #[test]
        fn any_script_is_read_in_every_dialect(text in crate::testing::text(PIECES)) {
            for dialect in [Dialect::Direct, Dialect::Cmd, Dialect::PowerShell, Dialect::Sh] {
                for line in lines(&text, dialect) {
                    let _ = statements(&line, dialect);
                }
            }
        }
    }
}
