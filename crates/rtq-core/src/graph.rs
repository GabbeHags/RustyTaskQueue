//! The scripts of a task as a graph, with how far the task has got. A script
//! called within the shell that runs its caller cannot be seen from outside, so
//! much of this is worked out from the programs that were seen to run: it is a
//! guess, and says so.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::calls;
use crate::chain;
use crate::model::{State, Task};
use crate::platform;
use crate::processes::Tree;
use crate::programs::{self, Program, Progressed, Ran, Source};
use crate::script::{self, Ctx, Dialect, OWN, Script, builtin};
use crate::wrappers;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    NotStarted,
    Running,
    Done,
    /// The task ended without reaching it.
    Skipped,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    pub path: String,
    pub state: Progress,
    /// How many times it was seen to run; 0 if that cannot be told.
    pub runs: u32,
    pub ran_ms: Option<u64>,
    /// Worked out from the programs it runs, so times are about right at best.
    pub guessed: bool,
    /// What it was expected to take when the task was added.
    #[serde(default)]
    pub expected_ms: Option<u64>,
    /// Parts of it were unknown, so it was expected to take longer than that.
    /// With no `expected_ms`, nothing of it was known.
    #[serde(default)]
    pub expected_at_least: bool,
    /// No text names it: only the processes show that it ran.
    #[serde(default)]
    pub seen_only: bool,
    /// The file that the processes show a call ran, where the text does not
    /// say which it is. `path` stays what the text has.
    #[serde(default)]
    pub found: Option<String>,
}

/// The first node is the script of the task.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    /// Caller and called, as places in `nodes`.
    pub edges: Vec<(usize, usize)>,
    /// The programs that the scripts run, each script's in the order of its
    /// lines.
    #[serde(default)]
    pub programs: Vec<Program>,
    /// The first node is not a script but a line of commands joined with `&&`.
    /// Its boxes in `programs` are those commands, in order.
    #[serde(default)]
    pub chain: bool,
    /// Why a line of several commands has no box for each of them.
    #[serde(default)]
    pub note: Option<String>,
}

/// What is known of one script before looking at any process.
#[derive(Default)]
pub(crate) struct File {
    key: String,
    pub path: String,
    pub text: Option<String>,
    /// Every line that may take time is among `commands` or the calls.
    pub readable: bool,
    /// The programs it runs, and how many of its lines run each.
    pub commands: HashMap<Vec<String>, u32>,
    /// Some caller starts it as a process of its own.
    spawned: bool,
    /// Only the processes show it.
    seen_only: bool,
    /// The text does not say which file it is.
    unresolved: bool,
    /// What a process shows the file to be, then.
    found: Option<String>,
}

/// When something of a script ran; no end while it still does.
pub(crate) type Span = (u64, Option<u64>);

#[derive(Default)]
struct Seen {
    /// Processes that run the script itself.
    direct: Vec<Span>,
    /// Programs that only this script runs.
    programs: Vec<(Span, Vec<String>)>,
    /// What was seen of the scripts that only this one calls.
    called: Vec<Span>,
}

impl Seen {
    fn spans(&self) -> impl Iterator<Item = Span> {
        let programs = self.programs.iter().map(|(span, _)| *span);
        self.direct
            .iter()
            .copied()
            .chain(programs)
            .chain(self.called.iter().copied())
    }
}

/// The same path written another way.
pub(crate) fn key(path: &str) -> String {
    platform::path_key(path.replace('\\', "/"))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The last part of a path, as it is compared.
pub(crate) fn file_name_key(path: &str) -> String {
    file_name(&key(path)).to_string()
}

/// A program by its name alone: a script may give it without the folder.
pub(crate) fn program(word: &str) -> String {
    let name = key(word);
    let name = file_name(&name);
    name.strip_suffix(".exe").unwrap_or(name).to_string()
}

/// A command line as its arguments, with the quotes taken off. Backslashes
/// stand for themselves, except before a quote: each two there are one, and an
/// odd one left over makes the quote part of the argument. That is how Windows
/// programs read them, so that `"C:\dir\\"` is a folder ending in one.
pub(crate) fn arguments(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut started) = (false, false);
    let mut backslashes = 0;
    for c in line.chars() {
        if c == '\\' {
            backslashes += 1;
            started = true;
            continue;
        }
        let kept = if c == '"' {
            backslashes / 2
        } else {
            backslashes
        };
        word.extend(std::iter::repeat_n('\\', kept));
        let escaped = backslashes % 2 == 1;
        backslashes = 0;
        if c == '"' && !escaped {
            quoted = !quoted;
            started = true;
        } else if c.is_whitespace() && !quoted {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(c);
            started = true;
        }
    }
    word.extend(std::iter::repeat_n('\\', backslashes));
    if started {
        words.push(word);
    }
    words
}

/// Whether a call starts a process of its own, rather than running in the shell
/// of the caller.
fn spawns(first: &str, script: &str, dialect: Dialect) -> bool {
    let name = program(first.trim_start_matches('@'));
    // A variable's name is in any case, also where file names are not.
    let comspec = ["%comspec%", "!comspec!", "$env:comspec"]
        .iter()
        .any(|x| first.trim_start_matches('@').eq_ignore_ascii_case(x));
    let interpreter = ["cmd", "powershell", "pwsh", "sh", "bash", "py", "node"]
        .contains(&name.as_str())
        || name.starts_with("python");
    // A shell runs its own kind of script itself, and hands any other to a
    // process.
    let other = match dialect {
        Dialect::Cmd => !matches!(calls::dialect_of(Path::new(script)), Some(Dialect::Cmd)),
        Dialect::PowerShell => !matches!(
            calls::dialect_of(Path::new(script)),
            Some(Dialect::PowerShell)
        ),
        _ => !matches!(name.as_str(), "." | "source"),
    };
    comspec || interpreter || other
}

/// Whether a word of `sh` only sets a variable for the command after it.
pub(crate) fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Whether a built-in of a shell may take long, or run something that cannot be
/// read off the line.
fn hides_work(word: &str, dialect: Dialect) -> bool {
    let word = word.to_ascii_lowercase();
    match dialect {
        Dialect::Cmd => ["for", "start"].contains(&word.as_str()),
        Dialect::PowerShell => ["start-", "invoke-", "wait-"]
            .iter()
            .any(|verb| word.starts_with(verb)),
        _ => word == "eval",
    }
}

/// Reads off a script the programs it runs, and the calls it makes to processes,
/// and whether that is all of it.
fn commands(script: &Script, ctx: &Ctx) -> (HashMap<Vec<String>, u32>, HashSet<String>, bool) {
    let mut commands = HashMap::new();
    let mut readable = true;
    let mut spawned = HashSet::new();
    let path = Path::new(&script.path);
    let Some(text) = &script.text else {
        return (commands, spawned, false);
    };
    let Some(dialect) = calls::language(path, text) else {
        return (commands, spawned, false);
    };
    let folder = path.parent().unwrap_or(Path::new("")).display().to_string();
    let mut ctx = ctx.clone();
    ctx.own = path.parent().map(Path::to_path_buf);
    for line in calls::lines(text, dialect) {
        for mut words in calls::statements(&line, dialect) {
            if words[0]
                .trim_start_matches('@')
                .eq_ignore_ascii_case("call")
            {
                words.remove(0);
            }
            if dialect == Dialect::Sh {
                let before = words
                    .iter()
                    .take_while(|w| *w == "exec" || assignment(w))
                    .count();
                words.drain(..before);
            }
            let inner = wrappers::inner(&words, dialect);
            if let Some(target) = script::in_words(&words, dialect, &ctx) {
                let Some(first) = inner.words.first() else {
                    continue;
                };
                // A name that holds a variable matches no process.
                if !inner.elsewhere
                    && (inner.process || spawns(first, &target.word, dialect))
                    && !target.word.contains(['$', '%'])
                {
                    spawned.insert(file_name(&key(&target.word)).to_string());
                }
                continue;
            }
            // With arguments that are added on the way, no process would match.
            if inner.more || inner.elsewhere || inner.hidden.is_some() {
                readable = false;
                continue;
            }
            let mut words = inner.words;
            let Some(first) = words.first() else {
                continue;
            };
            let first = first.trim_start_matches('@').to_string();
            // What a variable holds is not known.
            let variable = words
                .iter()
                .any(|w| w.contains('$') || w.matches('%').count() > 1 || w.contains('!'));
            // A name before `=` is a key of a table in PowerShell.
            let key = words.get(1).is_some_and(|w| w == "=");
            // A label of a batch file.
            let label = dialect == Dialect::Cmd && first.starts_with(':');
            if key || first.is_empty() || first.contains('=') || label {
                continue;
            }
            if builtin(&first, dialect) {
                readable &= !hides_work(&first, dialect);
                continue;
            }
            if variable {
                readable = false;
                continue;
            }
            words[0] = first;
            let mut words: Vec<String> = words
                .iter()
                .map(|w| match w.as_str() {
                    "\"\"" => String::new(),
                    _ => w.replace(OWN, &folder),
                })
                .collect();
            words[0] = program(&words[0]);
            *commands.entry(words).or_insert(0) += 1;
        }
    }
    (commands, spawned, readable)
}

pub(crate) fn node(path: &str) -> Node {
    Node {
        path: path.to_string(),
        state: Progress::Unknown,
        runs: 0,
        ran_ms: None,
        guessed: false,
        expected_ms: None,
        expected_at_least: false,
        seen_only: false,
        found: None,
    }
}

/// Every script once, with a link for each call.
fn collect(
    script: &Script,
    ctx: &Ctx,
    files: &mut Vec<File>,
    nodes: &mut Vec<Node>,
    edges: &mut Vec<(usize, usize)>,
) -> usize {
    let name = key(&script.path);
    let place = files.iter().position(|f| f.key == name).unwrap_or_else(|| {
        files.push(File {
            key: name,
            path: script.path.clone(),
            text: script.text.clone(),
            unresolved: script.unresolved(),
            // Filled in from the processes once the task had ended.
            found: (script.note.as_deref() == Some(script::FOUND)).then(|| script.path.clone()),
            ..File::default()
        });
        nodes.push(node(&script.path));
        files.len() - 1
    });
    let (commands, spawned, readable) = commands(script, ctx);
    // A script met again further down is listed there without its calls.
    files[place].readable |= readable;
    if !commands.is_empty() {
        files[place].commands = commands;
    }
    for call in &script.calls {
        let child = collect(call, ctx, files, nodes, edges);
        if spawned.contains(file_name(&files[child].key)) {
            files[child].spawned = true;
        }
        if child != place && !edges.contains(&(place, child)) {
            edges.push((place, child));
        }
    }
    place
}

/// The scripts of a task and who calls whom, in the order of the graph.
pub(crate) struct Outline {
    pub files: Vec<File>,
    pub edges: Vec<(usize, usize)>,
}

