//! The programs that the scripts of a task run: a box in the graph for each line
//! that runs one, with the processes that are taken to be that line. Any program
//! counts. A line is known by the words it has, so a variable stands for
//! whatever was there when it ran.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::calls;
use crate::graph::{self, Progress, Span};
use crate::model::ProgramEstimate;
use crate::script::{self, Ctx, Dialect, OWN, builtin};
use crate::wrappers;

/// So that a script that runs very many programs still gives a graph that can
/// be read. The rest of them share one box.
const SHOWN: usize = 20;

/// Stands for the `$` of a variable that PowerShell runs with `&`.
const RUN: char = '\u{2}';
/// Stands for a quoted text that PowerShell does not run.
const TEXT: &str = "$_";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    /// The script that runs it, as its place in the nodes of the graph.
    pub script: usize,
    /// The line of the script.
    pub line: usize,
    /// As the script has it.
    pub written: String,
    /// The last command line that was seen to run for it.
    pub seen: Option<String>,
    pub state: Progress,
    /// How many times it was seen to run.
    pub runs: u32,
    pub ran_ms: Option<u64>,
    /// Which processes are this line could not be told for certain.
    pub guessed: bool,
    /// How many further programs of the script this box stands for; 0 if it is
    /// one of its own.
    #[serde(default)]
    pub more: u32,
    /// For a command of a chain that calls a script, that script's place in the
    /// nodes of the graph.
    #[serde(default)]
    pub calls: Option<usize>,
    /// No text says that the script runs it: only the processes show it, and
    /// `line` is 0.
    #[serde(default)]
    pub seen_only: bool,
    /// The line does not say which program it runs, and the processes showed
    /// it.
    #[serde(default)]
    pub found: bool,
    /// What one run of it was expected to take when the task was added.
    #[serde(default)]
    pub expected_ms: Option<u64>,
    /// As for a script; with no `expected_ms`, nothing of it was known.
    #[serde(default)]
    pub expected_at_least: bool,
}

/// One argument as a script has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Word {
    Is(String),
    /// Holds a variable among other text, so it is some one argument.
    One,
    /// Stands for as many arguments as there turn out to be, or none.
    Any,
}

/// One line of a script that runs a program.
#[derive(Clone, Debug)]
pub(crate) struct Line {
    pub(crate) number: usize,
    written: String,
    /// `None` when a variable says which program it is.
    pub(crate) name: Option<String>,
    pub(crate) args: Vec<Word>,
    /// Where its processes are not seen.
    pub(crate) elsewhere: bool,
}

/// What of one process matters here.
pub(crate) struct Ran<'a> {
    /// Its name as the system gives it, which is known even when the command
    /// line is not.
    pub name: &'a str,
    pub command: &'a str,
    pub span: Span,
    /// The script that a process above it was started to run.
    pub under: Option<usize>,
    /// Whether it gets a box of its own when it is no line of the scripts.
    pub stray: bool,
    /// The file name of the script it runs, if that has a box of its own. It is
    /// then a line only where the line does not say which script it starts.
    pub script: Option<String>,
}

/// What the lines of one script need.
pub(crate) struct Source<'a> {
    pub path: &'a str,
    pub text: Option<&'a str>,
    /// How far the script itself has got.
    pub state: Progress,
}

/// The names of the functions that the scripts define, which are not programs.
fn functions(sources: &[Source]) -> HashSet<String> {
    let mut names = HashSet::new();
    for source in sources {
        for line in source.text.iter().flat_map(|text| text.lines()) {
            let mut words = line.split_whitespace();
            let Some(first) = words.next() else {
                continue;
            };
            if ["function", "filter"]
                .iter()
                .any(|k| first.eq_ignore_ascii_case(k))
            {
                if let Some(name) = words.next() {
                    let name = name.split(['(', '{']).next().unwrap_or_default();
                    names.insert(name.to_ascii_lowercase());
                }
            } else if let Some((name, rest)) = line.trim_start().split_once('(')
                && rest.trim_start().starts_with(')')
                && !name.trim_end().contains(char::is_whitespace)
            {
                names.insert(name.trim_end().to_ascii_lowercase());
            }
        }
    }
    names
}

/// Takes out of the lines of a script what `script::split` would take for
/// commands and is none, such as the patterns of a `case`.
struct Cleaner {
    dialect: Dialect,
    /// A quoted text that goes on in the next line.
    quote: Option<char>,
    /// The quoted text is one that is replaced.
    dropping: bool,
    /// A `case` of `sh` has not come to its `in`.
    cased: bool,
    /// How many `case` of `sh` are open, and whether a pattern comes next.
    cases: usize,
    pattern: bool,
}

impl Cleaner {
    fn new(dialect: Dialect) -> Cleaner {
        Cleaner {
            dialect,
            quote: None,
            dropping: false,
            cased: false,
            cases: 0,
            pattern: false,
        }
    }

    /// Whether this ends `case x in`, after which come its patterns. The `x`
    /// may hold a command of its own, as in `case $(uname) in`.
    fn opens_case(&mut self, command: &str) -> bool {
        let mut words = command.split_whitespace();
        self.cased |= words.clone().next() == Some("case");
        let opens = self.cased && words.next_back() == Some("in");
        if opens {
            self.cased = false;
            self.cases += 1;
            self.pattern = true;
        }
        opens
    }

