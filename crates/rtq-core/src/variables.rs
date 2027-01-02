//! The variables that `rtq` and the scripts it reads change or use, with each
//! change in the order it is made.
//!
//! The scripts are read and never run, so the order is that of their text: a
//! line in a branch that is not taken counts too. What processes do by
//! themselves is left out.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::calls;
use crate::lookup::FileCopy;
use crate::model::{Asked, HIDDEN, Spec, is_secret_name};
use crate::platform::{SHELL_DIALECT, name_key};
use crate::script::{Dialect, Script};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Variable {
    pub name: String,
    /// In the order they are made.
    pub changes: Vec<Change>,
    /// Where scripts use it, one entry for each script.
    pub used: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Change {
    /// The `rtq` option or env file, the command, or the script and line.
    pub place: String,
    pub what: What,
    /// As it is written there; hidden if the variable holds a secret.
    pub value: Option<String>,
    /// Made by a script run as its own process, so its caller never sees it.
    pub own_process: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    Set,
    /// `+=` and the like.
    Add,
    /// A folder put in front of a list of folders.
    Prepend,
    /// `set /p`: the value is the text of the prompt.
    Ask,
    Remove,
}

/// The language of a script, as far as variables go.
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

impl Syntax {
    fn of(path: &str) -> Option<Syntax> {
        let file = file_name(path);
        let (_, extension) = file.rsplit_once('.')?;
        match extension.to_ascii_lowercase().as_str() {
            "cmd" | "bat" => Some(Syntax::Cmd),
            "sh" | "bash" => Some(Syntax::Sh),
            "ps1" => Some(Syntax::PowerShell),
            "py" => Some(Syntax::Python),
            "js" => Some(Syntax::JavaScript),
            _ => None,
        }
    }
}

/// One change written on a line of a script.
struct Assignment<'a> {
    /// A part of the line, so that it is not taken for a use as well.
    name: &'a str,
    what: What,
    value: Option<&'a str>,
    /// A plain `NAME=value` of `sh` stays in the shell, unless the variable
    /// is one of the environment.
    local: bool,
}