pub(crate) fn outline(script: &Script, ctx: &Ctx) -> Outline {
    let (mut files, mut nodes, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    collect(script, ctx, &mut files, &mut nodes, &mut edges);
    Outline { files, edges }
}

pub(crate) fn is_shell(name: &str) -> bool {
    ["cmd", "powershell", "pwsh", "sh", "bash", "dash"].contains(&program(name).as_str())
}

/// A program that only starts another one.
fn is_wrapper(name: &str) -> bool {
    ["env", "nice", "nohup", "sudo", "time", "timeout", "xargs"].contains(&program(name).as_str())
}

/// The programs that the shells of a task ran to their end, each with how long
/// it took, what it started itself included.
pub(crate) fn programs(tree: &Tree, ctx: &Ctx) -> Vec<(Vec<String>, u64)> {
    let mut shells = Vec::new();
    let mut programs = Vec::new();
    let parents: HashSet<usize> = tree.processes.iter().filter_map(|p| p.parent).collect();
    for (place, process) in tree.processes.iter().enumerate() {
        let by_shell = process.parent.is_none_or(|at| shells[at]);
        // With nothing below it, a wrapper is a program of its own, as
        // `timeout` is on Windows.
        let shell =
            is_shell(&process.name) || (is_wrapper(&process.name) && parents.contains(&place));
        shells.push(shell && by_shell);
        let mut words = arguments(&process.command);
        let ended = process.ended_ms.filter(|_| !process.left_running);
        let (Some(end), Some(first)) = (ended, words.first()) else {
            continue;
        };
        if shell || !by_shell || script::in_words(&words, Dialect::Direct, ctx).is_some() {
            continue;
        }
        words[0] = program(first);
        programs.push((words, end.saturating_sub(process.started_ms)));
    }
    programs
}

/// Whether two keys name one path, though a folder may be written two ways.
fn same_path(a: &str, b: &str) -> bool {
    a.split('/').count() == b.split('/').count()
        && a.split('/')
            .zip(b.split('/'))
            .all(|(a, b)| platform::same_folder_name(a, b))
}

/// The script a process was started to run.
fn runs_script(words: &[String], ctx: &Ctx, files: &[File]) -> Option<usize> {
    let target = script::in_words(words, Dialect::Direct, ctx)?;
    let only = |matches: &dyn Fn(&str) -> bool| {
        let mut found = (0..files.len()).filter(|&i| matches(&files[i].key));
        found.next().filter(|_| found.next().is_none())
    };
    if let Ok(path) = &target.file {
        let wanted = key(&path.display().to_string());
        let exact = files.iter().position(|f| f.key == wanted);
        if let Some(place) = exact.or_else(|| only(&|file| same_path(file, &wanted))) {
            return Some(place);
        }
    }
    // The process may run in another folder than the task.
    let word = key(&target.word);
    let end = format!("/{}", word.trim_start_matches("./"));
    only(&|file| file.ends_with(&end))
}

/// The script that a process was started to run and no text names, such as a
/// batch file that another script writes while the task runs.
fn unnamed(command: &str, words: &[String], ctx: &Ctx, files: &[File]) -> Option<String> {
    let path = match programs::batch_file(command) {
        Some(batch) => ctx.file(&batch[0]),
        None => script::in_words(words, Dialect::Direct, ctx)?.file.ok()?,
    };
    // A program such as `npm` is a batch file too, and no script of the task.
    let name = program(&path.with_extension("").display().to_string());
    let named = files
        .iter()
        .any(|f| f.commands.keys().any(|c| c[0] == name));
    (!named && !ctx.on_path(&path)).then(|| path.display().to_string())
}

/// The script that a process was started to run, as its command line has it.
fn script_word(command: &str, words: &[String], ctx: &Ctx) -> Option<String> {
    match programs::batch_file(command) {
        Some(batch) => batch.into_iter().next(),
        None => Some(script::in_words(words, Dialect::Direct, ctx)?.word),
    }
}

/// The scripts that shells of a task were seen to start, each as named.
pub(crate) fn script_runs(tree: &Tree, ctx: &Ctx) -> Vec<String> {
    tree.processes
        .iter()
        .filter(|process| {
            process.parent.is_some_and(|at| {
                let name = &tree.processes[at].name;
                is_shell(name) || is_wrapper(name)
            })
        })
        .filter_map(|p| script_word(&p.command, &arguments(&p.command), ctx))
        .collect()
}

/// Whether a file can be the one that a call names, where the name holds a
/// variable or is relative to a folder that the text does not tell. Both are
/// keys of paths.
pub(crate) fn can_name(written: &str, file: &str) -> bool {
    let mut parts = file.rsplit('/');
    let extension = |name: &str| name.rsplit('.').next().map(str::to_string);
    for (at, part) in written.rsplit('/').enumerate() {
        let variable = part.contains(['$', '%', '!', '~']);
        if at == 0 && variable {
            return parts.next().and_then(extension) == extension(part);
        }
        // What stands before these could be anything.
        if variable || part == "." || part == ".." {
            return true;
        }
        if !parts
            .next()
            .is_some_and(|found| platform::same_folder_name(found, part))
        {
            return false;
        }
    }
    true
}

/// Fills in the calls whose file the text does not tell: each for which the
/// processes show just one file that it can have named. Where two could be
/// meant, neither is taken.
fn resolve(tree: &Tree, ctx: &Ctx, files: &mut [File]) {
    let mut fitting: Vec<HashMap<String, String>> = vec![HashMap::new(); files.len()];
    for process in &tree.processes {
        let by_shell = process.parent.is_some_and(|at| {
            let name = &tree.processes[at].name;
            is_shell(name) || is_wrapper(name)
        });
        let words = arguments(&process.command);
        if !by_shell || runs_script(&words, ctx, files).is_some() {
            continue;
        }
        let Some(word) = script_word(&process.command, &words, ctx) else {
            continue;
        };
        let file = key(&word);
        let mut can =
            (0..files.len()).filter(|&i| files[i].unresolved && can_name(&files[i].key, &file));
        if let (Some(one), None) = (can.next(), can.next()) {
            fitting[one].insert(file, word);
        }
    }
    for (file, words) in files.iter_mut().zip(fitting) {
        if words.len() == 1 {
            file.found = words.into_values().next();
        }
    }
}

/// The call that was filled in with what a process runs.
fn runs_found(command: &str, words: &[String], ctx: &Ctx, files: &[File]) -> Option<usize> {
    let file = key(&script_word(command, words, ctx)?);
    files
        .iter()
        .position(|f| f.found.as_deref().map(key).as_ref() == Some(&file))
}

/// What the processes of a task show.
struct Observed<'a> {
    /// For each script.
    seen: Vec<Seen>,
    /// The processes that may be a program that a line of a script runs.
    ran: Vec<Ran<'a>>,
    /// The programs run by scripts whose text is not there, each with the
    /// script.
    untold: Vec<(usize, Ran<'a>)>,
}

/// Puts each process with the script it shows to run. A script that only the
/// processes show is added to `files`, and who runs it to `edges`. With `chain`
/// the first of the files is a line of commands, and no caller of its own.
fn observe<'a>(
    tree: &'a Tree,
    task: &Task,
    ctx: &Ctx,
    files: &mut Vec<File>,
    edges: &mut Vec<(usize, usize)>,
    chain: bool,
) -> Observed<'a> {
    let mut seen: Vec<Seen> = files.iter().map(|_| Seen::default()).collect();
    // For each process: whether it is a shell that runs the scripts, and the
    // script that it or a process above it was started to run.
    let mut shells = Vec::new();
    let mut inside: Vec<Option<usize>> = Vec::new();
    let mut ran = Vec::new();
    let mut untold = Vec::new();
    let parents: HashSet<usize> = tree.processes.iter().filter_map(|p| p.parent).collect();
    // For each process: whether it or one above it runs a script that is not
    // among these, whose programs are then no line of these.
    let mut foreign: Vec<bool> = Vec::new();
    for process in &tree.processes {
        // What a wrapper such as `timeout` starts is as good as started by the
        // shell itself.
        let shell = (is_shell(&process.name) || is_wrapper(&process.name))
            && process.parent.is_none_or(|at| shells[at]);
        let above = process.parent.and_then(|at| inside[at]);
        let span = (process.started_ms, process.ended_ms.or(task.finished_ms));
        let words = arguments(&process.command);
        // The first process is the task itself.
        let mut script = process.parent.and_then(|_| {
            runs_script(&words, ctx, files)
                .or_else(|| runs_found(&process.command, &words, ctx, files))
        });
        // The task's own process is one too, when it is no shell: `sh` may
        // become the last program of its script.
        let by_shell = process.parent.map_or(!shell, |at| shells[at]);
        let outside = process.parent.is_some_and(|at| foreign[at]);
        let mut added = false;
        if script.is_none()
            && by_shell
            && !outside
            && process.parent.is_some()
            && let Some(caller) = above.or((!chain).then_some(0))
            && let Some(path) = unnamed(process.command.as_str(), &words, ctx, files)
        {
            let name = key(&path);
            let place = files.iter().position(|f| f.key == name).unwrap_or_else(|| {
                files.push(File {
                    key: name,
                    path,
                    seen_only: true,
                    ..File::default()
                });
                seen.push(Seen::default());
                files.len() - 1
            });
            if place != caller && !edges.contains(&(caller, place)) {
                edges.push((caller, place));
            }
            script = Some(place);
            added = true;
        }
        // A program of a script that has no text to find its line in.
        let unread = process
            .parent
            .filter(|&at| shells[at])
            .and(above)
            .filter(|&at| files[at].text.is_none());
        if script.is_none()
            && !(shell && parents.contains(&shells.len()))
            && let Some(at) = unread
        {
            let program = Ran {
                name: &process.name,
                command: &process.command,
                span,
                under: above,
                stray: false,
                script: None,
            };
            untold.push((at, program));
        }
        foreign.push(
            outside
                || (shell
                    && process.parent.is_some()
                    && script.is_none()
                    && (script::in_words(&words, Dialect::Direct, ctx).is_some()
                        || programs::batch_file(&process.command).is_some())),
        );
        // The line that runs a script may not say which one, and is then filled
        // in like a line that runs a program.
        if by_shell && !outside && unread.is_none() {
            ran.push(Ran {
                name: &process.name,
                command: &process.command,
                span,
                under: above,
                // A program of its own, which may get a box though no line
                // is it. Shells are not: what they run is shown.
                stray: process.parent.is_some()
                    && script.is_none()
                    && !is_shell(&process.name)
                    && !(is_wrapper(&process.name) && parents.contains(&shells.len()))
                    && script_word(&process.command, &words, ctx).is_none(),
                script: script
                    .filter(|_| !added)
                    .and_then(|_| script_word(&process.command, &words, ctx))
                    .map(|word| file_name_key(&word)),
            });
        }
        if let Some(script) = script {
            // `cmd /c powershell -File x.ps1` is one run of x.ps1, not two.
            if above != Some(script) {
                seen[script].direct.push(span);
            }
        } else if let Some(first) = words.first()
            && process.parent.is_some_and(|at| shells[at])
        {
            let mut words = words.clone();
            words[0] = program(first);
            let found: Vec<usize> = (0..files.len())
                .filter(|&i| files[i].commands.contains_key(&words))
                .collect();
            let script = match found[..] {
                [one] => Some(one),
                _ => above.filter(|at| found.contains(at)),
            };
            if let Some(script) = script {
                seen[script].programs.push((span, words));
            }
        }
        shells.push(shell);
        inside.push(script.or(above));
    }
    Observed { seen, ran, untold }
}

/// The time covered by some spans, with what they share counted once.
pub(crate) fn covered(mut spans: Vec<Span>, now: u64) -> u64 {
    spans.sort_unstable_by_key(|s| s.0);
    let (mut total, mut until) = (0, 0);
    for (start, end) in spans {
        let end = end.unwrap_or(now);
        total += end.saturating_sub(start.max(until));
        until = until.max(end);
    }
    total
}

/// From the first of some spans to the last.
fn from_first_to_last(spans: &[Span], now: u64) -> u64 {
    let first = spans.iter().map(|s| s.0).min().unwrap_or(0);
    let last = spans.iter().map(|s| s.1.unwrap_or(now)).max().unwrap_or(0);
    last.saturating_sub(first)
}

/// The graph of a task's script, from the processes seen so far.
pub(crate) fn build(script: &Script, tree: Option<&Tree>, task: &Task, now: u64) -> Graph {
    build_chain(script, &[], tree, task, now)
}