    fn line(&mut self, line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let sh = self.dialect == Dialect::Sh;
        let cmd = self.dialect == Dialect::Cmd;
        let ps = self.dialect == Dialect::PowerShell;
        let mut out = String::new();
        // Where the current command starts in `out`, and what stood before it.
        let mut start = 0;
        let mut before = ' ';
        // Parentheses that are only text, as after `echo`.
        let mut literal = 0;
        // What is left of a quoted text from the line before is no command.
        let continued = self.quote.is_some();
        self.dropping |= continued;
        // Where to go on, past what a match arm has taken with it.
        let mut resume = 0;
        for (place, &c) in chars.iter().enumerate() {
            if place < resume {
                continue;
            }
            let at = place + 1;
            if let Some(quote) = self.quote {
                let escaped = (sh && quote == '"' && c == '\\') || (ps && quote == '"' && c == '`');
                if !self.dropping {
                    out.push(c);
                }
                if escaped && let Some(&next) = chars.get(at) {
                    if !self.dropping {
                        out.push(next);
                    }
                    resume = at + 1;
                } else if c == quote {
                    self.quote = None;
                    self.dropping = false;
                }
                continue;
            }
            let command = out[start..].trim();
            if self.pattern {
                // The patterns of a `case` end in `)`, and `esac` ends them all.
                if c == ')' {
                    self.pattern = false;
                    out.truncate(start);
                    out.push(';');
                    start = out.len();
                } else {
                    out.push(c);
                    if out[start..].trim() == "esac" {
                        self.pattern = false;
                        self.cases = self.cases.saturating_sub(1);
                    }
                }
                continue;
            }
            match c {
                // The quote that starts a block of text ends with its own
                // line, as the block is left out. A variable stands for it.
                '@' if ps
                    && matches!(chars.get(at), Some(&('"' | '\'')))
                    && chars[at + 1..].iter().all(|c| c.is_whitespace()) =>
                {
                    out.push_str(TEXT);
                    resume = chars.len();
                }
                // An escaped quote of PowerShell starts no text.
                '`' if ps => {
                    out.push(c);
                    out.extend(chars.get(at));
                    resume = at + 1;
                }
                '"' | '\'' if !(cmd && c == '\'') => {
                    self.quote = Some(c);
                    // A text that starts a command is only printed or handed
                    // on, unless `&` runs it.
                    let assigned = command.starts_with('$') && command.ends_with('=');
                    self.dropping = ps && (assigned || (command.is_empty() && before != '&'));
                    if self.dropping {
                        out.push_str(TEXT);
                    } else {
                        out.push(c);
                    }
                }
                '#' if !cmd && (at == 1 || chars[at - 2].is_whitespace()) => break,
                '`' if sh => {
                    out.push(';');
                    start = out.len();
                }
                '$' if ps && command.is_empty() && before == '&' => out.push(RUN),
                '$' if sh && chars[at..].starts_with(&['(', '(']) => {
                    resume = after_closing(&chars, at, '(', ')');
                    out.push_str(TEXT);
                }
                '(' if sh && command.is_empty() && chars.get(at) == Some(&'(') => {
                    resume = after_closing(&chars, at - 1, '(', ')');
                }
                '[' if sh && command.is_empty() && chars.get(at) == Some(&'[') => {
                    resume = after_closing(&chars, at - 1, '[', ']');
                }
                // The values of an array.
                '(' if sh && command.ends_with('=') => {
                    resume = after_closing(&chars, at - 1, '(', ')')
                }
                // What a `for` goes through.
                '(' if cmd && goes_through(command) => {
                    resume = after_closing(&chars, at - 1, '(', ')');
                    let rest: String = chars.iter().skip(resume).collect();
                    let trimmed = rest.trim_start();
                    resume += rest.chars().count() - trimmed.chars().count();
                    if trimmed.to_ascii_lowercase().starts_with("do") {
                        resume += "do".len();
                    }
                    // The words of the `for` itself go.
                    out.truncate(start);
                }
                '(' if cmd && prints(command) => {
                    literal += 1;
                    out.push(' ');
                }
                ')' if cmd && literal > 0 => {
                    literal -= 1;
                    out.push(' ');
                }
                '<' | '>' => {
                    // The number of the stream is not an argument.
                    let digits = out.trim_end_matches(|c: char| c.is_ascii_digit());
                    if digits.ends_with(char::is_whitespace) {
                        out.truncate(digits.len());
                    }
                    out.push(c);
                    // `>&1` names a stream, and ends no command.
                    if chars.get(at) == Some(&'&') {
                        resume = at + 1;
                    }
                }
                '&' | '|' | '(' | ')' | '{' | '}' | ';' => {
                    let ends = match c {
                        ';' => !cmd,
                        '{' | '}' => ps,
                        _ => true,
                    };
                    out.push(c);
                    if ends {
                        if sh && self.cases > 0 && c == ';' && chars.get(at) == Some(&';') {
                            self.pattern = true;
                            resume = at + 1;
                            out.push(';');
                        }
                        (start, before) = (out.len(), c);
                    }
                }
                _ => {
                    out.push(c);
                    if sh && c.is_whitespace() && self.opens_case(&out[start..]) {
                        out.truncate(start);
                    }
                }
            }
        }
        // `case x in` at the end of its line.
        if sh && self.opens_case(&out[start..]) {
            out.truncate(start);
        }
        // A quote does not go on to the next line of a batch file.
        if cmd {
            self.quote = None;
        }
        // Closed here, and what it goes on to hold is not known.
        if let Some(quote) = self.quote
            && !self.dropping
        {
            out.push_str(TEXT);
            out.push(quote);
        }
        out
    }
}

/// The place after the bracket that closes the one at `from`, or the end.
fn after_closing(chars: &[char], from: usize, open: char, close: char) -> usize {
    let mut depth = 0;
    for (at, &c) in chars.iter().enumerate().skip(from) {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return at + 1;
            }
        }
    }
    chars.len()
}

/// Whether a command of a batch file only takes its parentheses as text.
fn prints(command: &str) -> bool {
    command.split_whitespace().any(|word| {
        let word = word.trim_start_matches('@').to_ascii_lowercase();
        matches!(word.as_str(), "echo" | "set" | "title")
    })
}

fn goes_through(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let starts = words.any(|w| w.trim_start_matches('@').eq_ignore_ascii_case("for"));
    starts
        && command
            .split_whitespace()
            .next_back()
            .is_some_and(|w| w.eq_ignore_ascii_case("in"))
}

/// Words that are built into a shell, beyond those that matter for how far a
/// script has got.
fn built_in(word: &str, dialect: Dialect) -> bool {
    let word = word.to_ascii_lowercase();
    if builtin(&word, dialect) {
        return true;
    }
    match dialect {
        // `cd/d x` and `echo/` are the built-ins themselves.
        Dialect::Cmd => word
            .split_once(['/', '.', ':', '+', '\\'])
            .is_some_and(|(start, _)| ["cd", "chdir", "echo", "dir"].contains(&start)),
        Dialect::PowerShell => {
            const OWN_WORDS: &[&str] = &[
                "%",
                "?",
                "ac",
                "asnp",
                "begin",
                "cat",
                "chdir",
                "class",
                "clc",
                "clear",
                "clhy",
                "cli",
                "clp",
                "cls",
                "clv",
                "compare",
                "copy",
                "cp",
                "cpi",
                "cvpa",
                "data",
                "del",
                "diff",
                "dir",
                "do",
                "dynamicparam",
                "end",
                "enum",
                "epal",
                "erase",
                "filter",
                "fl",
                "ft",
                "fw",
                "gal",
                "gc",
                "gci",
                "gcm",
                "gl",
                "gm",
                "gp",
                "gps",
                "gsv",
                "gv",
                "h",
                "history",
                "icm",
                "iex",
                "ihy",
                "ii",
                "ipmo",
                "irm",
                "iwr",
                "kill",
                "ls",
                "man",
                "md",
                "measure",
                "mi",
                "mkdir",
                "mount",
                "move",
                "mv",
                "ni",
                "process",
                "ps",
                "pwd",
                "r",
                "rd",
                "ren",
                "ri",
                "rm",
                "rmdir",
                "rni",
                "sal",
                "saps",
                "sc",
                "select",
                "set",
                "sl",
                "sleep",
                "sls",
                "sort",
                "static",
                "sv",
                "tee",
                "trap",
                "type",
                "until",
                "using",
                "where",
                "write",
            ];
            const VERBS: &[&str] = &[
                "approve",
                "assert",
                "backup",
                "checkpoint",
                "close",
                "compress",
                "confirm",
                "connect",
                "convert",
                "debug",
                "disable",
                "disconnect",
                "dismount",
                "enable",
                "enter",
                "exit",
                "expand",
                "find",
                "format",
                "grant",
                "group",
                "hide",
                "initialize",
                "install",
                "limit",
                "lock",
                "merge",
                "mount",
                "open",
                "optimize",
                "ping",
                "protect",
                "publish",
                "receive",
                "register",
                "repair",
                "request",
                "reset",
                "restart",
                "restore",
                "resume",
                "revoke",
                "save",
                "search",
                "send",
                "show",
                "skip",
                "step",
                "submit",
                "suspend",
                "switch",
                "sync",
                "tee",
                "trace",
                "unblock",
                "uninstall",
                "unlock",
                "unprotect",
                "unpublish",
                "unregister",
                "update",
                "use",
                "watch",
            ];
            // A command of PowerShell has a noun that starts with a capital,
            // where a program such as `git-lfs` seldom has one.
            OWN_WORDS.contains(&word.as_str())
                || word
                    .split_once('-')
                    .is_some_and(|(verb, _)| VERBS.contains(&verb) && !word.contains('.'))
        }
        _ => [
            "((", "alias", "bg", "break", "builtin", "command", "continue", "declare", "disown",
            "enum", "fg", "getopts", "hash", "jobs", "kill", "let", "mapfile", "readonly", "shopt",
            "suspend", "times", "type", "typeset", "ulimit", "umask", "unalias",
        ]
        .contains(&word.as_str()),
    }
}