fn assignment<'a>(name: &'a str, what: What, value: Option<&'a str>) -> Assignment<'a> {
    Assignment {
        name,
        what,
        value,
        local: false,
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or_default()
}

/// What the scripts say, in the order of their text.
#[derive(Default)]
struct Scripts {
    changes: Vec<(String, Change, bool)>,
    /// The lines that use each name in each script, and whether the name can
    /// only be one of the environment.
    used: Vec<(String, String, usize, bool)>,
    /// Names that `sh` scripts export.
    exported: HashSet<String>,
}

impl Scripts {
    /// A `--shell` line is a script of one line, which may run another.
    fn command(&mut self, line: &str, mut script: Option<&Script>) {
        // As the line is run.
        let (syntax, parts) = match SHELL_DIALECT {
            Dialect::Cmd => (Syntax::Cmd, cmd_commands(line)),
            _ => (Syntax::Sh, split_outside(line, &[';', '&', '|'])),
        };
        // What the script changes comes where the line runs it.
        let at = script.and_then(|script| runner(&parts, &script.path));
        for (i, part) in parts.iter().enumerate() {
            self.line(part, syntax, "the command", 0, false);
            if at == Some(i)
                && let Some(script) = script.take()
            {
                self.read(script, runs_apart(part, &script.path, SHELL_DIALECT));
            }
        }
        if let Some(script) = script {
            self.read(script, false);
        }
    }

    fn read(&mut self, script: &Script, own_process: bool) {
        let file = file_name(&script.path);
        let mut calls: Vec<&Script> = script.calls.iter().collect();
        if let (Some(text), Some(syntax)) = (&script.text, Syntax::of(&script.path)) {
            for (at, line) in text.lines().enumerate() {
                let number = at + 1;
                self.line(line, syntax, file, number, own_process);
                // What a called script changes comes where it is called.
                calls.retain(|call| {
                    let here = call.line == Some(number);
                    if here {
                        self.read(call, own_process || call.own_process);
                    }
                    !here
                });
            }
        }
        // Copies kept before the line of a call was recorded.
        for call in calls {
            self.read(call, own_process || call.own_process);
        }
    }

    fn line(&mut self, line: &str, syntax: Syntax, file: &str, number: usize, own_process: bool) {
        let mut assignments = match syntax {
            Syntax::Cmd => cmd_assignments(line),
            Syntax::Sh => sh_assignments(line, &mut self.exported),
            Syntax::PowerShell => powershell_assignments(line),
            Syntax::Python => python_assignments(line),
            Syntax::JavaScript => javascript_assignments(line),
        };
        // Each kind of change was looked for on its own.
        assignments.sort_by_key(|a| a.name.as_ptr());
        let targets: HashSet<*const u8> = assignments.iter().map(|a| a.name.as_ptr()).collect();
        // Only these may be other things than variables of the environment.
        let certain = !matches!(syntax, Syntax::Cmd | Syntax::Sh);
        for name in names_in(line, syntax) {
            if !targets.contains(&name.as_ptr()) {
                self.used.push((name.into(), file.into(), number, certain));
            }
        }
        for a in assignments {
            let change = Change {
                place: match number {
                    0 => file.into(),
                    _ => format!("{file}, line {number}"),
                },
                what: a.what,
                value: a.value.map(str::to_string),
                own_process,
            };
            self.changes.push((a.name.into(), change, a.local));
        }
    }
}

/// Which of the commands of a line names this script.
fn runner(commands: &[&str], path: &str) -> Option<usize> {
    let file = file_name(path).to_ascii_lowercase();
    // A batch file can be named without its extension.
    let stem = file
        .rsplit_once('.')
        .map_or(file.as_str(), |(stem, _)| stem);
    let named = |name: &str| {
        commands.iter().position(|command| {
            command
                .to_ascii_lowercase()
                .split([' ', '\t', '"', '\'', '/', '\\'])
                .any(|word| word == name)
        })
    };
    named(&file).or_else(|| named(stem))
}

/// Whether a command of a `--shell` line gives the script a process of its own.
fn runs_apart(command: &str, path: &str, dialect: Dialect) -> bool {
    let statements = calls::statements(command, dialect);
    let Some(words) = statements.first() else {
        return false;
    };
    let first = words[0].trim_start_matches('@').to_ascii_lowercase();
    if dialect == Dialect::Sh {
        return !matches!(first.as_str(), "." | "source");
    }
    // Without `call` too, a batch file runs in the `cmd` that runs the line.
    let batch = Syntax::of(path) == Some(Syntax::Cmd);
    !(batch && (first == "call" || runner(&[&first], path).is_some()))
}

/// The changes that `rtq` itself made, before any script ran.
fn rtq_changes(spec: &Spec, env_file: Option<&FileCopy>) -> Vec<(String, Change)> {
    let change = |place: &str, what, value: &str| Change {
        place: place.into(),
        what,
        value: Some(value.into()),
        own_process: false,
    };
    let mut changes = Vec::new();
    if let Some(file) = env_file {
        let place = format!("env file {}", file_name(&file.path));
        // `rtq` wrote these lines itself, with the values as they are.
        for line in file.text.lines() {
            let (line, what) = match line.strip_prefix("prepend ") {
                Some(rest) => (rest, What::Prepend),
                None => (line, What::Set),
            };
            if let Some((name, value)) = line.split_once('=') {
                changes.push((name.to_string(), change(&place, what, value)));
            }
        }
    }
    for (option, assignment) in spec.rtq_options.iter().flatten() {
        if matches!(option.as_str(), "env" | "secret-env")
            && let Some((name, value)) = assignment.split_once('=')
        {
            let place = format!("--{option}");
            changes.push((name.to_string(), change(&place, What::Set, value)));
        }
    }
    // What none of these name was taken over by `resubmit`, or the task was
    // added before its options were recorded.
    let named: HashSet<String> = changes.iter().map(|(name, _)| name_key(name)).collect();
    let earlier = match spec.resubmit_of {
        Some(id) => format!("from task #{id}"),
        None => "--env or an env file".into(),
    };
    let mut taken_over = Vec::new();
    for (name, folder) in &spec.prepended {
        if !named.contains(&name_key(name)) {
            taken_over.push((name.clone(), change(&earlier, What::Prepend, folder)));
        }
    }
    for (name, value) in &spec.set_env {
        if !named.contains(&name_key(name)) {
            taken_over.push((name.clone(), change(&earlier, What::Set, value)));
        }
    }
    taken_over.append(&mut changes);
    taken_over
}

/// The variables that `rtq` or a script changes or uses, by name.
pub fn variables(
    asked: &impl Asked,
    env_file: Option<&FileCopy>,
    script: Option<&Script>,
) -> Vec<Variable> {
    let spec = asked.spec();
    let mut scripts = Scripts::default();
    if spec.shell {
        scripts.command(&spec.command_line(), script);
    } else if let Some(script) = script {
        scripts.read(script, false);
    }
    // The task's own spelling of a name wins over that of a script.
    let environment = asked.environment();
    let own: HashMap<String, &str> = environment
        .iter()
        .map(|(name, _)| (name_key(name), name.as_str()))
        .collect();
    let exported: HashSet<String> = scripts.exported.iter().map(|n| name_key(n)).collect();

    let mut found: BTreeMap<String, Variable> = BTreeMap::new();
    let entry = |found: &mut BTreeMap<String, Variable>, name: &str, change: Change| {
        let key = name_key(name);
        let spelled = own.get(&key).copied().unwrap_or(name);
        let variable = found.entry(key).or_insert_with(|| Variable {
            name: spelled.into(),
            changes: Vec::new(),
            used: Vec::new(),
        });
        variable.changes.push(change);
    };
    for (name, change) in rtq_changes(spec, env_file) {
        entry(&mut found, &name, change);
    }
    for (name, change, local) in scripts.changes {
        let key = name_key(&name);
        if !local || own.contains_key(&key) || exported.contains(&key) {
            entry(&mut found, &name, change);
        }
    }

    let mut used: BTreeMap<String, (String, BTreeMap<String, BTreeSet<usize>>)> = BTreeMap::new();
    let mut files = Vec::new();
    for (name, file, line, certain) in scripts.used {
        let key = name_key(&name);
        if !(certain || own.contains_key(&key) || found.contains_key(&key)) {
            continue;
        }
        if !files.contains(&file) {
            files.push(file.clone());
        }
        let spelled = own.get(&key).map_or(name, |name| name.to_string());
        let (_, places) = used.entry(key).or_insert((spelled, BTreeMap::new()));
        places.entry(file).or_default().insert(line);
    }
    for (key, (name, mut places)) in used {
        let variable = found.entry(key).or_insert_with(|| Variable {
            name,
            changes: Vec::new(),
            used: Vec::new(),
        });
        for file in &files {
            if let Some(lines) = places.remove(file) {
                // The command is one line, which needs no number.
                if lines.contains(&0) {
                    variable.used.push(file.clone());
                    continue;
                }
                let word = if lines.len() == 1 { "line" } else { "lines" };
                let lines: Vec<String> = lines.iter().map(usize::to_string).collect();
                variable
                    .used
                    .push(format!("{file}, {word} {}", lines.join(", ")));
            }
        }
    }

    let hidden: HashSet<String> = spec
        .set_env
        .iter()
        .filter(|(_, value)| *value == HIDDEN)
        .map(|(name, _)| name_key(name))
        .collect();
    for (key, variable) in &mut found {
        let secret = is_secret_name(&variable.name)
            || hidden.contains(key)
            || variable
                .changes
                .iter()
                .any(|c| c.value.as_deref() == Some(HIDDEN));
        if secret {
            for change in &mut variable.changes {
                if let Some(value) = &mut change.value {
                    *value = HIDDEN.into();
                }
            }
        }
    }
    found.into_values().collect()
}

/// The length of the name that `text` starts with.
fn word(text: &str) -> usize {
    text.find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(text.len())
}

/// Splits a line at the marks in `at` that are neither quoted nor within
/// brackets. A closing bracket that was never opened ends a part too.
fn split_outside<'a>(line: &'a str, at: &[char]) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let (mut start, mut depth, mut quote) = (0, 0u32, None);
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        let mut ends = false;
        match (c, quote) {
            (_, Some(q)) if c == q => quote = None,
            ('\\' | '`', _) if quote != Some('\'') && at.contains(&';') => escaped = true,
            (_, Some(_)) => {}
            ('"' | '\'', None) => quote = Some(c),
            ('(' | '{', None) => depth += 1,
            (')' | '}', None) if depth > 0 => depth -= 1,
            (')' | '}', None) => ends = true,
            _ => ends = depth == 0 && at.contains(&c),
        }
        if ends {
            parts.push(&line[start..i]);
            start = i + c.len_utf8();
        }
    }
    parts.push(&line[start..]);
    parts
}