/// `build`, where `script` stands for a line of commands, one to each of its
/// lines, and `steps` are those commands. With no steps it is a script.
pub(crate) fn build_chain(
    script: &Script,
    steps: &[chain::Step],
    tree: Option<&Tree>,
    task: &Task,
    now: u64,
) -> Graph {
    let ctx = script::context(&task.spec);
    let (mut files, mut nodes, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    collect(script, &ctx, &mut files, &mut nodes, &mut edges);
    let Observed {
        mut seen,
        mut ran,
        untold,
    } = match tree {
        Some(tree) => {
            resolve(tree, &ctx, &mut files);
            observe(tree, task, &ctx, &mut files, &mut edges, !steps.is_empty())
        }
        None => Observed {
            seen: files.iter().map(|_| Seen::default()).collect(),
            ran: Vec::new(),
            untold: Vec::new(),
        },
    };
    for (node, file) in nodes.iter_mut().zip(&files) {
        node.found = file.found.clone();
    }
    for file in &files[nodes.len()..] {
        nodes.push(Node {
            seen_only: file.seen_only,
            ..node(&file.path)
        });
    }

    let count = nodes.len();
    let callers: Vec<Vec<usize>> = (0..count)
        .map(|child| edges.iter().filter(|e| e.1 == child).map(|e| e.0).collect())
        .collect();
    // A caller runs as long as what it calls does. With several callers, which
    // one it was cannot be told. Calls are found after their callers, so going
    // backwards carries what was seen all the way up.
    for child in (1..count).rev() {
        if let [caller] = callers[child][..] {
            let spans: Vec<Span> = seen[child].spans().collect();
            seen[caller].called.extend(spans);
        }
    }

    // Whether it would be noticed if it ran.
    let mut noticeable: Vec<bool> = (0..count)
        .map(|i| {
            files[i].spawned
                || files[i].commands.keys().any(|command| {
                    files
                        .iter()
                        .filter(|f| f.commands.contains_key(command))
                        .count()
                        == 1
                })
        })
        .collect();
    for child in (1..count).rev() {
        if noticeable[child]
            && let [caller] = callers[child][..]
        {
            noticeable[caller] = true;
        }
    }

    let running = task.state == State::Running;
    // Whether the record may be missing what would show a script.
    let gaps = tree.is_none_or(|t| t.unread > 0 || t.limit_reached);
    for i in 0..count {
        let spans: Vec<Span> = seen[i].spans().collect();
        let here = &seen[i];
        let node = &mut nodes[i];
        if !here.direct.is_empty() {
            node.runs = here.direct.len() as u32;
            node.ran_ms = Some(covered(here.direct.clone(), now));
        } else if !spans.is_empty() {
            node.guessed = true;
            let mut times: HashMap<&[String], u32> = HashMap::new();
            for (_, words) in &here.programs {
                *times.entry(words).or_insert(0) += 1;
            }
            node.runs = times
                .iter()
                .map(|(words, n)| n.div_ceil(files[i].commands[*words]))
                .max()
                .unwrap_or(0);
            node.ran_ms = Some(if node.runs > 1 {
                covered(spans.clone(), now)
            } else {
                from_first_to_last(&spans, now)
            });
        }

        node.state = if task.state == State::Queued {
            Progress::NotStarted
        } else if !spans.is_empty() {
            let live = spans.iter().any(|s| s.1.is_none());
            // Between two of its programs a script shows no process. It is
            // taken to run until it has run all of them, or another script
            // runs one.
            let last = spans.iter().filter_map(|s| s.1).max().unwrap_or(0);
            let between = node.guessed
                && !here.programs.is_empty()
                && files[i]
                    .commands
                    .keys()
                    .any(|c| !here.programs.iter().any(|(_, words)| words == c))
                && !seen
                    .iter()
                    .enumerate()
                    .filter(|&(other, _)| other != i)
                    .flat_map(|(_, s)| s.direct.iter().chain(s.programs.iter().map(|p| &p.0)))
                    .any(|s| s.0 >= last);
            if running && (live || between) {
                Progress::Running
            } else {
                Progress::Done
            }
        } else if task.started_ms.is_none() {
            Progress::Skipped
        } else if !noticeable[i] || tree.is_none() {
            Progress::Unknown
        } else if running {
            // Gone past, if a script that its caller names later has run.
            let passed = callers[i].iter().any(|&caller| {
                edges
                    .iter()
                    .filter(|e| e.0 == caller)
                    .skip_while(|e| e.1 != i)
                    .skip(1)
                    .any(|e| seen[e.1].spans().next().is_some())
            });
            if passed {
                Progress::Unknown
            } else {
                Progress::NotStarted
            }
        } else if gaps {
            Progress::Unknown
        } else {
            Progress::Skipped
        };
    }
    // The caller of a running script is running too.
    for child in (1..count).rev() {
        if nodes[child].state == Progress::Running
            && let [caller] = callers[child][..]
        {
            nodes[caller].state = Progress::Running;
        }
    }

    // The task's own script is what the task is.
    if let Some(root) = nodes.first_mut() {
        root.state = match task.state {
            State::Queued => Progress::NotStarted,
            State::Running => Progress::Running,
            _ if task.started_ms.is_some() => Progress::Done,
            _ => Progress::Skipped,
        };
        root.runs = u32::from(task.started_ms.is_some());
        root.ran_ms = task
            .started_ms
            .map(|start| task.finished_ms.unwrap_or(now).saturating_sub(start));
        root.guessed = false;
    }
    let sources: Vec<Source> = files
        .iter()
        .zip(&nodes)
        .map(|(file, node)| Source {
            path: &file.path,
            // The commands of a chain get their boxes apart from these.
            text: file
                .text
                .as_deref()
                .filter(|_| steps.is_empty() || Some(&file.key) != files.first().map(|f| &f.key)),
            state: node.state,
        })
        .collect();
    let progressed = Progressed {
        queued: task.state == State::Queued,
        running,
        started: task.started_ms.is_some(),
        gaps,
        now,
    };
    let mut commands = chain::boxes(
        steps,
        &mut nodes,
        &sources,
        &ctx,
        &mut ran,
        &progressed,
        task.state == State::Succeeded,
    );
    commands.extend(programs::boxes(
        &sources,
        &ctx,
        &ran,
        &untold,
        &progressed,
        &task.program_estimates,
    ));
    for node in &mut nodes {
        let found = task.script_estimates.iter().find(|e| e.path == node.path);
        if let Some(estimate) = found {
            node.expected_ms = Some(estimate.ms).filter(|&ms| estimate.complete || ms > 0);
            node.expected_at_least = !estimate.complete;
        }
    }
    Graph {
        nodes,
        edges,
        programs: commands,
        chain: !steps.is_empty(),
        note: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProgramEstimate, ScriptEstimate, Spec};
    use crate::processes::Entry;

    fn script(path: &str, text: &str, calls: Vec<Script>) -> Script {
        Script {
            path: path.into(),
            text: Some(text.into()),
            note: None,
            as_now: false,
            calls,
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    pub(super) fn task(state: State) -> Task {
        let mut task = Task::new(
            1,
            Spec {
                command: vec!["cmd".into(), "/c".into(), "job.cmd".into()],
                cwd: "w".into(),
                ..Spec::default()
            },
        );
        task.state = state;
        if state != State::Queued {
            task.started_ms = Some(0);
        }
        if state.is_finished() {
            task.finished_ms = Some(100);
        }
        task
    }

    /// A batch file that calls two more, the second of which starts a script of
    /// its own, and a fourth that only echoes.
    pub(super) fn job() -> Script {
        let tool = script("w/tool.ps1", "cargo doc", Vec::new());
        script(
            "w/job.cmd",
            "@echo off\ncall build.cmd\ncall test.cmd\ncall quiet.cmd",
            vec![
                script("w/build.cmd", "cargo build\ncargo clippy", Vec::new()),
                script(
                    "w/test.cmd",
                    "cargo test\npowershell -File tool.ps1",
                    vec![tool],
                ),
                script("w/quiet.cmd", "echo hello", Vec::new()),
            ],
        )
    }

    /// Each process as parent, command, start and end. The first is the task.
    fn tree(processes: &[(Option<usize>, &str, u64, Option<u64>)]) -> Tree {
        let processes = processes
            .iter()
            .map(|&(parent, command, started_ms, ended_ms)| Entry {
                pid: 1,
                parent,
                name: program(command.split(' ').next().unwrap()),
                command: command.into(),
                started_ms,
                ended_ms,
                left_running: false,
            })
            .collect();
        Tree {
            processes,
            ..Tree::default()
        }
    }

    #[test]
    fn a_call_can_name_a_file_that_ends_as_it_is_written() {
        for (written, file, can) in [
            ("scripts/build.ps1", "scripts/build.ps1", true),
            ("scripts/build.ps1", "c:/a/scripts/build.ps1", true),
            ("scripts/build.ps1", "build.ps1", false),
            ("scripts/build.ps1", "c:/a/other/build.ps1", false),
            ("build.ps1", "test.ps1", false),
            ("%root%/build.ps1", "c:/a/build.ps1", true),
            ("$dir/sub/build.ps1", "c:/a/build.ps1", false),
            ("../build.ps1", "c:/a/build.ps1", true),
            ("./build.ps1", "c:/a/build.ps1", true),
            ("%name%.ps1", "c:/a/build.ps1", true),
            ("%name%.ps1", "c:/a/build.cmd", false),
        ] {
            assert_eq!(can_name(written, file), can, "{written} {file}");
        }
    }

    #[test]
    fn only_the_scripts_that_shells_start_are_runs() {
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(9)),
            (Some(0), "cmd /c a.cmd", 1, Some(2)),
            (Some(0), "ninja", 2, Some(3)),
            (Some(2), "cmd /c b.cmd", 2, Some(3)),
            (Some(0), "timeout 9 sh c.sh", 3, Some(4)),
            (Some(4), "sh c.sh", 3, Some(4)),
        ]);
        let ctx = script::context(&task(State::Succeeded).spec);
        assert_eq!(script_runs(&tree, &ctx), ["a.cmd", "c.sh", "c.sh"]);
    }

    pub(super) fn shown(graph: &Graph) -> Vec<String> {
        graph
            .nodes
            .iter()
            .map(|n| {
                let path = n.path.replace('\\', "/");
                let name = file_name(&path);
                let ran = n.ran_ms.map_or(String::new(), |ms| format!(" {ms}"));
                format!("{name} {:?} {}{ran}", n.state, n.runs)
            })
            .collect()
    }

    #[test]
    fn a_name_with_a_variable_or_an_unknown_folder_can_be_several_files() {
        for (written, file, can) in [
            ("scripts/build.ps1", "w/sub/scripts/build.ps1", true),
            ("scripts/build.ps1", "w/scripts/test.ps1", false),
            ("scripts/build.ps1", "w/other/build.ps1", false),
            ("scripts/build.ps1", "build.ps1", false),
            ("./build.ps1", "w/build.ps1", true),
            ("../x/build.ps1", "w/x/build.ps1", true),
            ("$dir/build.ps1", "w/build.ps1", true),
            ("%dir%/build.ps1", "w/build.ps1", true),
            ("w/$name.ps1", "w/build.ps1", true),
            ("w/$name.ps1", "w/build.cmd", false),
            ("!name!.cmd", "w/build.cmd", true),
            ("~/build.sh", "home/me/build.sh", true),
        ] {
            assert_eq!(can_name(written, file), can, "{written} {file}");
        }
    }

    fn unresolved(path: &str) -> File {
        File {
            key: key(path),
            path: path.into(),
            unresolved: true,
            ..File::default()
        }
    }

    /// What is filled in for each of these calls, with these processes below a
    /// shell.
    fn filled(calls: &[&str], processes: &[&str]) -> Vec<Option<String>> {
        let mut files: Vec<File> = calls.iter().map(|path| unresolved(path)).collect();
        let mut list = vec![(None, "cmd /c job.cmd", 0, None)];
        list.extend(processes.iter().map(|&p| (Some(0), p, 1, None)));
        let ctx = script::context(&task(State::Running).spec);
        resolve(&tree(&list), &ctx, &mut files);
        files.into_iter().map(|f| f.found).collect()
    }

    #[test]
    fn a_call_is_filled_in_only_when_one_file_can_be_meant() {
        let run = "powershell -File sub/a.ps1";
        let found = Some("sub/a.ps1".to_string());
        assert_eq!(filled(&["$x/a.ps1"], &[run]), std::slice::from_ref(&found));
        // Run twice, it is still one file.
        assert_eq!(
            filled(&["$x/a.ps1"], &[run, run]),
            std::slice::from_ref(&found)
        );
        // Two calls that could be it, or two files that it could be.
        assert_eq!(filled(&["$x/a.ps1", "$y/a.ps1"], &[run]), [None, None]);
        let other = "powershell -File other/a.ps1";
        assert_eq!(filled(&["$x/a.ps1"], &[run, other]), [None]);
        // A process that runs no script fills in nothing.
        assert_eq!(filled(&["$x/a.ps1"], &["cargo build"]), [None]);
        // A batch file is known by what `cmd` was started to run.
        assert_eq!(
            filled(&["$x/b.cmd"], &["cmd /c sub\\b.cmd"]),
            [Some("sub\\b.cmd".to_string())]
        );
    }

    #[test]
    fn a_wrapper_fills_in_a_call_and_only_an_unknown_one() {
        let ctx = script::context(&task(State::Running).spec);
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, None),
            (Some(0), "timeout 5", 1, None),
            (Some(1), "powershell -File sub/a.ps1", 2, None),
        ]);
        let mut files = vec![unresolved("$x/a.ps1")];
        resolve(&tree, &ctx, &mut files);
        assert_eq!(files[0].found.as_deref(), Some("sub/a.ps1"));
        // A file that the text does name is never taken for another.
        files[0].unresolved = false;
        files[0].found = None;
        resolve(&tree, &ctx, &mut files);
        assert_eq!(files[0].found, None);
    }

    #[test]
    fn only_a_program_of_its_own_may_get_a_box_without_a_line() {
        let tree = tree(&[
            (None, "cargo test", 0, None),
            (Some(0), "cmd /c build", 1, None),
        ]);
        let ctx = script::context(&task(State::Running).spec);
        let strays = |tree: &Tree| {
            let mut files = vec![File::default()];
            let observed = observe(
                tree,
                &task(State::Running),
                &ctx,
                &mut files,
                &mut Vec::new(),
                false,
            );
            let ran = observed.ran.iter();
            ran.map(|p| (p.command.to_string(), p.stray))
                .collect::<Vec<_>>()
        };
        // Neither the task's own process nor a shell below it.
        assert!(strays(&tree).iter().all(|(_, stray)| !stray));
        let below = self::tree(&[
            (None, "cmd /c job.cmd", 0, None),
            (Some(0), "make all", 1, None),
            (Some(0), "cmd", 1, None),
            (Some(0), "timeout 5", 1, None),
            (Some(0), "env", 1, None),
            (Some(4), "make", 2, None),
            (Some(0), "powershell -File x.ps1", 3, None),
        ]);
        let stray: Vec<String> = strays(&below)
            .into_iter()
            .filter_map(|(command, stray)| stray.then_some(command))
            .collect();
        // `timeout` with nothing below it is a program, `env` with something
        // below is only its wrapper.
        assert_eq!(stray, ["make all", "timeout 5", "make"]);
    }

    #[test]
    fn a_path_is_compared_by_its_last_part() {
        assert_eq!(file_name_key("w\\sub/a.ps1"), "a.ps1");
        assert_eq!(file_name_key("a.ps1"), "a.ps1");
    }

    #[test]
    fn a_script_found_once_the_task_ended_is_marked_as_from_the_processes() {
        let mut found = script("w/sub/a.ps1", "zq", Vec::new());
        found.note = Some(script::FOUND.into());
        let other = script("w/b.ps1", "zr", Vec::new());
        let job = script("w/job.ps1", "", vec![found, other]);
        let graph = build(&job, None, &task(State::Succeeded), 500);
        let marked: Vec<Option<&str>> = graph.nodes.iter().map(|n| n.found.as_deref()).collect();
        assert_eq!(marked, [None, Some("w/sub/a.ps1"), None]);
    }

    #[test]
    fn only_what_a_shell_started_fills_in_a_call() {
        let mut files = vec![unresolved("$x/$name.ps1")];
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, None),
            (Some(0), "make", 1, None),
            (Some(1), "powershell -File a.ps1", 2, None),
        ]);
        let ctx = script::context(&task(State::Running).spec);
        resolve(&tree, &ctx, &mut files);
        assert_eq!(files[0].found, None);
    }

    #[test]
    fn a_call_after_a_change_of_folder_is_filled_in_while_the_task_runs() {
        let folder = Folder::new(
            "moved",
            &[("job.ps1", "Set-Location sub\npowershell -File deep.ps1\n")],
        );
        let mut task = task(State::Running);
        task.spec.command = ["powershell", "-File", "job.ps1"]
            .map(String::from)
            .to_vec();
        task.spec.cwd = folder.0.display().to_string();
        let script = script::read(&task.spec, false).unwrap();
        let root = (None, "powershell -File job.ps1", 0, None);
        let child = (Some(0), "powershell -File deep.ps1", 10, None);

        let graph = build(&script, Some(&tree(&[root])), &task, 500);
        assert_eq!(graph.nodes[1].found, None);
        assert_eq!(graph.nodes[1].state, Progress::NotStarted);

        let graph = build(&script, Some(&tree(&[root, child])), &task, 500);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.nodes[1].found.as_deref(), Some("deep.ps1"));
        assert_eq!(graph.nodes[1].path, "deep.ps1");
        assert_eq!(graph.nodes[1].state, Progress::Running);
    }

    #[test]
    fn a_line_that_does_not_name_its_script_is_done_once_the_script_ran() {
        let job = script(
            "w/job.ps1",
            "powershell -File $env:NEXT\npowershell -File other.ps1",
            vec![script("w/other.ps1", "zq", Vec::new())],
        );
        let ran = tree(&[
            (None, "powershell -File job.ps1", 0, Some(100)),
            (Some(0), "powershell -File other.ps1", 1, Some(2)),
        ]);
        let graph = build(&job, Some(&ran), &task(State::Succeeded), 500);
        // The line that names it is its arrow, and no box of the other line.
        assert_eq!(graph.programs[0].state, Progress::Skipped);
        let ran = tree(&[
            (None, "powershell -File job.ps1", 0, Some(100)),
            (Some(0), "powershell -File next.ps1", 1, Some(2)),
        ]);
        let graph = build(&job, Some(&ran), &task(State::Succeeded), 500);
        assert_eq!(graph.programs[0].state, Progress::Done);
    }

    #[test]
    fn follows_a_running_task_by_the_programs_it_runs() {
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, None),
            (Some(0), "cargo  build", 10, Some(30)),
            // What a program starts itself says nothing about the scripts.
            (Some(1), "cargo test", 11, Some(12)),
        ]);
        let graph = build(&job(), Some(&tree), &task(State::Running), 40);
        assert_eq!(
            shown(&graph),
            [
                "job.cmd Running 1 40",
                // Its second program has not been seen yet.
                "build.cmd Running 1 20",
                "test.cmd NotStarted 0",
                "tool.ps1 NotStarted 0",
                "quiet.cmd Unknown 0",
            ]
        );
        assert_eq!(graph.edges, [(0, 1), (2, 3), (0, 2), (0, 4)]);
    }

    #[test]
    fn a_finished_task_has_done_and_skipped_scripts() {
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cargo test", 10, Some(30)),
            (Some(0), "powershell -File tool.ps1", 30, Some(70)),
            (Some(2), "\"C:\\x\\cargo.exe\" doc", 40, Some(60)),
        ]);
        let graph = build(&job(), Some(&tree), &task(State::Failed), 500);
        assert_eq!(
            shown(&graph),
            [
                "job.cmd Done 1 100",
                "build.cmd Skipped 0",
                "test.cmd Done 1 60",
                "tool.ps1 Done 1 40",
                "quiet.cmd Unknown 0",
            ]
        );
        assert!(graph.nodes[2].guessed && !graph.nodes[3].guessed);
    }

    #[test]
    fn nothing_is_said_to_be_skipped_when_processes_were_missed() {
        let mut missed = tree(&[(None, "cmd /c job.cmd", 0, Some(100))]);
        missed.unread = 1;
        let graph = build(&job(), Some(&missed), &task(State::Succeeded), 500);
        assert_eq!(graph.nodes[1].state, Progress::Unknown);
        let graph = build(&job(), None, &task(State::Queued), 500);
        assert!(graph.nodes.iter().all(|n| n.state == Progress::NotStarted));
    }

    #[test]
    fn counts_runs_and_shares_no_command_between_scripts() {
        let both = script(
            "w/job.cmd",
            "call a.cmd\ncall b.cmd",
            vec![
                script("w/a.cmd", "ninja\nmake", Vec::new()),
                script("w/b.cmd", "ninja", Vec::new()),
            ],
        );
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "make", 10, Some(20)),
            (Some(0), "ninja", 20, Some(30)),
            (Some(0), "make", 50, Some(60)),
        ]);
        let graph = build(&both, Some(&tree), &task(State::Succeeded), 500);
        assert_eq!(
            shown(&graph),
            ["job.cmd Done 1 100", "a.cmd Done 2 20", "b.cmd Unknown 0"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_short_folder_name_is_the_same_folder() {
        assert!(same_path(
            "c:/users/runner~1/a.cmd",
            "c:/users/runneradmin/a.cmd"
        ));
        assert!(same_path(
            "c:/users/runneradmin/a.cmd",
            "c:/users/runner~1/a.cmd"
        ));
        assert!(!same_path(
            "c:/users/runner~1/a.cmd",
            "c:/users/other/a.cmd"
        ));
        assert!(!same_path("c:/x/a.cmd", "c:/y/a.cmd"));
        let folder = Folder::new("short", &[("job.cmd", "cmd /c a.cmd"), ("a.cmd", "")]);
        let long = folder.0.join("a.cmd").display().to_string();
        let mut short = folder.0.clone();
        short.set_file_name("rtq-gr~1");
        let mut task = task(State::Succeeded);
        task.spec.cwd = folder.0.display().to_string();
        let script = script::read(&task.spec, false).unwrap();
        task.spec.cwd = short.display().to_string();
        // The scripts were named by the long form, the process by the short one.
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (
                Some(0),
                &format!(
                    "cmd /c \"{}\"",
                    long.replace(folder.0.file_name().unwrap().to_str().unwrap(), "rtq-gr~1")
                ),
                10,
                Some(20),
            ),
        ]);
        let graph = build(&script, Some(&tree), &task, 500);
        assert_eq!(graph.nodes[1].state, Progress::Done);
        assert!(!graph.nodes[1].guessed);
    }

    /// The script of issue 199: it writes a batch file and runs it.
    const RELTEST: &str = concat!(
        "$plan = Join-Path $PWD 'build\\reltest-plan.cmd'\n",
        "@\"\ncmake -S . -B build\n\"@ | Set-Content -LiteralPath $plan\n",
        "$p = Start-Process cmd.exe -ArgumentList '/d', '/c', \"`\"$plan`\"\" -NoNewWindow -PassThru\n",
        "& taskkill.exe /T /F /PID $p.Id | Out-Null",
    );

    /// Each box of a program as its script, what it says, and its state.
    fn boxes(graph: &Graph) -> Vec<String> {
        graph
            .programs
            .iter()
            .map(|p| {
                let path = graph.nodes[p.script].path.replace('\\', "/");
                let script = file_name(&path);
                let only = if p.seen_only { " seen" } else { "" };
                format!("{script}: {} {:?}{only}", p.written, p.state)
            })
            .collect()
    }

    #[test]
    fn shows_what_a_written_batch_file_runs_from_the_processes() {
        let text = script("w/reltest.ps1", RELTEST, Vec::new());
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, None),
            (Some(0), "powershell -File reltest.ps1", 1, None),
            (Some(1), "cmd /d /c \"build/reltest-plan.cmd\"", 2, None),
            (Some(2), "conhost.exe 0x4", 2, None),
            (Some(2), "\"C:\\x\\cmake.exe\" -S . -B build", 3, Some(17)),
            (Some(2), "powershell -File build-tests.ps1", 17, None),
            (Some(5), "ctest -N", 18, Some(19)),
            (Some(5), "cmd /d /c build/rtq-plan.cmd", 20, None),
            (Some(7), "cmake --build build", 21, None),
        ]);
        let root = script("w/job.cmd", "powershell -File reltest.ps1", vec![text]);
        let graph = build(&root, Some(&tree), &task(State::Running), 30);
        assert_eq!(
            shown(&graph),
            [
                "job.cmd Running 1 30",
                "reltest.ps1 Running 1 29",
                "reltest-plan.cmd Running 1 28",
                "build-tests.ps1 Running 1 13",
                "rtq-plan.cmd Running 1 10",
            ]
        );
        assert_eq!(graph.edges, [(0, 1), (1, 2), (2, 3), (3, 4)]);
        let only: Vec<bool> = graph.nodes.iter().map(|n| n.seen_only).collect();
        assert_eq!(only, [false, false, true, true, true]);
        assert_eq!(
            boxes(&graph),
            [
                // The line of the script, with no quotes left over.
                "reltest.ps1: cmd.exe /d /c $plan Running",
                "reltest.ps1: taskkill.exe /T /F /PID $p.Id NotStarted",
                "reltest-plan.cmd: cmake -S . -B build Done seen",
                "build-tests.ps1: ctest -N Done seen",
                "rtq-plan.cmd: cmake --build build Running seen",
            ]
        );
    }

    /// `npm` is a batch file, and a line that runs it is a program's.
    #[test]
    fn a_program_that_is_a_batch_file_is_no_script() {
        let root = script("w/job.ps1", "npm install", Vec::new());
        let tree = tree(&[
            (None, "powershell -File job.ps1", 0, Some(100)),
            (Some(0), "cmd /c C:/node/npm.cmd install", 1, Some(9)),
            (Some(1), "node npm-cli.js install", 2, Some(8)),
        ]);
        let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(boxes(&graph), ["job.ps1: npm install Done"]);
    }

    #[test]
    fn a_written_batch_file_run_twice_or_by_itself_is_one_script() {
        let root = script("w/job.cmd", "cmd /c %PLAN%", Vec::new());
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), r#"cmd /c "my plans/plan.cmd""#, 10, Some(20)),
            (Some(0), r#"cmd /c "my plans/plan.cmd""#, 30, Some(40)),
            (Some(2), r#"cmd /c "my plans/plan.cmd""#, 31, Some(39)),
        ]);
        let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);
        assert_eq!(shown(&graph), ["job.cmd Done 1 100", "plan.cmd Done 2 20"]);
        assert_eq!(graph.edges, [(0, 1)]);
    }

    #[test]
    fn a_shell_with_something_below_it_is_no_program_of_a_written_batch_file() {
        let root = script("w/job.cmd", "cmd /c %PLAN%", Vec::new());
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cmd /c plan.cmd", 1, Some(90)),
            // A shell that shows its work below it, and one that does not.
            (Some(1), "cmd /c ver&dir", 2, Some(3)),
            (Some(2), "findstr x", 2, Some(3)),
            (Some(1), "cmd /c echo", 4, Some(5)),
            // A program counts whether or not it starts others.
            (Some(1), "cargo build", 6, Some(7)),
            (Some(5), "rustc main.rs", 6, Some(7)),
        ]);
        let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);
        assert_eq!(
            boxes(&graph)[1..],
            [
                "plan.cmd: findstr x Done seen",
                "plan.cmd: cmd /c echo Done seen",
                "plan.cmd: cargo build Done seen",
            ]
        );
    }

    #[test]
    fn counts_the_runs_of_each_program_of_each_written_batch_file() {
        let root = script("w/job.cmd", "cmd /c %PLAN%", Vec::new());
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cmd /c a.cmd", 1, Some(40)),
            (Some(1), "make x", 2, Some(3)),
            (Some(1), "make y", 4, Some(5)),
            (Some(1), "make x", 6, Some(8)),
            (Some(0), "cmd /c b.cmd", 41, Some(90)),
            (Some(5), "make x", 42, Some(50)),
        ]);
        let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);
        let found: Vec<_> = graph
            .programs
            .iter()
            .filter(|p| p.seen_only)
            .map(|p| {
                (
                    p.script,
                    p.written.as_str(),
                    p.runs,
                    p.ran_ms,
                    p.seen.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                (1, "make x", 2, Some(3), Some("make x")),
                (1, "make y", 1, Some(1), Some("make y")),
                (2, "make x", 1, Some(8), Some("make x")),
            ]
        );
    }

    #[test]
    fn a_program_whose_command_line_was_not_read_goes_by_its_name() {
        let root = script("w/job.cmd", "cmd /c %PLAN%", Vec::new());
        let mut tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cmd /c plan.cmd", 1, Some(40)),
            (Some(1), "make", 2, Some(3)),
        ]);
        tree.processes[2].command.clear();
        let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);
        let program = graph.programs.iter().find(|p| p.seen_only).unwrap();
        assert_eq!((program.written.as_str(), &program.seen), ("make", &None));
    }

    #[test]
    fn a_batch_file_found_on_the_path_is_no_script_of_the_task() {
        let root = script("w/job.cmd", "cmd /c %PLAN%", Vec::new());
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cmd /c tools/lint.cmd", 1, Some(2)),
            (Some(0), "cmd /c build/plan.cmd", 3, Some(4)),
        ]);
        let mut task = task(State::Succeeded);
        task.spec.env = Some([("PATH".to_string(), "w/tools".to_string())].into());
        let graph = build(&root, Some(&tree), &task, 500);
        assert_eq!(shown(&graph), ["job.cmd Done 1 100", "plan.cmd Done 1 1"]);
    }

    #[test]
    fn splits_a_command_line() {
        assert_eq!(
            arguments(r#""C:\a b\x.exe"  -m "say \"hi\"" """#),
            [r"C:\a b\x.exe", "-m", r#"say "hi""#, ""]
        );
        assert_eq!(
            arguments(r#""C:\a b\\" a\\"b c" \\host\share\"#),
            [r"C:\a b\", r"a\b c", r"\\host\share\"]
        );
    }

    /// Scripts on disk, read as the task would read them.
    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(name: &str, files: &[(&str, &str)]) -> Folder {
            let folder =
                std::env::temp_dir().join(format!("rtq-graph-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            for (file, text) in files {
                let file = folder.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            Folder(folder)
        }

        /// The graph of the script a command runs, after a task that started
        /// these processes below its own.
        fn graph(&self, command: &[&str], processes: &[&str]) -> Graph {
            let mut task = task(State::Succeeded);
            task.spec.command = command.iter().map(|w| w.to_string()).collect();
            task.spec.cwd = self.0.display().to_string();
            let script = script::read(&task.spec, false).unwrap();
            let first = command.join(" ");
            let mut list = vec![(None, first.as_str(), 0, Some(100))];
            list.extend(processes.iter().map(|&p| (Some(0), p, 10, Some(20))));
            build(&script, Some(&tree(&list)), &task, 500)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// One way for a script to call another.
    struct Way {
        line: &'static str,
        file: &'static str,
        /// The command line of the process it starts, if it starts one.
        process: Option<&'static str>,
    }

    const fn own(line: &'static str, file: &'static str, process: &'static str) -> Way {
        Way {
            line,
            file,
            process: Some(process),
        }
    }

    const fn same(line: &'static str, file: &'static str) -> Way {
        Way {
            line,
            file,
            process: None,
        }
    }

    /// Each way gets a script of its own: it must become a box with a line from
    /// the caller, be seen through its process if it has one, and be said to be
    /// skipped only if running it would have been noticed.
    fn check(name: &str, caller: &str, command: &[&str], ways: &[Way]) {
        for (i, way) in ways.iter().enumerate() {
            let text = format!("{}\n", way.line);
            let folder = Folder::new(
                &format!("{name}{i}"),
                &[(caller, text.as_str()), (way.file, "")],
            );
            let graph = folder.graph(command, &[]);
            let line = way.line;
            assert_eq!(graph.edges, [(0, 1)], "{line}");
            assert!(
                key(&graph.nodes[1].path).ends_with(&key(way.file)),
                "{line}"
            );
            let expected = if way.process.is_some() {
                Progress::Skipped
            } else {
                Progress::Unknown
            };
            assert_eq!(graph.nodes[1].state, expected, "{line}");
            if let Some(process) = way.process {
                let graph = folder.graph(command, &[process]);
                let node = &graph.nodes[1];
                assert_eq!((node.state, node.runs), (Progress::Done, 1), "{line}");
                assert!(!node.guessed, "{line}");
            }
        }
    }

    #[test]
    fn every_way_a_batch_file_calls_a_script() {
        check(
            "cmd",
            "job.cmd",
            &["cmd", "/c", "job.cmd"],
            &[
                same("call a.cmd", "a.cmd"),
                same("call a.bat", "a.bat"),
                same("a.cmd", "a.cmd"),
                same("@call \"%~dp0a.cmd\" x", "a.cmd"),
                same("if exist x.txt call a.cmd", "a.cmd"),
                same("if \"%X%\"==\"1\" (echo) else call a.cmd", "a.cmd"),
                same("echo x && call a.cmd", "a.cmd"),
                same("call ^\n a.cmd", "a.cmd"),
                same("call sub\\a.cmd", "sub/a.cmd"),
                same("call a", "a.cmd"),
                same("a", "a.bat"),
                same("if exist x a.cmd", "a.cmd"),
                own("if exist x python a.py", "a.py", "python  a.py"),
                own("if errorlevel 1 sh a.sh", "a.sh", "sh  a.sh"),
                own("%ComSpec% /c a.cmd", "a.cmd", "cmd.exe  /c a.cmd"),
                own("\"%ComSpec%\" /c a.cmd", "a.cmd", "cmd.exe  /c a.cmd"),
                own("start \"build\" /b cmd /c a.cmd", "a.cmd", "cmd  /c a.cmd"),
                own("start \"\" /wait a.cmd", "a.cmd", "cmd.exe  /c a.cmd"),
                own("start a.py", "a.py", "python a.py"),
                own("cmd /c a.cmd", "a.cmd", "cmd  /c a.cmd"),
                own("cmd /d /c \"a.cmd x\"", "a.cmd", "cmd /d /c \"a.cmd x\""),
                own("powershell -File a.ps1", "a.ps1", "powershell  -File a.ps1"),
                own(
                    "pwsh -NoProfile -ExecutionPolicy Bypass a.ps1",
                    "a.ps1",
                    "pwsh -NoProfile -ExecutionPolicy Bypass a.ps1",
                ),
                own("sh a.sh", "a.sh", "sh  a.sh"),
                own("bash -e a.sh", "a.sh", "bash -e a.sh"),
                own("python a.py", "a.py", "python  a.py"),
                own("py -3 a.py", "a.py", "py  -3 a.py"),
                own("node a.js", "a.js", "\"C:\\x\\node.exe\"  a.js"),
                // Run by the program its type belongs to.
                own("a.py", "a.py", "C:\\x\\python.exe \"a.py\" "),
                own("call a.js", "a.js", "node.exe a.js"),
            ],
        );
    }

    #[test]
    fn every_way_a_powershell_script_calls_a_script() {
        check(
            "ps",
            "job.ps1",
            &["powershell", "-File", "job.ps1"],
            &[
                same(". .\\a.ps1", "a.ps1"),
                same("& .\\a.ps1 -Verbose", "a.ps1"),
                same(".\\a.ps1", "a.ps1"),
                same("& \"$PSScriptRoot\\a.ps1\"", "a.ps1"),
                same("& \"${PSScriptRoot}\\a.ps1\"", "a.ps1"),
                same(". (Join-Path $PSScriptRoot 'a.ps1')", "a.ps1"),
                same("if ($x) { .\\a.ps1 }", "a.ps1"),
                same("$out = .\\a.ps1", "a.ps1"),
                same("& .\\a", "a.ps1"),
                same(".\\a", "a.ps1"),
                same("Invoke-Expression '.\\a.ps1'", "a.ps1"),
                same("Invoke-Command -FilePath .\\a.ps1", "a.ps1"),
                same("try { .\\a.ps1 } catch {}", "a.ps1"),
                same("switch (1) { 1 { .\\a.ps1 } }", "a.ps1"),
                own("Start-Process a.cmd", "a.cmd", "cmd.exe /c a.cmd"),
                own(
                    "Start-Process powershell -ArgumentList '-File', 'a.ps1'",
                    "a.ps1",
                    "powershell -File a.ps1",
                ),
                own("cmd /c a.cmd", "a.cmd", "cmd.exe /c a.cmd"),
                // What Windows makes of a batch file run by its name.
                own("& .\\a.cmd", "a.cmd", "cmd.exe /c \"\".\\a.cmd\" \""),
                own("powershell -File a.ps1", "a.ps1", "powershell -File a.ps1"),
                own("sh a.sh", "a.sh", "sh a.sh"),
                own("python a.py", "a.py", "python a.py"),
                own("node a.js", "a.js", "node a.js"),
            ],
        );
    }

    #[test]
    fn every_way_a_shell_script_calls_a_script() {
        check(
            "sh",
            "job.sh",
            &["sh", "job.sh"],
            &[
                same(". ./a.sh", "a.sh"),
                same("source ./a.sh", "a.sh"),
                same("if true; then . ./a.sh; fi", "a.sh"),
                same(". \"$(dirname \"$0\")/a.sh\"", "a.sh"),
                own("./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("sh a.sh", "a.sh", "sh a.sh"),
                own("bash -eu a.sh", "a.sh", "bash -eu a.sh"),
                own("exec ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("FOO=1 ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("\"${0%/*}/a.sh\"", "a.sh", "/bin/sh ./a.sh"),
                own("x=$(./a.sh)", "a.sh", "/bin/sh ./a.sh"),
                own("true | ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("python3 a.py", "a.py", "python3 a.py"),
                own("node a.js", "a.js", "node a.js"),
                same(". ./a", "a"),
                own("nohup ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("time sh a.sh", "a.sh", "sh a.sh"),
                own("env X=1 ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("timeout 60 ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("sudo sh a.sh", "a.sh", "sh a.sh"),
                own("nice -n 5 ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("command ./a.sh", "a.sh", "/bin/sh ./a.sh"),
                own("xargs sh a.sh", "a.sh", "sh a.sh x"),
                own("eval \"./a.sh\"", "a.sh", "/bin/sh ./a.sh"),
            ],
        );
    }

    /// Calls whose file cannot be read are boxes too.
    #[test]
    fn a_script_that_cannot_be_read_still_has_a_box() {
        let folder = Folder::new(
            "unread",
            &[(
                "job.sh",
                "\"$TOOLS/variable.sh\"\nsh missing.sh\ncd sub\n./moved.sh\n",
            )],
        );
        let graph = folder.graph(&["sh", "job.sh"], &["sh missing.sh"]);
        assert_eq!(graph.edges, [(0, 1), (0, 2), (0, 3)]);
        let states: Vec<_> = graph.nodes.iter().skip(1).map(|n| n.state).collect();
        // One whose name holds a variable can never be recognised. A missing
        // one that was written while the task ran is seen all the same.
        assert_eq!(
            states,
            [Progress::Unknown, Progress::Done, Progress::Skipped]
        );
    }

    #[test]
    fn a_script_called_from_several_places_is_one_box() {
        let folder = Folder::new(
            "shared",
            &[
                ("job.sh", "sh a.sh\nsh b.sh\nsh a.sh\nsh job.sh\n"),
                ("a.sh", "sh ./b.sh\n"),
                ("b.sh", "sh a.sh\n"),
            ],
        );
        let graph = folder.graph(&["sh", "job.sh"], &[]);
        assert_eq!(graph.nodes.len(), 3);
        let mut edges = graph.edges.clone();
        edges.sort();
        // Both ways round between the two, and none from a script to itself.
        assert_eq!(edges, [(0, 1), (0, 2), (1, 2), (2, 1)]);
    }

    #[test]
    fn each_program_of_a_script_has_a_box() {
        let folder = Folder::new(
            "boxes",
            &[("job.ps1", "cargo mutants @extra\nzorkblat go\n")],
        );
        let graph = folder.graph(
            &["powershell", "-File", "job.ps1"],
            &["cargo mutants -j 4", "cmd /c other.cmd"],
        );
        let boxes: Vec<_> = graph
            .programs
            .iter()
            .map(|p| (p.script, p.written.as_str(), p.state))
            .collect();
        assert_eq!(
            boxes,
            [
                (0, "cargo mutants @extra", Progress::Done),
                (0, "zorkblat go", Progress::Skipped),
            ]
        );
    }

    /// `sh` may put the last program of its script in its own place.
    #[test]
    fn the_task_itself_may_be_the_program() {
        let folder = Folder::new("exec", &[("job.sh", "zorkblat\n")]);
        let mut task = task(State::Succeeded);
        task.spec.command = vec!["sh".into(), "job.sh".into()];
        task.spec.cwd = folder.0.display().to_string();
        let script = script::read(&task.spec, false).unwrap();
        let tree = tree(&[(None, "zorkblat", 0, Some(100))]);
        let graph = build(&script, Some(&tree), &task, 500);
        assert_eq!(graph.programs[0].state, Progress::Done);
    }

    /// What a batch file of which nothing is known starts is no line of the
    /// scripts that are known.
    #[test]
    fn programs_of_another_script_are_not_counted() {
        let folder = Folder::new("foreign", &[("job.ps1", "zorkblat\n")]);
        let mut task = task(State::Succeeded);
        task.spec.command = vec!["powershell".into(), "-File".into(), "job.ps1".into()];
        task.spec.cwd = folder.0.display().to_string();
        let script = script::read(&task.spec, false).unwrap();
        for other in [r#"cmd /c ""x y\other.cmd" ""#, "powershell -File other.ps1"] {
            let tree = tree(&[
                (None, "powershell -File job.ps1", 0, Some(100)),
                (Some(0), other, 10, Some(50)),
                (Some(1), "zorkblat", 20, Some(30)),
                (Some(0), "cmd /S /D /c\" echo\"", 50, Some(60)),
                (Some(3), "zorkblat", 50, Some(60)),
            ]);
            let graph = build(&script, Some(&tree), &task, 500);
            assert_eq!(graph.programs[0].runs, 1, "{other}");
            assert_eq!(graph.programs[0].ran_ms, Some(10), "{other}");
        }
    }

    /// The forms of a line that runs a program, with the process it gives.
    #[test]
    fn every_way_a_program_is_recognised() {
        let cases = [
            ("a.cmd", "ninja", "ninja"),
            ("a.cmd", "@cargo build", "cargo  build"),
            ("a.cmd", "call cargo build", "cargo  build"),
            ("a.cmd", "cargo.exe build", "\"C:\\x y\\cargo.exe\" build"),
            ("a.cmd", "\"C:\\x y\\cargo.exe\" build", "cargo build"),
            ("a.cmd", "cargo test -- \"a b\"", "cargo  test -- \"a b\""),
            ("a.cmd", "cargo test > out.txt 2>&1", "cargo  test"),
            ("a.cmd", "echo x | findstr x", "findstr  x"),
            ("a.cmd", "(cargo doc)", "cargo  doc"),
            ("a.cmd", "cargo ^\n  bench", "cargo    bench"),
            ("a.ps1", "cargo build", "\"C:\\x\\cargo.exe\" build"),
            (
                "a.ps1",
                "& \"C:\\x y\\tool.exe\" go",
                "\"C:\\x y\\tool.exe\" go",
            ),
            ("a.ps1", "if ($x) { cargo build }", "cargo build"),
            ("a.ps1", "$out = cargo metadata", "cargo metadata"),
            ("a.sh", "cargo build", "cargo build"),
            ("a.sh", "FOO=1 BAR=2 cargo build", "cargo build"),
            ("a.sh", "exec cargo build", "cargo build"),
            ("a.sh", "if true; then cargo build; fi", "cargo build"),
            ("a.sh", "true && /usr/bin/make -j4", "make -j4"),
            ("a.cmd", "if exist x cargo build", "cargo  build"),
            ("a.cmd", "if errorlevel 1 cargo build", "cargo  build"),
            ("a.cmd", "start /b cargo build", "cargo  build"),
            ("a.cmd", "start /wait \"\" cargo build", "cargo  build"),
            (
                "a.ps1",
                "Start-Process cargo -ArgumentList build -Wait",
                "cargo build",
            ),
            ("a.ps1", "try { cargo build } catch {}", "cargo build"),
            ("a.sh", "time cargo build", "cargo build"),
            ("a.sh", "nohup cargo build", "cargo build"),
            ("a.sh", "env X=1 cargo build", "cargo build"),
            ("a.sh", "timeout 60 cargo build", "cargo build"),
            ("a.sh", "nice cargo build", "cargo build"),
            ("a.sh", "command cargo build", "cargo build"),
        ];
        for (i, (file, line, process)) in cases.iter().enumerate() {
            let interpreter = match file.rsplit('.').next().unwrap() {
                "cmd" => ["cmd", "/c"],
                "ps1" => ["powershell", "-File"],
                _ => ["sh", "-e"],
            };
            let call = match *file {
                "a.cmd" => "call a.cmd",
                "a.ps1" => ". .\\a.ps1",
                _ => ". ./a.sh",
            };
            let job = file.replace("a.", "job.");
            let text = format!("{line}\n");
            let folder = Folder::new(
                &format!("program{i}"),
                &[(job.as_str(), call), (file, text.as_str())],
            );
            let graph = folder.graph(&[interpreter[0], interpreter[1], &job], &[process]);
            let node = &graph.nodes[1];
            assert_eq!((node.state, node.guessed), (Progress::Done, true), "{line}");
        }
    }

    /// On Windows a wrapper stays between the shell and the program.
    #[test]
    fn sees_a_program_below_a_wrapper() {
        let folder = Folder::new(
            "wrapper",
            &[("job.sh", ". ./a.sh"), ("a.sh", "timeout 60 cargo build")],
        );
        let mut task = task(State::Succeeded);
        task.spec.command = vec!["sh".into(), "job.sh".into()];
        task.spec.cwd = folder.0.display().to_string();
        let script = script::read(&task.spec, false).unwrap();
        let tree = tree(&[
            (None, "sh job.sh", 0, Some(100)),
            (Some(0), "timeout 60 cargo build", 10, Some(20)),
            (Some(1), "cargo build", 10, Some(20)),
        ]);
        let graph = build(&script, Some(&tree), &task, 500);
        assert_eq!(graph.nodes[1].state, Progress::Done);
    }

    #[test]
    fn a_program_with_other_arguments_is_not_the_scripts() {
        let folder = Folder::new(
            "arguments",
            &[("job.cmd", "call a.cmd"), ("a.cmd", "cargo build")],
        );
        let graph = folder.graph(&["cmd", "/c", "job.cmd"], &["cargo build --release"]);
        assert_eq!(graph.nodes[1].state, Progress::Skipped);
    }

    /// What must not be taken as a sign that a script ran.
    #[test]
    fn what_cannot_be_recognised_stays_unknown() {
        let cases = [
            ("echo cargo build", "echo cargo build"),
            ("rem cargo build", "cargo build"),
            ("cargo build %FLAGS%", "cargo build -r"),
            ("set X=1", "set X=1"),
        ];
        for (i, (line, process)) in cases.iter().enumerate() {
            let folder = Folder::new(
                &format!("unknown{i}"),
                &[("job.cmd", "call a.cmd"), ("a.cmd", line)],
            );
            let graph = folder.graph(&["cmd", "/c", "job.cmd"], &[process]);
            assert_eq!(graph.nodes[1].state, Progress::Unknown, "{line}");
        }
    }

    /// The programs a script is read to run, and whether that is all it does.
    fn read(path: &str, text: &str) -> (Vec<String>, bool) {
        let ctx = script::context(&task(State::Running).spec);
        let (commands, _, readable) = commands(&script(path, text, Vec::new()), &ctx);
        let mut programs: Vec<String> = commands.keys().map(|words| words.join("|")).collect();
        programs.sort();
        (programs, readable)
    }

    #[test]
    fn says_when_a_script_cannot_be_read_in_full() {
        for (path, text) in [
            ("a.sh", "tool $NAME"),
            ("a.cmd", "tool %NAME%"),
            ("a.cmd", "tool !NAME!"),
            // What follows does not make up for it.
            ("a.cmd", "tool %NAME%\necho done"),
            ("a.ps1", "Start-Sleep 5"),
            // Arguments are added on the way, or it runs where it is not seen.
            ("a.sh", "xargs tool"),
            ("a.ps1", "Invoke-Command -FilePath tool"),
        ] {
            assert_eq!(read(path, text), (Vec::new(), false), "{text}");
        }
        for (path, text, program) in [
            // One `%` alone names no variable.
            ("a.cmd", "tool +%s", "tool|+%s"),
            ("a.cmd", "tool \"\" x", "tool||x"),
            ("a.sh", "cd sub\ntool", "tool"),
        ] {
            assert_eq!(read(path, text), (vec![program.into()], true), "{text}");
        }
        // Neither a key of a table nor an assignment is a program.
        for text in ["name = \"x\"", "x=1"] {
            assert_eq!(read("a.ps1", text), (Vec::new(), true), "{text}");
        }
    }

    #[test]
    fn knows_an_assignment_and_a_builtin_that_hides_work() {
        assert!(assignment("A_1=x"));
        assert!(!assignment("=x"));
        assert!(!assignment("a-b=x"));
        assert!(!assignment("cargo"));
        for (word, dialect) in [
            ("FOR", Dialect::Cmd),
            ("start", Dialect::Cmd),
            ("Start-Job", Dialect::PowerShell),
            ("Invoke-Build", Dialect::PowerShell),
            ("Wait-Job", Dialect::PowerShell),
            ("eval", Dialect::Sh),
        ] {
            assert!(hides_work(word, dialect), "{word}");
        }
        assert!(!hides_work("echo", Dialect::Cmd));
        assert!(!hides_work("Write-Host", Dialect::PowerShell));
        assert!(!hides_work("cd", Dialect::Sh));
    }

    #[test]
    fn only_what_a_shell_runs_is_a_program_of_the_task() {
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, Some(100)),
            (Some(0), "cargo test", 10, Some(20)),
            // What a program starts, through a shell or not, is part of it.
            (Some(1), "rustc a.rs", 11, Some(19)),
            (Some(1), "cmd /c x", 12, Some(18)),
            (Some(3), "link a.obj", 13, Some(17)),
            // A wrapper with nothing below it is a program of its own.
            (Some(0), "timeout 5", 20, Some(27)),
            (Some(0), "env X=1 make", 30, Some(45)),
            (Some(6), "make", 30, Some(45)),
            // A script is not a program, and this one has not ended.
            (Some(0), "python x.py", 50, Some(60)),
            (Some(0), "ninja", 60, None),
        ]);
        let ctx = script::context(&task(State::Succeeded).spec);
        let found: Vec<(String, u64)> = programs(&tree, &ctx)
            .into_iter()
            .map(|(words, ms)| (words.join(" "), ms))
            .collect();
        assert_eq!(
            found,
            [
                ("cargo test".into(), 10),
                ("timeout 5".into(), 7),
                ("make".into(), 15),
            ]
        );
    }

    /// `job.cmd`, which calls a batch file for each of these, named `a.cmd` and
    /// on.
    fn calling(texts: &[&str]) -> Script {
        let names = ["a", "b", "c"];
        let lines: Vec<String> = names[..texts.len()]
            .iter()
            .map(|name| format!("call {name}.cmd"))
            .collect();
        let called = names
            .iter()
            .zip(texts)
            .map(|(name, text)| script(&format!("w/{name}.cmd"), text, Vec::new()))
            .collect();
        script("w/job.cmd", &lines.join("\n"), called)
    }

    /// Command lines, each with when it started and ended.
    type Runs<'a> = &'a [(&'a str, u64, u64)];

    /// The graph of `calling`, after its shell ran these.
    fn graph_of(texts: &[&str], ran: Runs, state: State) -> Graph {
        let mut list = vec![(None, "cmd /c job.cmd", 0, None)];
        list.extend(
            ran.iter()
                .map(|&(command, from, to)| (Some(0), command, from, Some(to))),
        );
        build(&calling(texts), Some(&tree(&list)), &task(state), 500)
    }

    #[test]
    fn a_script_runs_on_until_its_programs_are_through() {
        let cases: [(&str, Runs, Progress); 4] = [
            ("ninja\nmake", &[("ninja", 10, 20)], Progress::Running),
            ("ninja", &[("ninja", 10, 20)], Progress::Done),
            // Another script has gone on to its own program.
            (
                "ninja\nmake",
                &[("ninja", 10, 20), ("zz", 20, 30)],
                Progress::Done,
            ),
            // Its own process has ended, whatever was seen of its lines.
            ("ninja\nmake", &[("cmd /c a.cmd", 10, 20)], Progress::Done),
        ];
        for (text, ran, expected) in cases {
            let graph = graph_of(&[text, "zz"], ran, State::Running);
            assert_eq!(graph.nodes[1].state, expected, "{text} {ran:?}");
        }
    }

    #[test]
    fn a_script_that_a_later_one_passed_is_not_said_to_be_coming() {
        let graph = graph_of(&["aa", "bb", "cc"], &[("bb", 10, 20)], State::Running);
        assert_eq!(
            shown(&graph)[1..],
            ["a.cmd Unknown 0", "b.cmd Done 1 10", "c.cmd NotStarted 0"]
        );
    }

    /// One run is timed from its first program to its last, what lies between
    /// included.
    #[test]
    fn a_single_run_takes_in_the_time_between_its_programs() {
        let ran = [("ninja", 10, 20), ("make", 30, 40)];
        let graph = graph_of(&["ninja\nmake"], &ran, State::Succeeded);
        assert_eq!(shown(&graph)[1], "a.cmd Done 1 30");
    }

    #[test]
    fn a_task_that_never_started_skipped_its_own_script() {
        let mut task = task(State::Cancelled);
        task.started_ms = None;
        let graph = build(&calling(&["ninja"]), None, &task, 500);
        assert_eq!(shown(&graph), ["job.cmd Skipped 0", "a.cmd Skipped 0"]);
    }

    #[test]
    fn each_program_shows_what_its_line_was_expected_to_take() {
        let script = script("w/job.cmd", "aa && bb\ncc", Vec::new());
        let mut task = task(State::Queued);
        let shown = |task: &Task| -> Vec<(Option<u64>, bool)> {
            (build(&script, None, task, 500).programs.iter())
                .map(|p| (p.expected_ms, p.expected_at_least))
                .collect()
        };
        // A task added before these were kept.
        assert_eq!(shown(&task), [(None, false); 3]);
        task.program_estimates = [(1, 0, Some(3)), (1, 1, Some(4)), (2, 0, None)]
            .map(|(line, nth, ms)| ProgramEstimate {
                path: "w/job.cmd".into(),
                line,
                nth,
                ms,
            })
            .into();
        assert_eq!(
            shown(&task),
            [(Some(3), false), (Some(4), false), (None, true)]
        );
    }

    #[test]
    fn each_script_shows_what_it_was_expected_to_take() {
        let mut task = task(State::Queued);
        task.script_estimates = [
            ("w/job.cmd", 0, true),
            ("w/a.cmd", 5, false),
            // Nothing of it was known.
            ("w/b.cmd", 0, false),
        ]
        .map(|(path, ms, complete)| ScriptEstimate {
            path: path.into(),
            ms,
            complete,
        })
        .into();
        let graph = build(&calling(&["aa", "bb", "cc"]), None, &task, 500);
        let expected: Vec<_> = graph
            .nodes
            .iter()
            .map(|n| (n.expected_ms, n.expected_at_least))
            .collect();
        assert_eq!(
            expected,
            [
                (Some(0), false),
                (Some(5), true),
                (None, true),
                (None, false)
            ]
        );
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use rtq_sys::Process;

    use super::tests::{job, shown, task};
    use super::{arguments, build};
    use crate::model::{Spec, State};
    use crate::processes::Tracker;

    const PIECES: &[&str] = &["a", "C:", "\\", "\"", " ", "\t", "\n", "'"];

    /// As Windows programs, the standard library of Rust included, quote an
    /// argument: backslashes are only doubled where a quote follows them.
    fn quoted(argument: &str) -> String {
        let mut out = String::from('"');
        let mut backslashes = 0;
        for c in argument.chars() {
            if c == '"' {
                out.push_str(&"\\".repeat(backslashes + 1));
            }
            backslashes = if c == '\\' { backslashes + 1 } else { 0 };
            out.push(c);
        }
        out.push_str(&"\\".repeat(backslashes));
        out.push('"');
        out
    }

    /// The processes of a run of `job`: id, parent, name and command line.
    const RUN: &[(u32, u32, &str, &str)] = &[
        (1, 0, "cmd.exe", "cmd /c job.cmd"),
        (2, 1, "cargo.exe", "cargo test"),
        (3, 1, "powershell.exe", "powershell -File tool.ps1"),
        (4, 3, "cargo.exe", "cargo doc"),
    ];

    /// The graph of `job`, when in each look after the first the processes marked
    /// in it can no longer be read.
    fn graph_after(looks: &[[bool; 4]]) -> Vec<String> {
        let mut tracker = Tracker::new(&Spec::default());
        let all_read = [[false; 4]];
        for (at, unread) in all_read.iter().chain(looks).enumerate() {
            let found = RUN
                .iter()
                .zip(unread)
                .map(|(&(pid, parent, name, _), &unread)| Process {
                    pid,
                    parent,
                    stamp: u64::from(pid),
                    started_ms: u64::from(pid) * 10,
                    ended_ms: None,
                    name: if unread { String::new() } else { name.into() },
                })
                .collect();
            tracker.update(100 + at as u64, found, |pid| {
                let place = pid as usize - 1;
                (!unread[place]).then(|| RUN[place].3.into())
            });
        }
        tracker.update(200, Vec::new(), |_| None);
        let graph = build(&job(), Some(&tracker.tree), &task(State::Failed), 500);
        shown(&graph)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        /// A build before a script leaves no room for doubt about how often
        /// the script ran after it.
        #[test]
        fn runs_after_thousands_of_other_processes_are_counted(
            others in 2000u32..5000,
            runs in 1u32..5,
        ) {
            let mut tracker = Tracker::new(&Spec::default());
            let process = |pid, parent, name: &str, ended_ms| Process {
                pid,
                parent,
                stamp: u64::from(pid),
                started_ms: u64::from(pid),
                ended_ms,
                name: name.into(),
            };
            tracker.add(process(1, 0, "cmd.exe", None), |_| Some("cmd /c job.cmd".into()));
            for pid in 2..2 + others {
                tracker.add(process(pid, 1, "cargo.exe", Some(u64::from(pid))), |_| None);
            }
            for pid in 2 + others..2 + others + runs {
                tracker.add(process(pid, 1, "powershell.exe", None), |_| {
                    Some("powershell -File tool.ps1".into())
                });
                tracker.ended(u64::from(pid) + 1, pid);
            }
            let graph = build(&job(), Some(&tracker.tree), &task(State::Failed), 9000);
            let tool = graph.nodes.iter().find(|n| n.path.ends_with("tool.ps1")).unwrap();
            prop_assert_eq!(tool.runs, runs);
        }
    }

    proptest! {
        /// An exiting process gives no name, and that must not change which
        /// scripts are shown to have run.
        #[test]
        fn what_can_no_longer_be_read_does_not_change_the_graph(
            looks in proptest::collection::vec(any::<[bool; 4]>(), 1..6),
        ) {
            // The same number of looks, so that the times are the same.
            let all_read = vec![[false; 4]; looks.len()];
            prop_assert_eq!(graph_after(&looks), graph_after(&all_read));
        }

        #[test]
        fn any_command_line_is_split(line in crate::testing::text(PIECES)) {
            let _ = arguments(&line);
        }

        #[test]
        fn quoted_arguments_read_back(
            given in proptest::collection::vec(crate::testing::text(PIECES), 0..5),
            gap in "[ \t]{1,3}",
        ) {
            let line: Vec<String> = given.iter().map(|argument| quoted(argument)).collect();
            prop_assert_eq!(arguments(&line.join(&gap)), given);
        }
    }
}

/// What the processes add to the graph of a running task.
#[cfg(test)]
mod live_properties {
    use proptest::prelude::*;

    use super::tests::task;
    use super::{Graph, Progress, build};
    use crate::model::State;
    use crate::processes::{Entry, Tree};
    use crate::script;

    /// One line of a PowerShell script whose text does not tell what runs.
    #[derive(Clone, Copy, Debug)]
    enum Line {
        /// A script, from a folder the text does not tell.
        Moved,
        /// A program whose name is in a variable.
        Variable,
        /// Nothing in the script: what some other thing made it start.
        Unlisted,
    }

    fn line() -> impl Strategy<Value = Line> {
        prop_oneof![
            Just(Line::Moved),
            Just(Line::Variable),
            Just(Line::Unlisted)
        ]
    }

    fn entry(parent: Option<usize>, command: &str, start: u64) -> Entry {
        Entry {
            pid: 1,
            parent,
            name: command.split(' ').next().unwrap_or_default().into(),
            command: command.into(),
            started_ms: start,
            ended_ms: parent.map(|_| start + 1),
            left_running: false,
        }
    }

    /// What names each box, which the page goes by to keep one selected.
    fn boxes(graph: &Graph) -> Vec<String> {
        let nodes = graph.nodes.iter().map(|n| n.path.clone());
        let programs = graph
            .programs
            .iter()
            .map(|p| format!("{}:{}:{}", p.script, p.line, p.written));
        nodes.chain(programs).collect()
    }

    proptest! {
        /// As the processes are seen one by one: what each shows is filled in,
        /// marked as coming from them, and no box that was there goes away.
        #[test]
        fn each_process_adds_to_the_graph(
            lines in proptest::collection::vec((line(), any::<bool>()), 1..7),
        ) {
            let mut text = String::from("Set-Location sub\n");
            let mut processes = vec![entry(None, "powershell -File job.ps1", 0)];
            for (at, (line, ran)) in lines.iter().enumerate() {
                let (written, command) = match line {
                    Line::Moved => (
                        format!("powershell -File part{at}.ps1"),
                        format!("powershell -File part{at}.ps1"),
                    ),
                    Line::Variable => (format!("& $tool{at} -k{at}"), format!("zq{at} -k{at}")),
                    Line::Unlisted => (String::new(), format!("extra{at} -v")),
                };
                text.push_str(&written);
                text.push('\n');
                if *ran {
                    processes.push(entry(Some(0), &command, 10 + 2 * at as u64));
                }
            }
            let mut task = task(State::Running);
            task.spec.command = ["powershell", "-File", "job.ps1"].map(String::from).to_vec();
            let folder = std::env::temp_dir().join(format!("rtq-live-{}", std::process::id()));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("job.ps1"), &text).unwrap();
            task.spec.cwd = folder.display().to_string();
            let script = script::read(&task.spec, false).unwrap();
            std::fs::remove_dir_all(&folder).unwrap();

            let mut before: Vec<String> = Vec::new();
            let mut graph = Graph::default();
            for seen in 1..=processes.len() {
                let tree = Tree {
                    processes: processes[..seen].to_vec(),
                    ..Tree::default()
                };
                graph = build(&script, Some(&tree), &task, 500);
                let now = boxes(&graph);
                for one in &before {
                    prop_assert!(now.contains(one), "{one} went away\n{text}");
                }
                before = now;
            }

            for (at, (line, ran)) in lines.iter().enumerate() {
                match line {
                    Line::Moved => {
                        let path = format!("part{at}.ps1");
                        let node = graph.nodes.iter().find(|n| n.path == path);
                        prop_assert!(node.is_some(), "{text}");
                        let node = node.unwrap();
                        prop_assert_eq!(node.found.is_some(), *ran, "{}", text);
                        prop_assert_eq!(node.state == Progress::Done, *ran, "{}", text);
                    }
                    Line::Variable => {
                        let end = format!("-k{at}");
                        let program = graph.programs.iter().find(|p| p.written.ends_with(&end));
                        prop_assert!(program.is_some(), "{text}");
                        let program = program.unwrap();
                        prop_assert_eq!(program.found, *ran, "{}", text);
                        prop_assert_eq!(program.state == Progress::Done, *ran, "{}", text);
                    }
                    Line::Unlisted => {
                        let name = format!("extra{at}");
                        let program = graph.programs.iter().find(|p| p.written.starts_with(&name));
                        prop_assert_eq!(program.is_some_and(|p| p.seen_only), *ran, "{}", text);
                    }
                }
            }
        }
    }
}

/// Scripts that no text names, from the processes on to the boxes.
#[cfg(test)]
mod seen_only_properties {
    use proptest::prelude::*;

    use super::build;
    use super::tests::task;
    use crate::model::State;
    use crate::processes::{Entry, Tree};
    use crate::script::Script;

    proptest! {
        /// Batch files that write and start one another, none named by a text:
        /// each gets a box under the one that started it, with every program it
        /// was seen to run, however often.
        #[test]
        fn every_written_batch_file_and_its_programs_are_shown(
            levels in proptest::collection::vec(
                proptest::collection::vec(0..30usize, 0..8),
                1..5,
            ),
        ) {
            let entry = |parent, command: String| Entry {
                pid: 1,
                parent,
                name: command.split(' ').next().unwrap_or_default().into(),
                command,
                started_ms: 1,
                ended_ms: Some(2),
                left_running: false,
            };
            let mut processes = vec![entry(None, "cmd /c job.cmd".into())];
            let mut above = 0;
            for (level, programs) in levels.iter().enumerate() {
                processes.push(entry(Some(above), format!("cmd /d /c plan{level}.cmd")));
                above = processes.len() - 1;
                for program in programs {
                    processes.push(entry(Some(above), format!("zq{program}x -v")));
                }
            }
            let root = Script {
                path: "w/job.cmd".into(),
                text: Some("cmd /c %PLAN%".into()),
                note: None,
                as_now: false,
                calls: Vec::new(),
                line: None,
                again: Vec::new(),
                own_process: false,
            };
            let tree = Tree {
                processes,
                ..Tree::default()
            };
            let graph = build(&root, Some(&tree), &task(State::Succeeded), 500);

            prop_assert_eq!(graph.nodes.len(), levels.len() + 1);
            let chain: Vec<(usize, usize)> = (0..levels.len()).map(|at| (at, at + 1)).collect();
            prop_assert_eq!(&graph.edges, &chain);
            for (level, programs) in levels.iter().enumerate() {
                let mut distinct = programs.clone();
                distinct.sort_unstable();
                distinct.dedup();
                let here: Vec<_> = graph
                    .programs
                    .iter()
                    .filter(|p| p.script == level + 1)
                    .collect();
                // The last box stands for those that do not fit.
                let boxes: u32 = here.iter().map(|p| p.more.max(1)).sum();
                prop_assert_eq!(boxes as usize, distinct.len());
                let runs: u32 = here.iter().map(|p| p.runs).sum();
                prop_assert_eq!(runs as usize, programs.len());
                prop_assert!(here.iter().all(|p| p.seen_only));
            }
        }
    }
}

/// Whole scripts with their runs, from the text on to the boxes.
#[cfg(test)]
mod program_properties {
    use proptest::prelude::*;

    use super::tests::task;
    use super::{Progress, build};
    use crate::model::State;
    use crate::processes::{Entry, Tree};
    use crate::script::Script;

    /// Lines that run nothing of their own, in each language.
    const QUIET: [&[&str]; 3] = [
        &["echo (x)", "rem cargo", "set X=1", "cd sub", ":label"],
        &[
            "Write-Host (1)",
            "# cargo",
            "$x = 'cargo'",
            "cd sub",
            "mkdir o",
        ],
        &["echo '(x)'", "# cargo", "x=(cargo)", "cd sub", "x=$((1+2))"],
    ];

    #[derive(Clone, Debug)]
    enum Step {
        Quiet(usize),
        /// A program, with whether an argument comes from a variable, and
        /// whether it ran.
        Run {
            variable: bool,
            ran: bool,
        },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..5usize).prop_map(Step::Quiet),
            (any::<bool>(), any::<bool>()).prop_map(|(variable, ran)| Step::Run { variable, ran }),
        ]
    }

    proptest! {
        /// Each line that runs a program gets a box, whatever the program is,
        /// done if it was seen and skipped if not. No other line gets one.
        #[test]
        fn a_box_for_each_program_line(
            steps in proptest::collection::vec(step(), 0..16),
            dialect in 0..3usize,
        ) {
            let (file, variable_word) = [
                ("w/job.cmd", "%ARGS%"),
                ("w/job.ps1", "@args"),
                ("w/job.sh", "$ARGS"),
            ][dialect];
            let mut text = String::new();
            let mut processes = vec![(None, String::from("sh job"), 0)];
            let mut expected = Vec::new();
            for (at, step) in steps.iter().enumerate() {
                match *step {
                    Step::Quiet(i) => text.push_str(QUIET[dialect][i]),
                    Step::Run { variable, ran } => {
                        // A name no one has heard of, of its own for each line.
                        let line = format!("zq{at}x --flag");
                        text.push_str(&line);
                        let mut command = line.clone();
                        if variable {
                            text.push(' ');
                            text.push_str(variable_word);
                            command.push_str(" --more x");
                        }
                        if ran {
                            processes.push((Some(0), command.clone(), 10 + at as u64));
                        }
                        expected.push((at + 1, ran.then_some(command)));
                    }
                }
                text.push('\n');
            }
            let script = Script {
                path: file.into(),
                text: Some(text.clone()),
                note: None,
                as_now: false,
                calls: Vec::new(),
                line: None,
                again: Vec::new(),
                own_process: false,
            };
            let processes = processes
                .into_iter()
                .map(|(parent, command, start)| Entry {
                    pid: 1,
                    parent,
                    name: command.split(' ').next().unwrap_or_default().into(),
                    command,
                    started_ms: start,
                    ended_ms: Some(start + 1),
                    left_running: false,
                })
                .collect();
            let tree = Tree {
                processes,
                ..Tree::default()
            };
            let graph = build(&script, Some(&tree), &task(State::Succeeded), 500);
            prop_assert_eq!(graph.programs.len(), expected.len(), "{}", text);
            for (program, (line, seen)) in graph.programs.iter().zip(expected) {
                prop_assert_eq!(program.line, line);
                prop_assert_eq!(&program.seen, &seen, "{}", text);
                let state = if seen.is_some() { Progress::Done } else { Progress::Skipped };
                prop_assert_eq!(program.state, state);
                prop_assert_eq!(program.ran_ms, seen.map(|_| 1));
            }
        }
    }
}