/// An argument of a line, as far as the line says what it is.
fn word(word: &str, dialect: Dialect, folder: &str) -> Word {
    if word == "\"\"" {
        return Word::Is(String::new());
    }
    let word = word.replace(OWN, folder).replace(RUN, "$");
    let holds = match dialect {
        Dialect::Cmd => word.contains('%') || word.matches('!').count() > 1,
        Dialect::PowerShell => {
            // `@name` gives the values of a list as arguments of their own.
            let splat = word.strip_prefix('@').is_some_and(|name| {
                !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            });
            if splat {
                return Word::Any;
            }
            word.contains('$')
        }
        // Names that the shell puts in the place of a pattern.
        _ if word.contains(['*', '?']) => return Word::Any,
        _ => word.contains('$'),
    };
    let whole = match dialect {
        Dialect::Cmd => {
            word.starts_with(['%', '!']) && (word.ends_with(['%', '!', '*']) || word.len() <= 3)
        }
        _ => word.starts_with('$') && word != TEXT,
    };
    match (holds, whole) {
        (false, _) => Word::Is(word),
        (true, true) => Word::Any,
        (true, false) => Word::One,
    }
}

/// A command line as it can be read, with quotes where a word needs them.
fn written(words: &[String], folder: &str) -> String {
    let words: Vec<String> = words
        .iter()
        .map(|w| {
            let w = w.replace(OWN, folder).replace(RUN, "$").replace(TEXT, "…");
            if w.contains(char::is_whitespace) {
                format!("\"{w}\"")
            } else {
                w
            }
        })
        .collect();
    words.join(" ")
}

/// The lines of one script that run a program.
/// `called` gets the file names of the scripts that the lines start by name.
pub(crate) fn read(
    source: &Source,
    ctx: &Ctx,
    functions: &HashSet<String>,
    called: &mut HashSet<String>,
) -> Vec<Line> {
    let mut found = Vec::new();
    let path = Path::new(source.path);
    let Some(text) = source.text else {
        return found;
    };
    let Some(dialect) = calls::language(path, text) else {
        return found;
    };
    let folder = path.parent().unwrap_or(Path::new("")).display().to_string();
    let mut ctx = ctx.clone();
    ctx.own = path.parent().map(Path::to_path_buf);
    let mut cleaner = Cleaner::new(dialect);
    // What the parameters of a PowerShell script hold is no command.
    let mut parameters = 0i32;
    for (number, line) in calls::numbered_lines(text, dialect) {
        let line = cleaner.line(&line);
        let opens = line.trim_start().to_ascii_lowercase().starts_with("param");
        if dialect == Dialect::PowerShell && (parameters > 0 || opens) {
            parameters += line.matches('(').count() as i32;
            parameters -= line.matches(')').count() as i32;
            continue;
        }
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
                    .take_while(|w| *w == "exec" || graph::assignment(w))
                    .count();
                words.drain(..before);
            }
            // A script has a box of its own.
            if words.is_empty() {
                continue;
            }
            if let Some(target) = script::in_words(&words, dialect, &ctx) {
                called.insert(graph::file_name_key(&target.word));
                continue;
            }
            let inner = wrappers::inner(&words, dialect);
            let mut words = inner.words;
            if inner.more {
                words.push("$@".into());
            }
            let Some(first) = words.first() else {
                continue;
            };
            let first = first.trim_start_matches('@').to_string();
            let variable = match dialect {
                Dialect::Cmd => first.matches('%').count() > 1 || first.matches('!').count() > 1,
                Dialect::PowerShell => first.starts_with(RUN),
                _ => first.starts_with('$') && first.len() > 1,
            };
            // The folder of a program may be a variable while its name is not.
            let name = graph::program(&first.replace(OWN, &folder).replace(RUN, "$"));
            let unknown = variable && name.contains(['$', '%', '!']);
            if !unknown {
                // A name before `=` is a key of a table in PowerShell.
                let key = words.get(1).is_some_and(|w| w == "=" || w == "+=");
                let label = dialect == Dialect::Cmd && first.starts_with(':');
                let marks: &[char] = match dialect {
                    Dialect::PowerShell => &['$', '-', '+', '=', '[', '@', '.', ',', RUN],
                    _ => &['$', '-', '+', '=', '[', '%', '{', '}'],
                };
                let named = name.chars().any(char::is_alphabetic)
                    && !name.ends_with([',', '=', ':'])
                    && (variable || !first.starts_with(marks) || first.starts_with(".\\"))
                    && !first.starts_with(['-', '+', '=', '[']);
                if key
                    || label
                    || !named
                    || first.contains('=')
                    || built_in(&first, dialect)
                    || functions.contains(&first.to_ascii_lowercase())
                {
                    continue;
                }
            }
            words[0] = first;
            found.push(Line {
                number,
                written: written(&words, &folder),
                name: (!unknown).then_some(name),
                args: words[1..]
                    .iter()
                    .map(|w| word(w, dialect, &folder))
                    .collect(),
                elsewhere: inner.elsewhere,
            });
        }
    }
    found
}

/// Whether some arguments can be what a line says.
pub(crate) fn matches(pattern: &[Word], args: &[String]) -> bool {
    let same = |a: &str, b: &str| a == b || a.replace('\\', "/") == b.replace('\\', "/");
    // For each number of arguments: whether the words so far can be those.
    let mut can = vec![false; args.len() + 1];
    can[0] = true;
    for word in pattern {
        let mut next = vec![false; args.len() + 1];
        match word {
            Word::Any => {
                let mut any = false;
                for (next, &can) in next.iter_mut().zip(&can) {
                    any |= can;
                    *next = any;
                }
            }
            Word::One => next[1..].copy_from_slice(&can[..args.len()]),
            Word::Is(text) => {
                for (at, arg) in args.iter().enumerate() {
                    next[at + 1] = can[at] && same(text, arg);
                }
            }
        }
        can = next;
    }
    can[args.len()]
}

/// The batch file that a `cmd` was started to run, with its arguments.
pub(crate) fn batch_file(line: &str) -> Option<Vec<String>> {
    let first = graph::arguments(line).into_iter().next()?;
    if graph::program(&first) != "cmd" {
        return None;
    }
    let at = line.to_ascii_lowercase().find("/c ")?;
    let mut rest = line[at + 3..].trim();
    // Quotes around the whole, as Windows puts them.
    if rest.starts_with("\"\"")
        && let Some(inside) = rest[1..].strip_suffix('"')
    {
        rest = inside;
    }
    let words = graph::arguments(rest);
    let file = words.first()?.to_ascii_lowercase();
    (file.ends_with(".cmd") || file.ends_with(".bat")).then_some(words)
}

/// A command line as the program's name and arguments. A program that is a batch
/// file, such as `npm`, is run by a `cmd` of its own, and counts as itself.
pub(crate) fn command(line: &str) -> Vec<String> {
    let batch = batch_file(line);
    let is_batch = batch.is_some();
    let mut words = batch.unwrap_or_else(|| graph::arguments(line));
    if let Some(first) = words.first_mut() {
        *first = graph::program(first);
        if is_batch {
            first.truncate(first.len() - ".cmd".len());
        }
    }
    words
}

#[derive(Default)]
struct Found {
    spans: Vec<Span>,
    seen: Option<String>,
    guessed: bool,
    /// Something was seen that may or may not have been this line.
    maybe: bool,
}