/// The commands of one line of a batch file.
fn cmd_commands(line: &str) -> Vec<&str> {
    let mut commands = Vec::new();
    let (mut start, mut depth, mut quoted, mut escaped) = (0, 0u32, false, false);
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        let ends = match c {
            '"' => {
                quoted = !quoted;
                false
            }
            _ if quoted => false,
            '^' => {
                escaped = true;
                false
            }
            '&' | '|' => true,
            // A block opens where a command could: elsewhere, as in
            // `Program Files (x86)`, it is text.
            '(' => {
                let before = line[start..i].trim().trim_start_matches('@');
                let lower = before.to_ascii_lowercase();
                let opens = before.is_empty()
                    || lower == "else"
                    || lower.ends_with(" do")
                    || (lower.starts_with("if ") && !lower.contains(" set "))
                    || (lower.starts_with("for ") && lower.ends_with(" in"));
                depth += u32::from(opens);
                opens
            }
            ')' if depth > 0 => {
                depth -= 1;
                true
            }
            _ => false,
        };
        if ends {
            commands.push(&line[start..i]);
            start = i + 1;
        }
    }
    commands.push(&line[start..]);
    commands
}

/// The `set` commands of a line of a batch file.
fn cmd_assignments(line: &str) -> Vec<Assignment<'_>> {
    let mut found = Vec::new();
    for command in cmd_commands(line) {
        let mut command = command.trim_start_matches([' ', '\t', '@']);
        // Lowercasing ASCII keeps every position.
        let mut lower = command.to_ascii_lowercase();
        for leading in ["else ", "do "] {
            if lower.starts_with(leading) {
                command = command[leading.len()..].trim_start_matches([' ', '\t', '@']);
                lower = command.to_ascii_lowercase();
            }
        }
        if lower.starts_with("if ") || lower.starts_with("for ") {
            let Some(at) = lower.find(" set ") else {
                continue;
            };
            command = &command[at + 1..];
            lower = command.to_ascii_lowercase();
        }
        let Some(rest) = lower.strip_prefix("set") else {
            continue;
        };
        if !rest.starts_with([' ', '\t', '"', '/']) {
            continue;
        }
        let mut rest = command[3..].trim_start();
        let mut switch = ' ';
        if let Some(after) = rest.strip_prefix('/') {
            switch = after.chars().next().unwrap_or(' ').to_ascii_lowercase();
            rest = after.get(1..).unwrap_or_default().trim_start();
        }
        // In `set "A=b" rest`, what follows the last quote is dropped.
        let rest = match rest.strip_prefix('"') {
            Some(inner) => inner.rfind('"').map_or(inner, |end| &inner[..end]),
            None => rest,
        };
        let Some((name, value)) = rest.split_once('=') else {
            continue;
        };
        let mut what = if switch == 'p' { What::Ask } else { What::Set };
        let mut name = name.trim();
        if switch == 'a' {
            let trimmed = name.trim_end_matches(['+', '-', '*', '/', '%', '&', '^', '|', '<', '>']);
            if trimmed.len() < name.len() {
                what = What::Add;
                name = trimmed.trim_end();
            }
        }
        if name.is_empty() || name.contains(['%', '!']) {
            continue;
        }
        let value = value.trim_end();
        found.push(match (what, value) {
            (What::Set, "") => assignment(name, What::Remove, None),
            _ => assignment(name, what, Some(value)),
        });
    }
    found
}