/// Gives each process to the line that it is taken to be, and says which are no
/// line at all.
fn assign<'a, 'b>(
    lines: &[(usize, Line)],
    processes: &'b [Ran<'a>],
    called: &HashSet<String>,
) -> (Vec<Found>, Vec<&'b Ran<'a>>) {
    let mut strays = Vec::new();
    let mut found: Vec<Found> = lines.iter().map(|_| Found::default()).collect();
    // The line of each script that was last seen to run.
    let mut last = std::collections::HashMap::new();
    for process in processes {
        let words = command(process.command);
        let name = match words.first() {
            Some(first) => first.clone(),
            None => graph::program(process.name),
        };
        let named = |name: &str| {
            (0..lines.len())
                .filter(|&i| lines[i].1.name.as_deref() == Some(name) && !lines[i].1.elsewhere)
                .collect::<Vec<usize>>()
        };
        let (mut words, mut candidates) = (words, named(&name));
        // A batch file is known by its own name, while a line may start the
        // `cmd` that runs it, with the file in a variable.
        if candidates.is_empty() && batch_file(process.command).is_some() {
            words = graph::arguments(process.command);
            candidates = named("cmd");
        }
        let fits = |i: usize| !words.is_empty() && matches(&lines[i].1.args, &words[1..]);
        // A line with a variable for the program's name is filled in by what
        // fits the arguments it does name, when no line with that name does.
        if !candidates.iter().any(|&i| fits(i)) {
            let unnamed: Vec<usize> = (0..lines.len())
                .filter(|&i| {
                    let (script, line) = &lines[i];
                    line.name.is_none()
                        && !line.elsewhere
                        && process.under.is_none_or(|under| under == *script)
                        && line.args.iter().any(|w| matches!(w, Word::Is(_)))
                        && fits(i)
                })
                .collect();
            if !unnamed.is_empty() {
                candidates = unnamed;
            }
        }
        if let Some(script) = &process.script {
            if called.contains(script) {
                continue;
            }
            candidates.retain(|&i| {
                let open = lines[i].1.args.iter().any(|w| !matches!(w, Word::Is(_)));
                open && fits(i)
            });
            if candidates.is_empty() {
                continue;
            }
        }
        if candidates.is_empty() {
            strays.push(process);
            continue;
        }
        // What runs under another script's process is that script's.
        if let Some(under) = process.under
            && candidates.iter().any(|&i| lines[i].0 == under)
        {
            candidates.retain(|&i| lines[i].0 == under);
        }
        let fitting: Vec<usize> = candidates.iter().copied().filter(|&i| fits(i)).collect();
        // The line that says the most about its arguments.
        let said = |i: usize| {
            let args = &lines[i].1.args;
            args.iter().filter(|w| matches!(w, Word::Is(_))).count()
        };
        let most = fitting.iter().map(|&i| said(i)).max();
        let best: Vec<usize> = fitting
            .into_iter()
            .filter(|&i| Some(said(i)) == most)
            .collect();
        let scripts: HashSet<usize> = best.iter().map(|&i| lines[i].0).collect();
        if scripts.len() != 1 {
            for i in candidates {
                found[i].maybe = true;
            }
            continue;
        }
        // Lines that read the same are taken to run in the order they stand.
        let script = lines[best[0]].0;
        let line = best
            .iter()
            .copied()
            .find(|&i| found[i].spans.is_empty())
            .or_else(|| {
                let after = last.get(&script).copied().unwrap_or(0);
                best.iter().copied().find(|&i| i >= after)
            })
            .unwrap_or(best[0]);
        last.insert(script, line);
        let open = lines[line].1.args.iter().any(|w| !matches!(w, Word::Is(_)));
        let here = &mut found[line];
        let unnamed = lines[line].1.name.is_none();
        here.guessed |= unnamed || best.len() > 1 || (open && most == Some(0));
        here.spans.push(process.span);
        here.seen = Some(process.command.to_string());
    }
    (found, strays)
}

/// Where the task has got to, as far as it matters to a box.
pub(crate) struct Progressed {
    pub queued: bool,
    pub running: bool,
    pub started: bool,
    /// Processes may be missing from the record.
    pub gaps: bool,
    pub now: u64,
}

/// The program lines of all scripts, each with the place of its script, and the
/// file names of the scripts that lines start by name.
pub(crate) fn lines(sources: &[Source], ctx: &Ctx) -> (Vec<(usize, Line)>, HashSet<String>) {
    let names = functions(sources);
    let mut called = HashSet::new();
    let mut lines = Vec::new();
    for (script, source) in sources.iter().enumerate() {
        let read = read(source, ctx, &names, &mut called);
        lines.extend(read.into_iter().map(|line| (script, line)));
    }
    (lines, called)
}

/// Which of the programs of its line each is, the first being 0.
pub(crate) fn places(lines: &[(usize, Line)]) -> Vec<usize> {
    let mut places: Vec<usize> = Vec::with_capacity(lines.len());
    for (at, (script, line)) in lines.iter().enumerate() {
        let same = at.checked_sub(1).is_some_and(|before| {
            let (other, earlier) = &lines[before];
            other == script && earlier.number == line.number
        });
        places.push(if same { places[at - 1] + 1 } else { 0 });
    }
    places
}

/// A box for each line of the scripts that runs a program, and one for each
/// program that was seen to run and is no line. `untold` are those of scripts
/// whose text is not there, each with the script.
pub(crate) fn boxes(
    sources: &[Source],
    ctx: &Ctx,
    processes: &[Ran],
    untold: &[(usize, Ran)],
    task: &Progressed,
    estimates: &[ProgramEstimate],
) -> Vec<Program> {
    let (lines, called) = self::lines(sources, ctx);
    let expected: HashMap<(&str, usize, usize), Option<u64>> = (estimates.iter())
        .map(|e| ((e.path.as_str(), e.line, e.nth), e.ms))
        .collect();
    let places = places(&lines);
    let (found, strays) = assign(&lines, processes, &called);
    let mut programs: Vec<(Program, Vec<Span>)> = lines
        .iter()
        .zip(found)
        .enumerate()
        .map(|(i, ((script, line), here))| {
            let passed = || {
                // In the same script, a later line has run.
                lines
                    .iter()
                    .enumerate()
                    .skip(i + 1)
                    .any(|(_, (other, _))| other == script)
            };
            let state = if task.queued {
                Progress::NotStarted
            } else if !here.spans.is_empty() {
                if task.running && here.spans.iter().any(|s| s.1.is_none()) {
                    Progress::Running
                } else {
                    Progress::Done
                }
            } else if !task.started || sources[*script].state == Progress::Skipped {
                Progress::Skipped
            } else if line.name.is_none() || line.elsewhere || here.maybe {
                Progress::Unknown
            } else if task.running {
                if sources[*script].state == Progress::Done && passed() {
                    Progress::Unknown
                } else {
                    Progress::NotStarted
                }
            } else if task.gaps {
                Progress::Unknown
            } else {
                Progress::Skipped
            };
            let ran_ms =
                (!here.spans.is_empty()).then(|| graph::covered(here.spans.clone(), task.now));
            // A task added before these were kept has none to show.
            let estimate = expected.get(&(sources[*script].path, line.number, places[i]));
            let program = Program {
                expected_ms: estimate.copied().flatten(),
                expected_at_least: estimate == Some(&None),
                found: line.name.is_none() && !here.spans.is_empty(),
                script: *script,
                line: line.number,
                written: line.written.clone(),
                seen: here.seen,
                state,
                runs: here.spans.len() as u32,
                ran_ms,
                guessed: here.guessed,
                more: 0,
                calls: None,
                seen_only: false,
            };
            (program, here.spans)
        })
        .collect();
    // A script without a text has no lines to miss: what it ran is in `untold`.
    let strays = strays.into_iter().filter(|p| p.stray).filter_map(|p| {
        let script = p.under.unwrap_or(0);
        sources[script].text.is_some().then_some((script, p))
    });
    let untold = untold.iter().map(|(script, p)| (*script, p));
    programs.extend(seen(untold.chain(strays), task));
    // Stable, so that the lines of a script stay before what no line is.
    programs.sort_by_key(|p| p.0.script);
    fold(programs, task.now)
}

/// Leaves at most `SHOWN` boxes to each script: what runs, then what took the
/// longest, then what comes first. The others share the last box.
fn fold(programs: Vec<(Program, Vec<Span>)>, now: u64) -> Vec<Program> {
    let mut shown = Vec::new();
    // Those of one script stand together.
    for group in programs.chunk_by(|a, b| a.0.script == b.0.script) {
        let script = group[0].0.script;
        let mut here = group.to_vec();
        if here.len() <= SHOWN {
            shown.extend(here.into_iter().map(|p| p.0));
            continue;
        }
        let mut order: Vec<usize> = (0..here.len()).collect();
        order.sort_by_key(|&i| {
            let p = &here[i].0;
            let running = p.state != Progress::Running;
            (running, std::cmp::Reverse(p.ran_ms), i)
        });
        let kept: HashSet<usize> = order.into_iter().take(SHOWN - 1).collect();
        let mut at = 0;
        let mut folded = Vec::new();
        here.retain(|p| {
            let keep = kept.contains(&at);
            at += 1;
            if !keep {
                folded.push(p.clone());
            }
            keep
        });
        shown.extend(here.into_iter().map(|p| p.0));
        let state = folded[0].0.state;
        let state = if folded.iter().any(|p| p.0.state == Progress::Running) {
            Progress::Running
        } else if folded.iter().all(|p| p.0.state == state) {
            state
        } else {
            Progress::Unknown
        };
        let spans: Vec<Span> = folded.iter().flat_map(|p| p.1.clone()).collect();
        let known: Vec<u64> = folded.iter().filter_map(|p| p.0.expected_ms).collect();
        // One without any estimate leaves the sum short too.
        let short = folded.iter().any(|p| p.0.expected_ms.is_none());
        let estimated = !known.is_empty() || folded.iter().any(|p| p.0.expected_at_least);
        shown.push(Program {
            expected_ms: (!known.is_empty()).then(|| known.iter().sum()),
            expected_at_least: estimated && short,
            script,
            line: folded[0].0.line,
            written: format!("{} more programs", folded.len()),
            seen: None,
            state,
            runs: folded.iter().map(|p| p.0.runs).sum(),
            ran_ms: (!spans.is_empty()).then(|| graph::covered(spans, now)),
            guessed: folded.iter().any(|p| p.0.guessed),
            more: folded.len() as u32,
            calls: None,
            seen_only: folded.iter().all(|p| p.0.seen_only),
            found: false,
        });
    }
    shown
}