/// The words of one command of `sh`, as written.
fn sh_words(command: &str) -> Vec<&str> {
    let words = split_outside(command, &[' ', '\t']);
    let words = words.into_iter().filter(|w| !w.is_empty());
    words.take_while(|w| !w.starts_with('#')).collect()
}

/// `NAME=value` or `NAME+=value`.
fn sh_assignment(written: &str) -> Option<Assignment<'_>> {
    let end = word(written);
    let (name, rest) = written.split_at(end);
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    match rest.strip_prefix("+=") {
        Some(value) => Some(assignment(name, What::Add, Some(value))),
        None => Some(assignment(name, What::Set, Some(rest.strip_prefix('=')?))),
    }
}

/// The changes of a line of `sh`; `exported` is given the names that it makes
/// part of the environment.
fn sh_assignments<'a>(line: &'a str, exported: &mut HashSet<String>) -> Vec<Assignment<'a>> {
    let mut found = Vec::new();
    for command in split_outside(line, &[';', '&', '|']) {
        let command = command.trim_start_matches([' ', '\t', '(', '{', '!']);
        let mut words = sh_words(command).into_iter().peekable();
        while words
            .next_if(|w| ["then", "do", "else", "elif", "if", "while"].contains(w))
            .is_some()
        {}
        match words.peek() {
            Some(&("export" | "readonly" | "declare" | "typeset")) => {
                let export = words.next() == Some("export");
                let export = words.next_if(|w| *w == "-x").is_some() || export;
                for word in words.filter(|w| !w.starts_with('-')) {
                    let change = sh_assignment(word);
                    if export {
                        let name = change.as_ref().map_or(word, |c| c.name);
                        exported.insert(name.to_string());
                    }
                    found.extend(change);
                }
            }
            Some(&"unset") => {
                let names = words.skip(1).filter(|w| !w.starts_with('-'));
                found.extend(names.map(|name| Assignment {
                    local: true,
                    ..assignment(name, What::Remove, None)
                }));
            }
            _ => {
                let mut leading = Vec::new();
                while let Some(change) = words.peek().and_then(|w| sh_assignment(w)) {
                    leading.push(change);
                    words.next();
                }
                // Before a command it is part of that command's environment.
                let local = words.peek().is_none();
                found.extend(leading.into_iter().map(|c| Assignment { local, ..c }));
            }
        }
    }
    found
}

/// The quoted text that `text` starts with, and what follows it.
fn quoted(text: &str) -> Option<(&str, &str)> {
    let mut chars = text.chars();
    let quote @ ('"' | '\'') = chars.next()? else {
        return None;
    };
    chars.as_str().split_once(quote)
}