/// A box for each program that was seen to run and no text names, with all its
/// runs, each under its script.
fn seen<'a, 'b>(
    processes: impl Iterator<Item = (usize, &'b Ran<'a>)>,
    task: &Progressed,
) -> Vec<(Program, Vec<Span>)>
where
    'a: 'b,
{
    let mut programs: Vec<(Program, Vec<Span>)> = Vec::new();
    for (script, process) in processes {
        let mut words = command(process.command);
        if words.is_empty() {
            words.push(graph::program(process.name));
        }
        // The console of Windows is no program that a script runs.
        if words[0] == "conhost" {
            continue;
        }
        let written = written(&words, "");
        let found = programs
            .iter()
            .position(|(p, _)| p.script == script && p.written == written);
        let found = found.unwrap_or_else(|| {
            let program = Program {
                script,
                line: 0,
                written,
                seen: None,
                state: Progress::Done,
                runs: 0,
                ran_ms: None,
                guessed: false,
                more: 0,
                calls: None,
                expected_ms: None,
                expected_at_least: false,
                seen_only: true,
                found: false,
            };
            programs.push((program, Vec::new()));
            programs.len() - 1
        });
        let (program, spans) = &mut programs[found];
        spans.push(process.span);
        program.runs += 1;
        program.seen = Some(process.command.to_string()).filter(|c| !c.is_empty());
        program.ran_ms = Some(graph::covered(spans.clone(), task.now));
        if task.running && process.span.1.is_none() {
            program.state = Progress::Running;
        }
    }
    programs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Submission;

    #[test]
    fn a_quote_that_is_escaped_or_a_splat_starts_no_block_of_text() {
        let source = Source {
            path: "job.ps1",
            text: Some("zq `\"a; zr\nzs @x"),
            state: Progress::Done,
        };
        let ctx = script::context(&crate::model::Submission::default());
        let written: Vec<String> = read(&source, &ctx, &HashSet::new(), &mut HashSet::new())
            .into_iter()
            .map(|line| line.written)
            .collect();
        assert_eq!(written, ["zq \"a", "zr", "zs @x"]);
    }

    /// Each line as it is left for splitting, one after the other.
    fn cleaned(dialect: Dialect, lines: &[&str]) -> Vec<String> {
        let mut cleaner = Cleaner::new(dialect);
        lines.iter().map(|line| cleaner.line(line)).collect()
    }

    #[test]
    fn leaves_of_a_shell_line_what_runs() {
        for (line, left) in [
            (r#"a "x\"y" b"#, r#"a "x\"y" b"#),
            (r#"a 'x\' ; b"#, r#"a 'x\' ; b"#),
            (r#"a "x\"#, r#"a "x\$_""#),
            ("a x#y # z", "a x#y "),
            ("# z", ""),
            ("a `b` c", "a ;b; c"),
            ("(a b) c", "(a b) c"),
            ("((n++)) b", " b"),
            ("a; ((n++)) b", "a;  b"),
            ("a ((n))", "a ((n))"),
            ("[[ a && b ]] || c", " || c"),
            ("a; [[ x ]] b", "a;  b"),
            ("x=(a b) c", "x= c"),
            ("a (b)", "a (b)"),
            ("a [[x]]", "a [[x]]"),
            ("x=$((1+2)) c", "x=$_ c"),
            ("a $(b)", "a $(b)"),
            ("a 2>x", "a >x"),
            ("a1>x", "a1>x"),
            ("a >&1 b", "a >1 b"),
            ("a; b;; ((c))", "a; b;; "),
            ("case x in a) b; c ;; d) e ;; esac", "; b; c ;;; e ;; esac"),
            ("case $(u) in", "case $(u)"),
        ] {
            assert_eq!(cleaned(Dialect::Sh, &[line]), [left], "{line}");
        }
    }

    #[test]
    fn leaves_of_a_batch_line_what_runs() {
        for (line, left) in [
            ("a 'x' y", "a 'x' y"),
            ("a # b", "a # b"),
            ("a `b`", "a `b`"),
            ("echo a (b) c", "echo a  b  c"),
            ("echo (a) & b (c)", "echo  a  & b (c)"),
            ("if x (echo y) else z", "if x (echo y) else z"),
            ("for %%i in (a b) do tool %%i", " tool %%i"),
            ("x & for %%i in (a)   DO tool", "x & tool"),
            ("for %%i in (a)", ""),
            ("tool in (x)", "tool in (x)"),
            ("a; (b)", "a; (b)"),
            (r#"a "x"#, r#"a "x"#),
            (r#"echo "(a)""#, r#"echo "(a)""#),
            ("echo '(b)'", "echo ' b '"),
            ("echo a; (b)", "echo a;  b "),
            ("echo a { (b)", "echo a {  b "),
        ] {
            assert_eq!(cleaned(Dialect::Cmd, &[line]), [left], "{line}");
        }
    }

    #[test]
    fn leaves_of_a_powershell_line_what_runs() {
        for (line, left) in [
            (r#"a "x`"y" b"#, r#"a "x`"y" b"#),
            (r#""x`"y" | a"#, "$_ | a"),
            (r#"$n = "x" + 1"#, "$n = $_ + 1"),
            (r#"n = "x""#, r#"n = "x""#),
            (r#"$x "y""#, r#"$x "y""#),
            (r#"& "x y" z"#, r#"& "x y" z"#),
            (r#"{ "x" }"#, "{ $_ }"),
            ("a; 'x'", "a; $_"),
            ("a `b", "a `b"),
            ("& $a b", "& \u{2}a b"),
        ] {
            assert_eq!(cleaned(Dialect::PowerShell, &[line]), [left], "{line}");
        }
    }

    #[test]
    fn a_quoted_text_may_go_over_lines() {
        assert_eq!(
            cleaned(Dialect::Sh, &[r#"a "one"#, "two", r#"three" | b"#]),
            [r#"a "one$_""#, "", " | b"]
        );
        assert_eq!(
            cleaned(Dialect::PowerShell, &[r#""one"#, r#"two" | b"#]),
            ["$_", " | b"]
        );
        assert_eq!(
            cleaned(Dialect::Cmd, &[r#"a "one"#, "b"]),
            [r#"a "one"#, "b"]
        );
    }

    #[test]
    fn tells_how_much_an_argument_says() {
        let one = |text: &str, dialect| word(text, dialect, "f");
        let is = |text: &str| Word::Is(text.into());
        for (text, expected) in [
            ("%x%", Word::Any),
            ("!x!", Word::Any),
            ("%*", Word::Any),
            ("%~1", Word::Any),
            ("%%f", Word::Any),
            ("a%x%", Word::One),
            (r"%x%\bin", Word::One),
            ("!a!b", Word::One),
            ("%abc", Word::One),
            ("!bang", is("!bang")),
            ("*.txt", is("*.txt")),
            ("$x", is("$x")),
        ] {
            assert_eq!(one(text, Dialect::Cmd), expected, "{text}");
        }
        for (text, expected) in [
            ("@a_b", Word::Any),
            ("@", is("@")),
            ("@a-b", is("@a-b")),
            ("$y", Word::Any),
            ("x$y", Word::One),
            (TEXT, Word::One),
            ("%x%", is("%x%")),
            ("*.rs", is("*.rs")),
        ] {
            assert_eq!(one(text, Dialect::PowerShell), expected, "{text}");
        }
        for (text, expected) in [
            ("*.rs", Word::Any),
            ("a?", Word::Any),
            ("ab", is("ab")),
            ("$@", Word::Any),
            ("x$y", Word::One),
            ("%x%", is("%x%")),
        ] {
            assert_eq!(one(text, Dialect::Sh), expected, "{text}");
        }
    }

    /// The name of each program box of one script, `None` when not known.
    fn names_from(path: &str, text: &str) -> Vec<Option<String>> {
        let source = source(path, text);
        read(
            &source,
            &script::context(&Submission::default()),
            &HashSet::new(),
            &mut HashSet::new(),
        )
        .into_iter()
        .map(|line| line.name)
        .collect()
    }

    #[test]
    fn knows_which_program_a_line_names() {
        let named = |names: &[&str]| {
            names
                .iter()
                .map(|n| Some(n.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names_from("job.cmd", "a%b\ngo!\nplain\n"),
            named(&["a%b", "go!", "plain"])
        );
        assert_eq!(names_from("job.cmd", "%TOOL% x\n!TOOL! x\n"), [None, None]);
        assert_eq!(
            names_from("job.sh", "FOO=1 exec one\n%1\n$(two)\nthree%\n"),
            named(&["one", "two", "three%"])
        );
        assert_eq!(
            names_from("job.ps1", "Key = 'a'\ntotal += 1\n.Count\nfour\n"),
            named(&["four"])
        );
    }

    #[test]
    fn folders_may_be_written_with_either_separator() {
        let pattern = [Word::Is("a/b".into())];
        assert!(matches(&pattern, &[r"a\b".into()]));
    }

    #[test]
    fn takes_only_the_outer_quotes_off_a_batch_line() {
        assert_eq!(
            batch_file(r#"cmd /c ""x y\a.cmd" b ""#).unwrap(),
            [r"x y\a.cmd", "b"]
        );
        assert_eq!(
            batch_file(r#"cmd /c a.cmd "b c""#).unwrap(),
            ["a.cmd", "b c"]
        );
    }

    #[test]
    fn a_program_under_a_script_without_that_line_is_still_found() {
        let sources = [source("a.sh", "one\n"), source("b.sh", "make\n")];
        let under = Ran {
            under: Some(0),
            ..ran("make", 0, 1)
        };
        let programs = found(&sources, &[under], &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Skipped, 0), (Progress::Done, 1)]
        );
    }

    #[test]
    fn a_program_named_by_a_variable_is_unknown() {
        let sources = [source("job.sh", "\"$TOOL\" go\n")];
        let programs = found(&sources, &[], &ENDED);
        assert_eq!(states(&programs), [(Progress::Unknown, 0)]);
    }

    #[test]
    fn what_runs_is_shown_among_many() {
        let text: String = (0..30).map(|i| format!("tool{i}\n")).collect();
        let sources = [source("job.sh", &text)];
        let mut processes: Vec<Ran> = Vec::new();
        let names: Vec<String> = (0..25).map(|i| format!("tool{i}")).collect();
        processes.extend(names.iter().map(|name| ran(name, 0, 50)));
        processes.push(Ran {
            span: (60, None),
            ..ran("tool29", 0, 0)
        });
        let task = Progressed {
            running: true,
            now: 61,
            ..ENDED
        };
        let programs = found(&sources, &processes, &task);
        assert!(programs.iter().any(|p| p.written == "tool29"));
    }

    fn source<'a>(path: &'a str, text: &'a str) -> Source<'a> {
        Source {
            path,
            text: Some(text),
            state: Progress::Done,
        }
    }

    /// What each program box of one script says it runs.
    fn read_from(path: &str, text: &str) -> Vec<String> {
        let source = source(path, text);
        let names = functions(std::slice::from_ref(&source));
        read(
            &source,
            &script::context(&Submission::default()),
            &names,
            &mut HashSet::new(),
        )
        .into_iter()
        .map(|line| line.written)
        .collect()
    }

    fn ran(command: &str, start: u64, end: u64) -> Ran<'_> {
        Ran {
            name: command.split(' ').next().unwrap(),
            command,
            span: (start, Some(end)),
            under: None,
            stray: false,
            script: None,
        }
    }

    const ENDED: Progressed = Progressed {
        queued: false,
        running: false,
        started: true,
        gaps: false,
        now: 100,
    };

    fn found(sources: &[Source], processes: &[Ran], task: &Progressed) -> Vec<Program> {
        let ctx = script::context(&Submission::default());
        boxes(sources, &ctx, processes, &[], task, &[])
    }

    fn states(programs: &[Program]) -> Vec<(Progress, u32)> {
        programs.iter().map(|p| (p.state, p.runs)).collect()
    }

    #[test]
    fn a_line_with_a_variable_for_a_name_is_found_by_its_arguments() {
        let sources = [Source {
            path: "job.ps1",
            text: Some("zq -n 3\n& $tool -n 20\nzq -n 40"),
            state: Progress::Done,
        }];
        let found = found(&sources, &[ran("zq -n 20", 1, 2)], &ENDED);
        assert_eq!(
            states(&found),
            [
                (Progress::Skipped, 0),
                (Progress::Done, 1),
                (Progress::Skipped, 0)
            ]
        );
        assert!(found[1].found && found[1].guessed);
        assert!(!found[0].found && !found[2].found);
    }

    #[test]
    fn a_program_that_is_no_line_gets_a_box_only_as_a_program_of_its_own() {
        let sources = [Source {
            path: "job.ps1",
            text: Some("zq"),
            state: Progress::Done,
        }];
        let mut own = ran("other -x", 1, 2);
        own.stray = true;
        let found = found(&sources, &[own, ran("shell -x", 1, 2)], &ENDED);
        let written: Vec<&str> = found.iter().map(|p| p.written.as_str()).collect();
        assert_eq!(written, ["zq", "other -x"]);
        assert!(found[1].seen_only && found[1].line == 0);
    }

    #[test]
    fn a_process_of_a_script_is_a_line_only_where_the_script_is_not_named() {
        let text = "powershell -File $next\npowershell -Command Get-Date";
        let sources = [Source {
            path: "job.ps1",
            text: Some(text),
            state: Progress::Done,
        }];
        let mut child = ran("powershell -File a.ps1", 1, 2);
        child.script = Some("a.ps1".into());
        let found = found(&sources, &[child], &ENDED);
        assert_eq!(found[0].state, Progress::Done);
        assert_eq!(found[1].state, Progress::Skipped);
    }

    /// A line of a script with no name it is known by.
    fn open_line(args: &[Word]) -> Line {
        Line {
            number: 1,
            written: String::new(),
            name: None,
            args: args.to_vec(),
            elsewhere: false,
        }
    }

    /// Whether a process is given to a line, the first script's.
    fn given(line: Line, process: Ran) -> bool {
        let (found, _) = assign(&[(0, line)], &[process], &HashSet::new());
        !found[0].spans.is_empty()
    }

    #[test]
    fn a_line_without_a_name_takes_only_what_it_can_have_run() {
        let a = || Word::Is("-a".into());
        let run = || ran("zq -a", 1, 2);
        assert!(given(open_line(&[a()]), run()));
        let mut named = open_line(&[a()]);
        named.name = Some("other".into());
        assert!(!given(named, run()));
        let mut away = open_line(&[a()]);
        away.elsewhere = true;
        assert!(!given(away, run()));
        // With no argument of its own, anything could be it.
        assert!(!given(open_line(&[Word::One]), run()));
        assert!(!given(open_line(&[Word::Is("-b".into())]), run()));
        let mut under = run();
        under.under = Some(0);
        assert!(given(open_line(&[a()]), under));
        let mut under = run();
        under.under = Some(1);
        assert!(!given(open_line(&[a()]), under));
    }

    #[test]
    fn a_process_of_a_script_fits_only_a_line_that_leaves_something_open() {
        let line = |args: &[Word]| {
            let mut line = open_line(args);
            line.name = Some("zq".into());
            line
        };
        let a = || Word::Is("-a".into());
        let run = || {
            let mut run = ran("zq -a x.ps1", 1, 2);
            run.script = Some("x.ps1".into());
            run
        };
        assert!(given(line(&[a(), Word::One]), run()));
        assert!(!given(line(&[a(), Word::Is("x.ps1".into())]), run()));
        assert!(!given(line(&[Word::Is("-b".into()), Word::One]), run()));
    }

    #[test]
    fn only_a_line_without_a_name_that_ran_is_marked_as_found() {
        let sources = [Source {
            path: "job.ps1",
            text: Some("zq -x\n& $tool -y"),
            state: Progress::Done,
        }];
        let found = found(&sources, &[], &ENDED);
        assert!(found.iter().all(|p| !p.found));
    }

    #[test]
    fn a_batch_file_runs_programs() {
        let text = "@echo off\n\
                    setlocal\n\
                    set X=(1)\n\
                    echo building (release)\n\
                    cd/d sub\n\
                    cmake -B build\n\
                    if exist x (ninja -C build) else (ctest)\n\
                    for %%f in (a.txt b.txt) do tool %%f\n\
                    echo x && never-heard-of /q 2>nul\n\
                    %PYTHON% x.py\n\
                    \"%TOOLS%\\nasm.exe\" a.asm >&2\n\
                    :end\n\
                    goto :eof\n\
                    call other.cmd\n";
        assert_eq!(
            read_from("job.cmd", text),
            [
                "cmake -B build",
                "ninja -C build",
                "ctest",
                "tool %%f",
                "never-heard-of /q",
                "%PYTHON% x.py",
                if cfg!(windows) {
                    "%TOOLS%\\nasm.exe a.asm"
                } else {
                    "%TOOLS%/nasm.exe a.asm"
                },
            ]
        );
    }

    #[test]
    fn a_powershell_script_runs_programs() {
        let text = "param(\n  [string]$Name = (hostname),\n  $x\n)\n\
                    $ErrorActionPreference = 'Stop'\n\
                    $box = Join-Path ([IO.Path]::GetTempPath()) \"box-$PID\"\n\
                    $status = 1\n\
                    $env:HOME = \"$box\\home\"\n\
                    $list = @('a', 'b')\n\
                    'text'\n\
                    function Build { cargo build }\n\
                    Build\n\
                    if (-not ($args -match '^--(list|baseline)($|=)')) {\n\
                    \x20 git add --all\n\
                    \x20 $state = git write-tree\n\
                    \x20 $extra += '--timeout', '60'\n\
                    }\n\
                    cargo mutants --workspace @extra @args\n\
                    & $tool go\n\
                    & \"C:\\x y\\my-tool.exe\" go\n\
                    mkdir out\n\
                    Get-ChildItem | Where-Object { $_.Length -gt 0 }\n\
                    Format-Table\n\
                    git-lfs pull\n";
        assert_eq!(
            read_from("job.ps1", text),
            [
                "cargo build",
                "git add --all",
                "git write-tree",
                "cargo mutants --workspace @extra @args",
                "$tool go",
                if cfg!(windows) {
                    "\"C:\\x y\\my-tool.exe\" go"
                } else {
                    "\"C:/x y/my-tool.exe\" go"
                },
                "git-lfs pull",
            ]
        );
    }

    #[test]
    fn a_shell_script_runs_programs() {
        let text = "#!/bin/sh\n\
                    set -e\n\
                    extra=(--baseline skip)\n\
                    n=$((n + 1))\n\
                    ((n++))\n\
                    [[ -n $x && -n $y ]] || exit 1\n\
                    build() {\n  make -j4\n}\n\
                    build\n\
                    case \" $* \" in\n\
                    \x20 *\" -t \"* | *\" --timeout\"[\\ =]*) ;;\n\
                    \x20 b) cmake . ;;\n\
                    \x20 *) ctest ;;\n\
                    esac\n\
                    case $x in a) ninja ;; esac\n\
                    case $(uname) in\n\
                    \x20 Darwin) x=1 ;;\n\
                    esac\n\
                    echo \"one\n two\"\n\
                    state=`git write-tree`\n\
                    \"$CARGO\" build\n\
                    cargo mutants ${extra[@]+\"${extra[@]}\"} \"$@\" 2>&1 | tee log\n\
                    mkdir -p target\n\
                    readonly x\n";
        assert_eq!(
            read_from("job.sh", text),
            [
                "make -j4",
                "cmake .",
                "ctest",
                "ninja",
                "uname",
                "git write-tree",
                "$CARGO build",
                "cargo mutants ${extra[@]+${extra[@]}} $@",
                "tee log",
                "mkdir -p target",
            ]
        );
    }

    #[test]
    fn a_variable_stands_for_what_was_there() {
        let sources = [source(
            "job.ps1",
            "cargo mutants --in=$dir @extra @args\ncargo test $name\n",
        )];
        let processes = [
            ran("cargo mutants --in=x -j 4", 10, 20),
            ran("cargo test one", 20, 50),
            ran("cargo test one two", 50, 60),
        ];
        let programs = found(&sources, &processes, &ENDED);
        // A variable may hold several words, or none.
        assert_eq!(
            states(&programs),
            [(Progress::Done, 1), (Progress::Done, 2)]
        );
        assert_eq!(programs[0].ran_ms, Some(10));
        assert_eq!(
            programs[0].seen.as_deref(),
            Some("cargo mutants --in=x -j 4")
        );
        assert!(!programs[0].guessed);
        // With other arguments than the line can give, it cannot be told.
        let other = [ran("cargo build", 10, 20)];
        let programs = found(&sources, &other, &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Unknown, 0), (Progress::Unknown, 0)]
        );
    }

    #[test]
    fn a_line_that_says_little_is_guessed() {
        let sources = [source("job.sh", "tool \"$@\"\n")];
        let programs = found(&sources, &[ran("tool a b", 0, 1)], &ENDED);
        assert_eq!(states(&programs), [(Progress::Done, 1)]);
        assert!(programs[0].guessed);
    }

    #[test]
    fn equal_lines_take_their_turns() {
        let sources = [source("job.sh", "make\nmake\n")];
        let programs = found(&sources, &[ran("make", 0, 1)], &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Done, 1), (Progress::Skipped, 0)]
        );
        assert!(programs[0].guessed);
        let processes = [ran("make", 0, 1), ran("make", 1, 3), ran("make", 3, 6)];
        let programs = found(&sources, &processes, &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Done, 1), (Progress::Done, 2)]
        );
        assert_eq!(programs[1].ran_ms, Some(5));
    }

    #[test]
    fn scripts_with_the_same_line_need_to_be_told_apart() {
        let sources = [source("a.sh", "make\n"), source("b.sh", "make\n")];
        let programs = found(&sources, &[ran("make", 0, 1)], &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Unknown, 0), (Progress::Unknown, 0)]
        );
        let under = Ran {
            under: Some(1),
            ..ran("make", 0, 1)
        };
        let programs = found(&sources, &[under], &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Skipped, 0), (Progress::Done, 1)]
        );
    }

    #[test]
    fn what_has_not_run_depends_on_the_task() {
        let text = "one\ntwo\nthree\n";
        let task = |queued, running, started, gaps| Progressed {
            queued,
            running,
            started,
            gaps,
            now: 30,
        };
        let state = |source_state, processes: &[Ran], task: &Progressed| {
            let sources = [Source {
                state: source_state,
                ..source("job.sh", text)
            }];
            let programs = found(&sources, processes, task);
            programs.iter().map(|p| p.state).collect::<Vec<_>>()
        };
        use Progress::{Done, NotStarted, Running, Skipped, Unknown};
        let two = [Ran {
            span: (10, None),
            ..ran("two", 0, 0)
        }];
        assert_eq!(
            state(Done, &[], &task(true, false, false, true)),
            [NotStarted; 3]
        );
        assert_eq!(
            state(Done, &[], &task(false, false, false, true)),
            [Skipped; 3]
        );
        assert_eq!(
            state(Skipped, &[], &task(false, true, true, false)),
            [Skipped; 3]
        );
        assert_eq!(
            state(Done, &two, &task(false, true, true, false)),
            [Unknown, Running, NotStarted]
        );
        assert_eq!(
            state(Running, &two, &task(false, true, true, false)),
            [NotStarted, Running, NotStarted]
        );
        assert_eq!(
            state(Done, &[], &task(false, false, true, true)),
            [Unknown; 3]
        );
        let ended = [ran("two", 10, 20)];
        assert_eq!(
            state(Done, &ended, &task(false, true, true, false)),
            [Unknown, Done, NotStarted]
        );
    }

    #[test]
    fn a_batch_file_of_a_program_counts_as_the_program() {
        let sources = [source("job.ps1", "npm install\n")];
        let shim = Ran {
            name: "cmd.exe",
            ..ran(
                r#"C:\Windows\cmd.exe /d /s /c ""C:\Program Files\nodejs\npm.cmd" install""#,
                0,
                1,
            )
        };
        let programs = found(&sources, &[shim], &ENDED);
        assert_eq!(states(&programs), [(Progress::Done, 1)]);
        assert_eq!(command("cmd /c echo x"), ["cmd", "/c", "echo", "x"]);
    }

    #[test]
    fn a_process_that_could_not_be_read_leaves_it_unknown() {
        let sources = [source("job.sh", "make all\nninja\n")];
        let unread = Ran {
            name: "make",
            ..ran("", 0, 1)
        };
        let programs = found(&sources, &[unread], &ENDED);
        assert_eq!(
            states(&programs),
            [(Progress::Unknown, 0), (Progress::Skipped, 0)]
        );
    }

    #[test]
    fn the_shared_box_adds_up_what_was_expected() {
        let text: String = (0..30).map(|i| format!("tool{i}\n")).collect();
        let sources = [source("job.sh", &text)];
        let shared = |ms: fn(usize) -> Option<u64>| {
            let estimates: Vec<ProgramEstimate> = (1..=30)
                .map(|line| ProgramEstimate {
                    path: "job.sh".into(),
                    line,
                    nth: 0,
                    ms: ms(line),
                })
                .collect();
            let ctx = script::context(&Submission::default());
            let programs = boxes(&sources, &ctx, &[], &[], &ENDED, &estimates);
            let rest = &programs[SHOWN - 1];
            (rest.expected_ms, rest.expected_at_least)
        };
        assert_eq!(shared(|_| Some(2)), (Some(22), false));
        assert_eq!(shared(|line| (line != 30).then_some(2)), (Some(20), true));
        assert_eq!(shared(|_| None), (None, true));
        let without = found(&sources, &[], &ENDED);
        let rest = &without[SHOWN - 1];
        assert_eq!((rest.expected_ms, rest.expected_at_least), (None, false));
    }

    #[test]
    fn many_programs_share_the_last_box() {
        let text: String = (0..30).map(|i| format!("tool{i}\n")).collect();
        let sources = [source("job.sh", &text), source("b.sh", "make\n")];
        let processes = [ran("tool29", 0, 5), ran("tool28", 5, 7)];
        let programs = found(&sources, &processes, &ENDED);
        assert_eq!(programs.len(), SHOWN + 1);
        // Those that ran are kept, and all stay in the order of their lines.
        assert!(programs[..SHOWN - 1].is_sorted_by_key(|p| p.line));
        assert!(programs.iter().any(|p| p.written == "tool29"));
        assert!(programs.iter().any(|p| p.written == "tool28"));
        let rest = &programs[SHOWN - 1];
        assert_eq!(rest.more, 30 - (SHOWN as u32 - 1));
        assert_eq!(rest.written, "11 more programs");
        assert_eq!(
            (rest.state, rest.runs, rest.ran_ms),
            (Progress::Skipped, 0, None)
        );
        assert_eq!(programs[SHOWN].written, "make");

        let text: String = (0..SHOWN).map(|i| format!("tool{i}\n")).collect();
        let programs = found(&[source("job.sh", &text)], &[], &ENDED);
        assert_eq!(programs.len(), SHOWN);
        assert!(programs.iter().all(|p| p.more == 0));
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Cleaner, Word, matches};
    use crate::script::Dialect;

    const PIECES: &[&str] = &[
        "a", "echo ", "for ", "in ", "case ", "esac", "param", " ", "\n", "\"", "'", "`", "\\",
        "#", "$", "(", ")", "((", "[[", "]]", "{", "}", "&", "|", ";", ";;", "<", ">", "1", "=",
    ];

    proptest! {
        #[test]
        fn any_script_is_cleaned(text in crate::testing::text(PIECES)) {
            for dialect in [Dialect::Cmd, Dialect::PowerShell, Dialect::Sh] {
                let mut cleaner = Cleaner::new(dialect);
                for line in text.lines() {
                    cleaner.line(line);
                }
            }
        }

        /// Whatever stood where a variable is, the line still fits.
        #[test]
        fn a_line_fits_what_it_can_have_run(
            parts in proptest::collection::vec(
                ("[a-c]{0,2}", proptest::collection::vec("[a-c]{0,2}", 0..3), 0..3u8),
                0..6,
            ),
        ) {
            let mut pattern = Vec::new();
            let mut args = Vec::new();
            for (text, given, kind) in parts {
                match kind {
                    0 => {
                        args.push(text.clone());
                        pattern.push(Word::Is(text));
                    }
                    1 => {
                        args.push(text);
                        pattern.push(Word::One);
                    }
                    _ => {
                        args.extend(given);
                        pattern.push(Word::Any);
                    }
                }
            }
            prop_assert!(matches(&pattern, &args));
            // One argument more than a line without open ends can take.
            if !pattern.contains(&Word::Any) {
                args.push("d".into());
                prop_assert!(!matches(&pattern, &args));
            }
        }
    }
}