/// The value that follows a `=` or `+=`, up to the end of its statement.
fn assigned<'a>(name: &'a str, after: &'a str) -> Option<Assignment<'a>> {
    let after = after.trim_start();
    let (what, value) = if let Some(value) = after.strip_prefix("+=") {
        (What::Add, value)
    } else {
        let value = ["??=", "||=", "="]
            .iter()
            .find_map(|mark| after.strip_prefix(mark))?;
        // A comparison.
        if value.starts_with(['=', '>']) {
            return None;
        }
        (What::Set, value)
    };
    let value = split_outside(value, &[';']).first().copied().unwrap_or("");
    Some(assignment(name, what, Some(value.trim())))
}

fn powershell_assignments(line: &str) -> Vec<Assignment<'_>> {
    let lower = line.to_ascii_lowercase();
    let mut found = Vec::new();
    for name in names_in(line, Syntax::PowerShell) {
        let at = name.as_ptr() as usize - line.as_ptr() as usize;
        let after = &line[at + name.len()..];
        found.extend(assigned(name, after.strip_prefix('}').unwrap_or(after)));
    }
    for (at, call) in lower.match_indices("setenvironmentvariable(") {
        let rest = line[at + call.len()..].trim_start();
        if let Some((name, rest)) = quoted(rest)
            && let Some(rest) = rest.trim_start().strip_prefix(',')
        {
            let value = split_outside(rest, &[',']).first().copied().unwrap_or("");
            found.push(assignment(name, What::Set, Some(value.trim())));
        }
    }
    for command in split_outside(line, &[';', '|']) {
        let mut words = command.split_whitespace();
        let first = words.next().unwrap_or_default().to_ascii_lowercase();
        if !["remove-item", "ri", "rm", "del"].contains(&first.as_str()) {
            continue;
        }
        for word in words {
            let word = word.trim_matches(['"', '\'']);
            if word.to_ascii_lowercase().starts_with("env:") {
                let name = word[4..].trim_start_matches('\\');
                if !name.is_empty() {
                    found.push(assignment(name, What::Remove, None));
                }
            }
        }
    }
    found
}

fn python_assignments(line: &str) -> Vec<Assignment<'_>> {
    let mut found = Vec::new();
    for (at, call) in line.match_indices("environ[") {
        let Some((name, rest)) = quoted(&line[at + call.len()..]) else {
            continue;
        };
        let before = line[..at].trim_end_matches("os.").trim_end();
        if before.ends_with("del") {
            found.push(assignment(name, What::Remove, None));
        } else if let Some(rest) = rest.strip_prefix(']') {
            found.extend(assigned(name, rest));
        }
    }
    for (call, what) in [
        ("environ.pop(", What::Remove),
        ("unsetenv(", What::Remove),
        ("putenv(", What::Set),
        ("environ.setdefault(", What::Set),
    ] {
        for (at, _) in line.match_indices(call) {
            let Some((name, rest)) = quoted(&line[at + call.len()..]) else {
                continue;
            };
            let value = rest.trim_start().strip_prefix(',').and_then(|rest| {
                let value = split_outside(rest, &[',']).first().copied()?;
                Some(value.trim())
            });
            let value = value.filter(|_| what == What::Set);
            found.push(assignment(name, what, value));
        }
    }
    found
}

fn javascript_assignments(line: &str) -> Vec<Assignment<'_>> {
    let mut found = Vec::new();
    for name in names_in(line, Syntax::JavaScript) {
        let at = name.as_ptr() as usize - line.as_ptr() as usize;
        let Some(start) = line[..at].rfind("process.env") else {
            continue;
        };
        let after = &line[at + name.len()..];
        // Past the `']` of `process.env['NAME']`.
        let after = after.trim_start_matches(['"', '\'', ']']);
        if line[..start].trim_end().ends_with("delete") {
            found.push(assignment(name, What::Remove, None));
        } else {
            found.extend(assigned(name, after));
        }
    }
    found
}

/// What may be variable names in a line. In `cmd` and `sh` much of this is not.
fn names_in(text: &str, syntax: Syntax) -> Vec<&str> {
    let mut names = Vec::new();
    let mut take = |name| {
        let name: &str = name;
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
            for (at, test) in text.to_ascii_lowercase().match_indices("if defined ") {
                let rest = &text[at + test.len()..];
                take(rest.split_whitespace().next().unwrap_or_default());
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
            for (at, call) in lower.match_indices("getenvironmentvariable(") {
                if let Some((name, _)) = quoted(text[at + call.len()..].trim_start()) {
                    take(name);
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
                    if let Some((name, _)) = quoted(&text[at + call.len()..]) {
                        take(name);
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

    /// Each change of each line, as `NAME what value`.
    fn changes(syntax: Syntax, text: &str) -> Vec<String> {
        let mut scripts = Scripts::default();
        for line in text.lines() {
            scripts.line(line, syntax, "x", 1, false);
        }
        let shown = |(name, c, _): (String, Change, bool)| {
            let value = c.value.map(|v| format!(" {v}")).unwrap_or_default();
            format!("{name} {:?}{value}", c.what)
        };
        scripts.changes.into_iter().map(shown).collect()
    }

    #[test]
    fn finds_the_changes_in_a_batch_file() {
        let text = "set ONE=a b\r\n@SET \"TWO=c & d\" & set /a THREE+=1\r\n\
                    if not defined FOUR (set FOUR=4) else set FIVE=C:\\Program Files (x86)\\x\r\n\
                    for %%i in (a b) do set SIX=%%i\r\nset /p SEVEN=Name? \r\nset EIGHT=\r\n\
                    echo set NO=1\r\nrem set NO=2\r\nset NO\r\nsetlocal";
        assert_eq!(
            changes(Syntax::Cmd, text),
            [
                "ONE Set a b",
                "TWO Set c & d",
                "THREE Add 1",
                "FOUR Set 4",
                "FIVE Set C:\\Program Files (x86)\\x",
                "SIX Set %%i",
                "SEVEN Ask Name?",
                "EIGHT Remove",
            ]
        );
    }

    #[test]
    fn finds_the_changes_in_each_other_language() {
        assert_eq!(
            changes(
                Syntax::Sh,
                "export ONE=\"a; b\" TWO=$(date +%s)\nif x; then THREE+=:y; fi\n\
                 FOUR=4 make; unset FIVE\necho NO=1 \"$SIX\" # SEVEN=7"
            ),
            [
                "ONE Set \"a; b\"",
                "TWO Set $(date +%s)",
                "THREE Add :y",
                "FOUR Set 4",
                "FIVE Remove",
            ]
        );
        assert_eq!(
            changes(
                Syntax::PowerShell,
                "$env:ONE = 'a;b'; ${Env:TWO} += \";c\"\nif ($env:NO -eq 1) { $env:THREE=3 }\n\
                 [Environment]::SetEnvironmentVariable('FOUR', 'd')\nRemove-Item Env:\\FIVE\n\
                 $NO = $env:NO"
            ),
            [
                "ONE Set 'a;b'",
                "TWO Add \";c\"",
                "THREE Set 3",
                "FOUR Set 'd'",
                "FIVE Remove",
            ]
        );
        assert_eq!(
            changes(
                Syntax::Python,
                "os.environ[\"ONE\"] = 'a'\nif os.environ['NO'] == 'x':\ndel os.environ['TWO']\n\
                 os.environ.pop('THREE', None)\nos.putenv('FOUR', 'd')"
            ),
            ["ONE Set 'a'", "TWO Remove", "THREE Remove", "FOUR Set 'd'",]
        );
        assert_eq!(
            changes(
                Syntax::JavaScript,
                "process.env.ONE = 'a'; process.env['TWO'] ||= 'b';\n\
                 if (process.env.NO === 'x') delete process.env.THREE;"
            ),
            ["ONE Set 'a'", "TWO Set 'b'", "THREE Remove"]
        );
    }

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

    fn shown(variable: &Variable) -> String {
        let changes = variable.changes.iter().map(|c| {
            let value = c.value.as_deref().unwrap_or("-");
            let own = if c.own_process { " (own)" } else { "" };
            format!("{:?} {value} @ {}{own}", c.what, c.place)
        });
        let used = variable.used.iter().map(|u| format!("used {u}"));
        let all: Vec<String> = changes.chain(used).collect();
        format!("{}: {}", variable.name, all.join("; "))
    }

    #[test]
    fn lists_changes_in_the_order_they_are_made() {
        let env = ["MODE", "INHERITED", "UNUSED", "API_TOKEN"]
            .map(|n| (n.into(), "v".into()))
            .into();
        let spec = Spec {
            set_env: [("MODE".into(), "cli".into())].into(),
            rtq_options: Some(vec![("env".into(), "MODE=cli".into())]),
            ..Spec::default()
        };
        let spec = crate::testing::with_env(spec, env);
        let env_file = FileCopy {
            path: "p/.rtq.env".into(),
            text: "MODE=file\nprepend PATH=bin\n".into(),
        };
        let mut shared = script("b.cmd", "set MODE=called\r\nset API_TOKEN=abc", Vec::new());
        shared.line = Some(2);
        let mut alone = script("c.cmd", "set MODE=alone", Vec::new());
        (alone.line, alone.own_process) = (Some(3), true);
        let root = script(
            "a.cmd",
            "set MODE=first %INHERITED% %%i\r\ncall b.cmd\r\ncmd /c c.cmd\r\n\
             set MODE=last\r\necho %MODE% %NOT_THERE%",
            vec![shared, alone],
        );
        let listed: Vec<String> = variables(&spec, Some(&env_file), Some(&root))
            .iter()
            .map(shown)
            .collect();
        assert_eq!(
            listed,
            [
                "API_TOKEN: Set **** @ b.cmd, line 2",
                "INHERITED: used a.cmd, line 1",
                "MODE: Set file @ env file .rtq.env; Set cli @ --env; \
                 Set first %INHERITED% %%i @ a.cmd, line 1; Set called @ b.cmd, line 1; \
                 Set alone @ c.cmd, line 1 (own); Set last @ a.cmd, line 4; \
                 used a.cmd, line 5",
                "PATH: Prepend bin @ env file .rtq.env",
            ]
        );
    }

    #[test]
    fn a_shell_line_is_read_around_the_script_it_runs() {
        let (line, name, text) = if cfg!(windows) {
            (
                "set MODE=before && build.cmd %MODE% && set MODE=after",
                "build.cmd",
                "set MODE=inside",
            )
        } else {
            (
                "export MODE=before && . ./build.sh $MODE && export MODE=after",
                "build.sh",
                "export MODE=inside",
            )
        };
        let spec = Spec {
            command: vec![line.into()],
            shell: true,
            ..Spec::default()
        };
        let root = script(name, text, Vec::new());
        let listed: Vec<String> = variables(
            &crate::model::Submission::from(spec.clone()),
            None,
            Some(&root),
        )
        .iter()
        .map(shown)
        .collect();
        assert_eq!(
            listed,
            [format!(
                "MODE: Set before @ the command; Set inside @ {name}, line 1; \
                 Set after @ the command; used the command"
            )]
        );
    }

    #[test]
    fn a_plain_assignment_of_sh_counts_for_the_environment_only() {
        let env = [("HOME".into(), "v".into())].into();
        let spec = crate::testing::with_env(Spec::default(), env);
        let root = script(
            "a.sh",
            "LOCAL=1\necho $LOCAL\nHOME=/tmp\nLATER=2\nexport LATER",
            Vec::new(),
        );
        let names: Vec<String> = variables(&spec, None, Some(&root))
            .into_iter()
            .map(|v| v.name)
            .collect();
        assert_eq!(names, ["HOME", "LATER"]);
    }

    #[test]
    fn each_kind_of_script_is_read_in_its_own_language() {
        for (path, text) in [
            ("a.cmd", "set ONE=1"),
            ("a.BAT", "set ONE=1"),
            ("a.sh", "export ONE=1"),
            ("a.bash", "export ONE=1"),
            ("a.ps1", "$env:ONE = 1"),
            ("a.py", "os.environ['ONE'] = '1'"),
            ("a.js", "process.env.ONE = 1"),
        ] {
            let mut scripts = Scripts::default();
            scripts.read(&script(path, text, Vec::new()), false);
            let names: Vec<&str> = scripts.changes.iter().map(|c| c.0.as_str()).collect();
            assert_eq!(names, ["ONE"], "{path}");
        }
    }

    #[test]
    fn a_called_script_is_read_at_the_line_that_calls_it() {
        let mut called = script("b.cmd", "set B=1", Vec::new());
        called.line = Some(3);
        // Kept before the line of a call was recorded.
        let mut unplaced = script("c.cmd", "set C=1", Vec::new());
        unplaced.own_process = true;
        let root = script(
            "a.cmd",
            "set FIRST=1\nset SECOND=1\ncall b.cmd\nset LAST=1",
            vec![unplaced, called],
        );
        let mut scripts = Scripts::default();
        scripts.read(&root, false);
        let read: Vec<(&str, bool)> = scripts
            .changes
            .iter()
            .map(|(name, change, _)| (name.as_str(), change.own_process))
            .collect();
        assert_eq!(
            read,
            [
                ("FIRST", false),
                ("SECOND", false),
                ("B", false),
                ("LAST", false),
                ("C", true),
            ]
        );
    }

    #[test]
    fn the_command_that_names_a_script_is_the_one_that_runs_it() {
        let commands = ["echo a", "echo b", "call \"dir\\Build.cmd\" x"];
        assert_eq!(runner(&commands, "p/build.cmd"), Some(2));
        assert_eq!(runner(&["echo a", "build"], "build.cmd"), Some(1));
        assert_eq!(runner(&["build.cmd", "b"], "build.cmd"), Some(0));
        assert_eq!(runner(&commands, "other.cmd"), None);
    }

    #[test]
    fn a_script_runs_apart_unless_its_shell_reads_it() {
        for (command, path, dialect, apart) in [
            ("build.cmd x", "build.cmd", Dialect::Cmd, false),
            ("@call tools\\other.cmd", "build.cmd", Dialect::Cmd, false),
            ("cmd /c build.cmd", "build.cmd", Dialect::Cmd, true),
            ("call build.ps1", "build.ps1", Dialect::Cmd, true),
            (". ./build.sh", "build.sh", Dialect::Sh, false),
            ("source build.sh", "build.sh", Dialect::Sh, false),
            ("./build.sh", "build.sh", Dialect::Sh, true),
        ] {
            assert_eq!(runs_apart(command, path, dialect), apart, "{command}");
        }
    }

    #[test]
    fn what_rtq_took_over_is_listed_unless_an_option_names_it() {
        let spec = Spec {
            prepended: [("PATH".into(), "bin".into()), ("LIB".into(), "lib".into())].into(),
            rtq_options: Some(vec![("env".into(), "LIB=new".into())]),
            resubmit_of: Some(7),
            ..Spec::default()
        };
        let listed: Vec<String> =
            variables(&crate::model::Submission::from(spec.clone()), None, None)
                .iter()
                .map(shown)
                .collect();
        assert_eq!(
            listed,
            ["LIB: Set new @ --env", "PATH: Prepend bin @ from task #7"]
        );
    }

    #[test]
    fn a_value_hidden_once_is_hidden_in_every_change() {
        let spec = Spec {
            set_env: [("KEPT".into(), HIDDEN.into())].into(),
            rtq_options: Some(vec![("env".into(), "KEPT=plain".into())]),
            ..Spec::default()
        };
        let listed: Vec<String> =
            variables(&crate::model::Submission::from(spec.clone()), None, None)
                .iter()
                .map(shown)
                .collect();
        assert_eq!(listed, ["KEPT: Set **** @ --env"]);
    }

    #[test]
    fn a_line_is_split_only_where_a_mark_is_neither_escaped_nor_enclosed() {
        for (line, mark, parts) in [
            (r"a\;b;c", ';', &[r"a\;b", "c"][..]),
            // Nothing is escaped between single quotes.
            (r"'a\';b", ';', &[r"'a\'", "b"]),
            // A backslash before an argument's comma is part of a path.
            (r"a\,b", ',', &[r"a\", "b"]),
            ("(a);b", ';', &["(a)", "b"]),
        ] {
            assert_eq!(split_outside(line, &[mark]), parts, "{line}");
        }
    }

    #[test]
    fn a_batch_line_is_split_where_a_command_could_start() {
        for (line, commands) in [
            ("a^&b", &["a^&b"][..]),
            ("(a)", &["", "a", ""]),
            ("else (a)", &["else ", "a", ""]),
            ("if x==y (a)", &["if x==y ", "a", ""]),
            ("for %i in %x% do (a)", &["for %i in %x% do ", "a", ""]),
            ("echo (a)", &["echo (a)"]),
            ("log in (a)", &["log in (a)"]),
        ] {
            assert_eq!(cmd_commands(line), commands, "{line}");
        }
    }

    #[test]
    fn a_set_is_read_after_a_condition_and_only_with_a_plain_name() {
        assert_eq!(
            changes(
                Syntax::Cmd,
                "if x==y set A=1\nfor %%i in %x% do set B=2\nset /a C=3\nset %D%=4"
            ),
            ["A Set 1", "B Set 2", "C Set 3"]
        );
    }

    #[test]
    fn a_name_of_sh_is_not_empty_and_starts_with_no_digit() {
        assert!(changes(Syntax::Sh, "1A=2\n=3").is_empty());
    }

    #[test]
    fn unsetting_a_variable_of_the_shell_alone_is_not_listed() {
        let root = script("a.sh", "unset GONE", Vec::new());
        assert!(
            variables(
                &crate::model::Submission::from(Spec::default()),
                None,
                Some(&root)
            )
            .is_empty()
        );
    }

    #[test]
    fn finds_a_name_that_follows_a_test_or_a_call() {
        for (syntax, text) in [
            (Syntax::Cmd, "if defined NAME echo"),
            (Syntax::Sh, "echo $NAME"),
            (
                Syntax::PowerShell,
                "[Environment]::GetEnvironmentVariable('NAME')",
            ),
        ] {
            assert_eq!(names_in(text, syntax), ["NAME"], "{text}");
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Scripts, Syntax, names_in};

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
        "set ",
        "/a ",
        "if ",
        " do ",
        "(",
        ")",
        "&",
        "|",
        ";",
        "\\",
        "^",
        "`",
        "+=",
        "export ",
        "unset ",
        "del ",
        "delete ",
        "Remove-Item ",
        "SetEnvironmentVariable(",
        "environ.pop(",
        "putenv(",
        ",",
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
                let mut scripts = Scripts::default();
                for line in text.lines() {
                    scripts.line(line, syntax, "x", 1, false);
                }
            }
        }
    }
}
