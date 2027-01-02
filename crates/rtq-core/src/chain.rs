//! The commands of a line such as `cargo clippy && cargo test`, for the graph.
//! Only `&&` joins boxes: it is what says that a command ran because the one
//! before it succeeded. A pipeline is one command. A line joined in another way
//! is named, so that the page can say why it has no graph.

use std::collections::HashSet;
use std::path::Path;

use crate::calls;
use crate::graph::{self, Graph, Node, Progress, Span};
use crate::model::{Asked, Spec, State, Task};
use crate::platform::SHELL_DIALECT;
use crate::processes::Tree;
use crate::programs::{self, Line, Program, Progressed, Ran, Source, Word};
use crate::script::{self, Ctx, Dialect, Script};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    /// At least two commands, as they are written.
    Steps(Vec<String>),
    /// Several commands that no graph is drawn for, with why.
    Unsupported(&'static str),
}

macro_rules! why {
    ($what:literal) => {
        concat!(
            "rtq draws a graph for commands that are joined with && only, and this line ",
            $what,
            "."
        )
    };
}

/// The chain that a task's command is, if it is several commands.
pub(crate) fn of_task(spec: &Spec) -> Option<(Parsed, Dialect)> {
    let (line, dialect) = line(spec)?;
    Some((parse(&line, dialect)?, dialect))
}

/// The line that a shell is given, if the command is one for a shell.
fn line(spec: &Spec) -> Option<(String, Dialect)> {
    if spec.shell {
        return Some((spec.command_line(), SHELL_DIALECT));
    }
    let (first, rest) = spec.command.split_first()?;
    let name = first.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "cmd" => {
            let at = rest.iter().position(|a| a.eq_ignore_ascii_case("/c"))?;
            Some((rest[at + 1..].join(" "), Dialect::Cmd))
        }
        "sh" | "bash" | "dash" => {
            let at = rest
                .iter()
                .position(|a| a.starts_with('-') && !a.starts_with("--") && a.ends_with('c'))?;
            Some((rest.get(at + 1)?.clone(), Dialect::Sh))
        }
        _ => None,
    }
}

/// What a shell makes of a line, as far as the graph needs it.
struct Scanned {
    /// The text between each `&&`.
    steps: Vec<String>,
    /// What else joins commands in the line, if anything does.
    other: Option<&'static str>,
    /// Whether some command is a pipeline.
    piped: bool,
    /// A `cmd` line has a pipe between single quotes, which quote nothing there.
    pipe_in_quotes: bool,
}

/// Reads a line up to each `&&` that is not inside quotes or parentheses.
fn scan(line: &str, dialect: Dialect) -> Scanned {
    let cmd = dialect == Dialect::Cmd;
    let mut chars = line.chars().peekable();
    let mut steps = vec![String::new()];
    let mut other = None;
    let mut piped = false;
    // What looks like a text in single quotes to whoever writes a `cmd` line:
    // whether one is open, and has had a pipe.
    let mut single: Option<bool> = None;
    let mut pipe_in_quotes = false;
    let mut quote = None;
    let mut depth = 0usize;
    while let (Some(c), Some(step)) = (chars.next(), steps.last_mut()) {
        let next = chars.peek().copied();
        let escape = if cmd {
            c == '^' && quote.is_none()
        } else {
            c == '\\' && quote != Some('\'')
        };
        if escape {
            step.push(c);
            step.extend(chars.next());
            continue;
        }
        if let Some(open) = quote {
            step.push(c);
            if c == open {
                quote = None;
            }
            continue;
        }
        match c {
            '"' => quote = Some(c),
            '\'' | '`' if !cmd => quote = Some(c),
            // An apostrophe inside a word opens and closes nothing.
            '\'' => {
                let starts = step.chars().last().is_none_or(char::is_whitespace);
                let ends = next.is_none_or(|n| n.is_whitespace() || "&|)".contains(n));
                match single {
                    None if starts => single = Some(false),
                    Some(pipe) if ends => {
                        pipe_in_quotes |= pipe;
                        single = None;
                    }
                    _ => {}
                }
            }
            '#' if !cmd && step.chars().last().is_none_or(char::is_whitespace) => break,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            // Part of a redirection, as in `2>&1` and `&>file`.
            '&' if step.ends_with(['>', '<']) || (!cmd && next == Some('>')) => {}
            '&' if depth == 0 && next == Some('&') => {
                chars.next();
                steps.push(String::new());
                continue;
            }
            '|' if step.ends_with('>') => {}
            '|' if depth == 0 && next == Some('|') => {
                other.get_or_insert(why!("has ||"));
                chars.next();
                step.push(c);
            }
            '|' if depth == 0 => {
                piped = true;
                single = single.map(|_| true);
                // `|&` of `sh` pipes the errors too.
                if !cmd && next == Some('&') {
                    step.push(c);
                    step.extend(chars.next());
                    continue;
                }
            }
            '&' if depth == 0 => {
                other.get_or_insert(why!("has a single &"));
            }
            ';' if depth == 0 && !cmd => {
                other.get_or_insert(why!("has ;"));
            }
            '\n' if depth == 0 => {
                other.get_or_insert(why!("has several lines"));
            }
            _ => {}
        }
        step.push(c);
    }
    Scanned {
        steps: steps.iter().map(|s| s.trim().to_string()).collect(),
        other,
        piped,
        pipe_in_quotes,
    }
}

/// Splits a line into the commands that `&&` joins. `None` for a line with one
/// command only.
pub(crate) fn parse(line: &str, dialect: Dialect) -> Option<Parsed> {
    let Scanned { steps, other, .. } = scan(line, dialect);
    if let Some(why) = other {
        return Some(Parsed::Unsupported(why));
    }
    if steps.len() < 2 || steps.iter().any(String::is_empty) {
        return None;
    }
    let block = steps.iter().any(|step| {
        let first = step.split_whitespace().next().unwrap_or_default();
        step.starts_with(['(', '{'])
            || ["if", "for", "while", "case"].contains(&first.trim_start_matches('@'))
    });
    Some(if block {
        Parsed::Unsupported(why!("groups commands or has a block"))
    } else {
        Parsed::Steps(steps)
    })
}

/// What to tell whoever wrote a command that does not do what it looks to do.
pub(crate) fn warning(spec: &Spec) -> Option<&'static str> {
    let (line, dialect) = line(spec)?;
    (dialect == Dialect::Cmd && scan(&line, dialect).pipe_in_quotes).then_some(
        "cmd does not quote with ', so a | between single quotes is a pipe. Use double quotes.",
    )
}

/// The one command of a task that is neither a chain nor runs a script, as the
/// script that the page shows for it.
pub(crate) fn one(spec: &Spec) -> Script {
    let (line, dialect) = line(spec).unwrap_or_else(|| (spec.command_line(), SHELL_DIALECT));
    Script {
        path: path(spec, dialect),
        text: Some(line.trim().to_string()),
        note: None,
        as_now: false,
        calls: Vec::new(),
        line: None,
        again: Vec::new(),
        own_process: false,
    }
}

/// The graph of such a task. The command is the task, so nothing about it has to
/// be told from the processes.
pub(crate) fn one_box(task: &Task, tree: Option<&Tree>, now: u64) -> Graph {
    let script = one(&task.spec);
    let state = match task.state() {
        State::Queued => Progress::NotStarted,
        State::Running => Progress::Running,
        _ if task.started_ms().is_some() => Progress::Done,
        _ => Progress::Skipped,
    };
    let ran_ms = task
        .started_ms()
        .map(|start| task.finished_ms().unwrap_or(now).saturating_sub(start));
    let runs = u32::from(task.started_ms().is_some());
    let node = Node {
        state,
        runs,
        ran_ms,
        ..graph::node(&script.path)
    };
    let command = Program {
        script: 0,
        line: 1,
        written: script.text.unwrap_or_default(),
        seen: tree
            .and_then(|t| t.processes.first())
            .map(|p| p.command.clone()),
        state,
        runs,
        ran_ms,
        guessed: false,
        more: 0,
        calls: None,
        expected_ms: None,
        expected_at_least: false,
        seen_only: false,
        found: false,
    };
    Graph {
        nodes: vec![node],
        edges: Vec::new(),
        programs: vec![command],
        chain: true,
        note: None,
    }
}

/// Where the script that stands for a command line is said to be.
fn path(spec: &Spec, dialect: Dialect) -> String {
    let name = match dialect {
        Dialect::Cmd => "chain.cmd",
        _ => "chain.sh",
    };
    Path::new(&spec.cwd).join(name).display().to_string()
}

/// One command of a chain.
pub(crate) struct Step {
    written: String,
    /// The programs it runs, several for a pipeline; none for one that the
    /// shell carries out itself.
    lines: Vec<Line>,
    /// The script it calls, by the name that the graph knows it by.
    script: Option<String>,
    /// It may end the shell, after which nothing is run.
    exits: bool,
}

/// The chain as a script with one command to each line, which calls the scripts
/// that the commands name, and what each command is. The scripts are taken from
/// the copy kept when the task started; without one they are read from disk
/// only while `live`, as later they may hold something else.
pub(crate) fn read(
    asked: &impl Asked,
    commands: &[String],
    dialect: Dialect,
    kept: Option<Script>,
    live: bool,
) -> (Script, Vec<Step>) {
    let path = path(asked.spec(), dialect);
    let mut ctx = script::context(asked);
    let mut calls = Vec::new();
    let mut steps = Vec::new();
    for written in commands {
        let words = calls::statements(written, dialect).into_iter().next();
        let words = words.unwrap_or_default();
        let first = words.first().map_or("", |w| w.trim_start_matches('@'));
        let target = script::in_words(&words, dialect, &ctx);
        let script = target.map(|target| {
            let name = match &target.file {
                Ok(file) => file.display().to_string(),
                Err(_) => target.word.clone(),
            };
            let from_kept = kept.iter().flat_map(|k| &k.calls).find(|c| c.path == name);
            calls.push(match (from_kept, target.file) {
                (Some(copy), _) => {
                    // Kept as it was read, which was as the file then was.
                    let mut copy = copy.clone();
                    copy.keep();
                    copy
                }
                (None, Ok(file)) if live => {
                    let mut ctx = ctx.clone();
                    ctx.moved = target.moved;
                    calls::tree(&file, ctx, true)
                }
                _ => Script {
                    path: name.clone(),
                    text: None,
                    note: Some("No copy of the script was kept for this task.".into()),
                    as_now: false,
                    calls: Vec::new(),
                    line: None,
                    again: Vec::new(),
                    own_process: false,
                },
            });
            name
        });
        let source = Source {
            path: &path,
            text: Some(written),
            state: Progress::Unknown,
        };
        let lines = match script {
            Some(_) => Vec::new(),
            None => {
                let mut lines = programs::read(&source, &ctx, &HashSet::new(), &mut HashSet::new());
                if !scan(written, dialect).piped {
                    lines.truncate(1);
                }
                lines
            }
        };
        steps.push(Step {
            written: written.clone(),
            lines,
            script,
            exits: first.eq_ignore_ascii_case("exit"),
        });
        ctx.moved |= script::changes_folder(first);
    }
    let script = Script {
        path,
        text: Some(commands.join("\n")),
        note: None,
        as_now: false,
        calls,
        line: None,
        again: Vec::new(),
        own_process: false,
    };
    (script, steps)
}

/// What was seen of one command.
#[derive(Default)]
struct Found {
    spans: Vec<Span>,
    seen: Option<String>,
    guessed: bool,
}

/// Whether a process can be what a line runs.
fn fits(line: &Line, words: &[String], name: &str) -> bool {
    !line.elsewhere
        && line.name.as_deref() == Some(name)
        && !words.is_empty()
        && programs::matches(&line.args, &words[1..])
}

/// Gives each process of the shell to the command that it is taken to be, and
/// takes those out of `ran`. The commands run one after another, so a process is
/// never one that stands before the last that was seen.
fn assign(steps: &[Step], sources: &[Source], ctx: &Ctx, ran: &mut Vec<Ran>) -> Vec<Found> {
    let mut found: Vec<Found> = steps.iter().map(|_| Found::default()).collect();
    // The lines of each script, which may run in the same shell as the chain.
    let mut inside: Vec<(usize, Line, bool)> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let called = sources.iter().filter(|s| {
            step.script
                .as_ref()
                .is_some_and(|name| graph::key(name) == graph::key(s.path))
        });
        for source in called {
            let lines = programs::read(source, ctx, &HashSet::new(), &mut HashSet::new());
            inside.extend(lines.into_iter().map(|line| (i, line, false)));
        }
    }
    // The programs of each command that a process has been given to.
    let mut taken: Vec<Vec<bool>> = steps.iter().map(|s| vec![false; s.lines.len()]).collect();
    let mut last = 0;
    ran.retain(|process| {
        if process.under.is_some() {
            return true;
        }
        let words = programs::command(process.command);
        let name = words
            .first()
            .cloned()
            .unwrap_or_else(|| graph::program(process.name));
        let is = |i: &usize| steps[*i].lines.iter().any(|l| fits(l, &words, &name));
        let free = (last..steps.len()).find_map(|i| {
            let mut lines = steps[i].lines.iter().zip(&taken[i]);
            let line = lines.position(|(l, taken)| !taken && fits(l, &words, &name))?;
            Some((i, line))
        });
        let Some((at, line)) = free else {
            return true;
        };
        // What a script before it runs is that script's first.
        let script = inside.iter_mut().find(|(i, line, taken)| {
            !*taken && (last..at).contains(i) && fits(line, &words, &name)
        });
        if let Some((_, _, taken)) = script {
            *taken = true;
            return true;
        }
        let alike = (0..steps.len()).filter(is).count();
        let args = &steps[at].lines[line].args;
        let open = args.iter().all(|w| !matches!(w, Word::Is(_))) && !args.is_empty();
        taken[at][line] = true;
        found[at].spans.push(process.span);
        found[at].seen = Some(process.command.to_string());
        found[at].guessed |= alike > 1 || open;
        last = at;
        false
    });
    found
}

/// A box for each command of the chain. As they are joined with `&&`, a command
/// that was seen says that all before it ran and succeeded.
pub(crate) fn boxes(
    steps: &[Step],
    nodes: &mut [Node],
    sources: &[Source],
    ctx: &Ctx,
    ran: &mut Vec<Ran>,
    task: &Progressed,
    succeeded: bool,
) -> Vec<Program> {
    let found = assign(steps, sources, ctx, ran);
    // The node of each command that calls a script, and whether that node shows
    // this call: one that ran once stands for the first command that calls it.
    let mut calls = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let node = step.script.as_ref().and_then(|name| {
            let key = graph::key(name);
            (1..nodes.len()).find(|&n| graph::key(&nodes[n].path) == key)
        });
        let earlier = steps[..i]
            .iter()
            .filter(|s| s.script == step.script)
            .count();
        let shows = node.is_some_and(|n| {
            nodes[n].ran_ms.is_some() && (earlier == 0 || nodes[n].runs as usize > earlier)
        });
        calls.push((node, shows));
    }
    let seen: Vec<bool> = (0..steps.len())
        .map(|i| !found[i].spans.is_empty() || calls[i].1)
        .collect();
    let live = |i: usize| {
        found[i].spans.iter().any(|s| s.1.is_none())
            || calls[i]
                .0
                .is_some_and(|n| calls[i].1 && nodes[n].state == Progress::Running)
    };
    // Whether it would be noticed if it ran.
    let observable = |i: usize| match (steps[i].lines.as_slice(), calls[i].0) {
        (lines @ [_, ..], _) => lines.iter().any(|l| l.name.is_some() && !l.elsewhere),
        ([], Some(n)) => nodes[n].state != Progress::Unknown,
        _ => false,
    };
    let reached = (0..steps.len()).rev().find(|&i| seen[i]);
    let next = reached.map_or(0, |i| i + 1);
    let any_live = (0..steps.len()).any(live);
    // After a failure: the first command that would have been seen had it run.
    // The first of all always runs, so it says nothing about itself.
    let missed = (next.max(1)..steps.len()).find(|&i| observable(i));
    let exit = steps.iter().position(|s| s.exits);
    let states: Vec<Progress> = (0..steps.len())
        .map(|i| {
            if task.queued {
                Progress::NotStarted
            } else if !task.started {
                Progress::Skipped
            } else if reached.is_some_and(|r| i < r) {
                Progress::Done
            } else if seen[i] {
                if task.running && live(i) {
                    Progress::Running
                } else {
                    Progress::Done
                }
            } else if exit.is_some_and(|e| i > e) {
                Progress::Unknown
            } else if task.running {
                // One that cannot be seen may be running, and so may those
                // after it, up to one that would be seen.
                if any_live || (next..=i).any(observable) {
                    Progress::NotStarted
                } else {
                    Progress::Unknown
                }
            } else if succeeded {
                Progress::Done
            } else if !task.gaps && missed.is_some_and(|m| i >= m) {
                Progress::Skipped
            } else {
                Progress::Unknown
            }
        })
        .collect();
    let mut boxes = Vec::new();
    for (i, (step, here)) in steps.iter().zip(found).enumerate() {
        let (node, shows) = calls[i];
        let mut program = Program {
            expected_ms: None,
            expected_at_least: false,
            seen_only: false,
            found: false,
            script: 0,
            line: i + 1,
            written: step.written.clone(),
            seen: here.seen,
            state: states[i],
            // The programs of a pipeline are one run of it.
            runs: u32::from(!here.spans.is_empty()),
            ran_ms: (!here.spans.is_empty()).then(|| graph::covered(here.spans, task.now)),
            guessed: here.guessed,
            more: 0,
            calls: node,
        };
        if let Some(n) = node {
            if shows {
                program.runs = 1;
                program.ran_ms = nodes[n].ran_ms;
                program.guessed = nodes[n].guessed;
            } else if nodes[n].ran_ms.is_none() {
                // The order of the chain says more than the processes do.
                nodes[n].state = states[i];
            }
        }
        boxes.push(program);
    }
    boxes
}

#[cfg(test)]
mod tests {
    use super::Progress::{Done, NotStarted, Running, Skipped, Unknown};
    use super::*;
    use crate::graph::Graph;
    use crate::model::State;
    use crate::model::Submission;
    use crate::processes::{Entry, Tree};
    use crate::testing::Folder;

    fn steps(line: &str, dialect: Dialect) -> Vec<String> {
        match parse(line, dialect) {
            Some(Parsed::Steps(steps)) => steps,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn splits_only_where_the_shell_does() {
        assert_eq!(
            steps("a \"x && y\" 2>&1 && b ^&^& c", Dialect::Cmd),
            ["a \"x && y\" 2>&1", "b ^&^& c"]
        );
        assert_eq!(
            steps("a 'x && y' \\&\\& z && echo $(b && c) &>log", Dialect::Sh),
            ["a 'x && y' \\&\\& z", "echo $(b && c) &>log"]
        );
    }

    #[test]
    fn says_why_a_line_has_no_boxes() {
        for (line, dialect) in [
            ("a || b", Dialect::Cmd),
            ("a && b || c", Dialect::Cmd),
            ("a & b", Dialect::Cmd),
            ("a; b", Dialect::Sh),
            ("(a) && b", Dialect::Cmd),
            ("if exist x a && b", Dialect::Cmd),
        ] {
            assert!(
                matches!(parse(line, dialect), Some(Parsed::Unsupported(_))),
                "{line}"
            );
        }
        for (line, dialect) in [
            ("cargo test", Dialect::Cmd),
            ("a 2>&1", Dialect::Cmd),
            ("echo 'a && b'", Dialect::Sh),
            ("a # && b", Dialect::Sh),
            ("a &&", Dialect::Cmd),
        ] {
            assert_eq!(parse(line, dialect), None, "{line}");
        }
    }

    #[test]
    fn finds_the_line_a_shell_is_given() {
        let spec = |command: &[&str], shell| Spec {
            command: command.iter().map(|w| w.to_string()).collect(),
            shell,
            ..Spec::default()
        };
        for given in [
            spec(&["cmd", "/c", "a && b"], false),
            spec(&["cmd.exe", "/d", "/C", "a", "&&", "b"], false),
            spec(&["/bin/sh", "-ec", "a && b"], false),
            spec(&["a && b"], true),
        ] {
            let found = of_task(&given).map(|(parsed, _)| parsed);
            let expected = Parsed::Steps(vec!["a".into(), "b".into()]);
            assert_eq!(found, Some(expected), "{:?}", given.command);
        }
        assert_eq!(of_task(&spec(&["cargo", "a && b"], false)), None);
    }

    #[test]
    fn a_hash_or_a_separator_counts_only_where_the_shell_reads_it() {
        for (line, dialect) in [
            ("a#x && b", Dialect::Sh),
            ("a # && b", Dialect::Cmd),
            ("a; b && c", Dialect::Cmd),
            ("echo $(a | b; c & d) && e", Dialect::Sh),
            ("echo $(a\nb) && c", Dialect::Sh),
            ("a >| f && b", Dialect::Sh),
        ] {
            steps(line, dialect);
        }
        // `cmd` does not quote with `'`.
        assert_eq!(steps("echo it's && b", Dialect::Cmd).len(), 2);
        let why = |line| match parse(line, Dialect::Sh) {
            Some(Parsed::Unsupported(why)) => why,
            other => panic!("{line}: {other:?}"),
        };
        assert!(why("a || b").ends_with("has ||."));
        assert!(why("a\nb").ends_with("has several lines."));
    }

    #[test]
    fn a_pipeline_is_one_command() {
        assert_eq!(steps("a && b | c", Dialect::Cmd), ["a", "b | c"]);
        assert_eq!(steps("a |& b && c", Dialect::Sh), ["a |& b", "c"]);
        for dialect in [Dialect::Cmd, Dialect::Sh] {
            assert_eq!(parse("a | b", dialect), None);
        }
    }

    /// Only a pipe of the line itself makes a command a pipeline, and only
    /// `|&` takes the character after it along.
    #[test]
    fn a_pipe_is_read_where_the_shell_reads_it() {
        assert!(scan("a | b", Dialect::Cmd).piped);
        assert!(!scan("echo $(a | b)", Dialect::Sh).piped);
        assert!(!scan("(a | b)", Dialect::Cmd).piped);
        assert_eq!(steps("a |'x && y' && b", Dialect::Sh), ["a |'x && y'", "b"]);
    }

    #[test]
    fn each_program_of_a_pipeline_is_taken_to_be_it() {
        let ran = [
            (0, "make a", 1, Some(5)),
            (0, "tee log", 2, Some(9)),
            (0, "ninja", 9, None),
        ];
        let shown = graph("make a | tee log && ninja", &ran, State::Running);
        assert_eq!(states(&shown), [Done, Running]);
        let first = &shown.programs[0];
        assert_eq!((first.runs, first.ran_ms), (1, Some(8)));
        // Seen by its second program alone.
        let ran = [(0, "tee log", 2, Some(9))];
        let shown = graph("make a | tee log && ninja", &ran, State::Failed);
        assert_eq!(states(&shown), [Done, Skipped]);
    }

    #[test]
    fn warns_of_a_pipe_that_only_looks_quoted() {
        let warned = |line: &str| {
            let spec = Spec {
                command: vec!["cmd".into(), "/c".into(), line.into()],
                ..Spec::default()
            };
            warning(&spec).is_some()
        };
        for line in [
            "a -E 'test(x) | test(y)'",
            "a && b 'x|y' && c",
            "a '|'",
            "a 'it's | b'",
        ] {
            assert!(warned(line), "{line}");
        }
        for line in [
            "a 'x' | b",
            "a \"'x | y'\"",
            "echo it's | findstr 'x'",
            "echo it's | b",
            "a 'x || y'",
            "a 'x ^| y'",
        ] {
            assert!(!warned(line), "{line}");
        }
        let sh = Spec {
            command: vec!["sh".into(), "-c".into(), "a 'x | y'".into()],
            ..Spec::default()
        };
        assert_eq!(warning(&sh), None);
    }

    #[test]
    fn one_command_is_one_box_that_is_the_task() {
        let mut task = crate::testing::queued(
            1,
            Spec {
                command: vec!["cargo".into(), "clippy".into()],
                cwd: "w".into(),
                ..Spec::default()
            },
        );
        for (state, started, expected, ran_ms) in [
            (State::Queued, None, NotStarted, None),
            (State::Running, Some(2), Running, Some(8)),
            (State::Failed, Some(2), Done, Some(3)),
            (State::Cancelled, None, Skipped, None),
        ] {
            task.force_state(state);
            task.force_started(started);
            if state.is_finished() {
                task.force_finished(5);
            }
            let graph = one_box(&task, None, 10);
            let command = &graph.programs[0];
            assert_eq!(command.written, "cargo clippy");
            assert_eq!((command.state, command.ran_ms), (expected, ran_ms));
            assert_eq!((graph.nodes.len(), graph.programs.len()), (1, 1));
            let node = &graph.nodes[0];
            assert_eq!(
                (node.state, node.ran_ms, graph.chain),
                (expected, ran_ms, true)
            );
            assert_eq!(node.runs, u32::from(started.is_some()));
        }
    }

    #[test]
    fn only_a_shell_that_is_given_a_line_has_one() {
        for command in [
            &["sh", "--norc", "a && b"][..],
            &["sh", "-x", "a && b"],
            &["sh", "c", "a && b"],
        ] {
            let spec = Spec {
                command: command.iter().map(|w| w.to_string()).collect(),
                ..Spec::default()
            };
            assert_eq!(of_task(&spec), None, "{command:?}");
        }
    }

    fn script(path: &str, text: &str) -> Script {
        Script {
            path: path.into(),
            text: Some(text.into()),
            note: None,
            as_now: false,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    #[test]
    fn scripts_come_from_the_copy_and_else_from_disk_while_the_task_lasts() {
        let folder = Folder::with(&[("a.sh", "make now")]);
        let spec = Spec {
            cwd: folder.path().display().to_string(),
            ..Spec::default()
        };
        let commands = ["sh a.sh".to_string(), "make".to_string()];
        let asked = Submission::from(spec);
        let read = |dialect, kept, live| read(&asked, &commands, dialect, kept, live).0;
        let live = read(Dialect::Sh, None, true);
        assert!(live.path.ends_with("chain.sh"));
        assert!(read(Dialect::Cmd, None, true).path.ends_with("chain.cmd"));
        assert_eq!(live.text.as_deref(), Some("sh a.sh\nmake"));
        assert_eq!(live.calls[0].text.as_deref(), Some("make now"));
        let later = read(Dialect::Sh, None, false);
        assert_eq!(later.calls[0].text, None);
        assert!(later.calls[0].note.is_some());
        let mut kept = live.clone();
        kept.calls[0].text = Some("make then".into());
        kept.calls.insert(0, script("other.sh", "other"));
        for still in [false, true] {
            let copy = read(Dialect::Sh, Some(kept.clone()), still);
            assert_eq!(copy.calls[0].text.as_deref(), Some("make then"));
            // Read as the file then was, and a copy of it ever since.
            assert!(live.calls[0].as_now && !copy.calls[0].as_now);
        }
    }

    #[test]
    fn a_script_after_a_change_of_folder_is_not_told() {
        let commands = ["cd sub".to_string(), "sh a.sh".to_string()];
        let spec = Spec {
            cwd: "w".into(),
            ..Spec::default()
        };
        let (script, _) = read(&Submission::from(spec), &commands, Dialect::Sh, None, true);
        assert_eq!(script.calls[0].path, "a.sh");
    }

    #[test]
    fn a_process_fits_a_line_by_its_name_and_arguments() {
        let commands = ["make x".to_string(), "make".to_string()];
        let (_, steps) = read(&Submission::default(), &commands, Dialect::Sh, None, false);
        let line = &steps[0].lines[0];
        let fits = |words: &[&str]| {
            let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            let name = words.first().map_or("make", String::as_str);
            super::fits(line, &words, name)
        };
        assert!(fits(&["make", "x"]));
        assert!(!fits(&["make", "y"]));
        assert!(!fits(&["ninja", "x"]));
        assert!(!fits(&[]));
        let mut elsewhere = line.clone();
        elsewhere.elsewhere = true;
        let words = ["make".to_string(), "x".to_string()];
        assert!(!super::fits(&elsewhere, &words, "make"));
    }

    /// The graph of a chain after a task that started these processes, each
    /// with its parent, start and end. The first is the shell.
    pub(super) fn graph(
        line: &str,
        processes: &[(usize, &str, u64, Option<u64>)],
        state: State,
    ) -> Graph {
        graph_with(line, &[], processes, state)
    }

    /// `graph`, where these scripts were kept when the task started.
    fn graph_with(
        line: &str,
        scripts: &[(&str, &str)],
        processes: &[(usize, &str, u64, Option<u64>)],
        state: State,
    ) -> Graph {
        let mut task = crate::testing::queued(
            1,
            Spec {
                command: vec!["sh".into(), "-c".into(), line.into()],
                cwd: "w".into(),
                ..Spec::default()
            },
        );
        task.force_state(state);
        if state != State::Queued {
            task.force_started(Some(0));
        }
        if state.is_finished() {
            task.force_finished(1000);
        }
        let entry = |parent, command: &str, started_ms, ended_ms| Entry {
            pid: 1,
            parent,
            name: command.split(' ').next().unwrap_or_default().into(),
            command: command.into(),
            started_ms,
            ended_ms,
            left_running: false,
        };
        let shell = entry(None, "sh -c", 0, task.finished_ms());
        let below = processes
            .iter()
            .map(|&(parent, command, start, end)| entry(Some(parent), command, start, end));
        let tree = Tree {
            processes: std::iter::once(shell).chain(below).collect(),
            ..Tree::default()
        };
        let Some((Parsed::Steps(commands), dialect)) = of_task(&task.spec) else {
            panic!("no chain: {line}");
        };
        let (mut kept, _) = read(&task, &commands, dialect, None, false);
        for call in &mut kept.calls {
            let found = scripts.iter().find(|s| call.path.ends_with(s.0));
            call.text = found.map(|s| s.1.to_string());
        }
        let (script, steps) = read(&task, &commands, dialect, Some(kept), false);
        graph::build_chain(&script, &steps, Some(&tree), &task, 1000)
    }

    fn states(graph: &Graph) -> Vec<Progress> {
        let commands = graph.programs.iter().filter(|p| p.script == 0);
        commands.map(|p| p.state).collect()
    }

    /// A line of commands is no script that could have started one.
    #[test]
    fn a_script_that_a_chain_does_not_name_hangs_from_nothing() {
        let ran = [(0, "sh plan.sh", 1, Some(2))];
        let graph = graph_with("make x && echo x", &[], &ran, State::Succeeded);
        assert_eq!(graph.nodes.len(), 1);
    }

    /// What a script in the same shell runs is not taken for a later command.
    #[test]
    fn a_sourced_script_runs_its_programs_first() {
        let inside = [("a.sh", "make x")];
        let ran = [(0, "make x", 1, Some(2)), (0, "make x", 5, Some(9))];
        let graph = graph_with(". ./a.sh && make x", &inside, &ran, State::Succeeded);
        assert_eq!(graph.programs[1].ran_ms, Some(4));
        assert!(graph.chain);
        // One that is past, or still to come, takes nothing.
        let ran = [(0, "other", 1, Some(2)), (0, "make x", 5, Some(9))];
        let past = graph_with(
            ". ./a.sh && other && make x",
            &inside,
            &ran,
            State::Succeeded,
        );
        assert_eq!(past.programs[2].ran_ms, Some(4));
        let ran = [(0, "make x", 5, Some(9))];
        let later = graph_with("make x && . ./a.sh", &inside, &ran, State::Succeeded);
        assert_eq!(later.programs[0].ran_ms, Some(4));
        // Nor does one that runs something else.
        let other = [("a.sh", "ninja")];
        let graph = graph_with(". ./a.sh && make x", &other, &ran, State::Succeeded);
        assert_eq!(graph.programs[1].ran_ms, Some(4));
    }

    #[test]
    fn only_a_command_that_could_be_another_is_a_guess() {
        let guessed = |line, process| {
            let ran = [(0, process, 1, Some(2))];
            graph(line, &ran, State::Failed).programs[0].guessed
        };
        assert!(!guessed("make && echo x", "make"));
        assert!(!guessed("make x && echo x", "make x"));
        assert!(!guessed("make x $Y && echo x", "make x y"));
        assert!(guessed("make $Y && echo x", "make y"));
    }

    #[test]
    fn a_command_that_calls_a_script_shows_that_run_of_it() {
        let ran = [(0, "sh a.sh", 1, Some(5)), (0, "make", 5, None)];
        let shown = graph("sh a.sh && make", &ran, State::Running);
        assert_eq!(states(&shown), [Done, Running]);
        let first = &shown.programs[0];
        assert_eq!(
            (first.calls, first.runs, first.ran_ms),
            (Some(1), 1, Some(4))
        );
        assert_eq!((first.line, shown.programs[1].line), (1, 2));
        // Its script being over, the next has not been seen yet.
        let ran = [(0, "sh a.sh", 1, Some(5))];
        let over = graph("sh a.sh && make", &ran, State::Running);
        assert_eq!(states(&over), [Done, NotStarted]);
        let ran = [(0, "sh a.sh", 1, None)];
        let twice = graph("sh a.sh && sh a.sh", &ran, State::Running);
        assert_eq!(states(&twice), [Running, NotStarted]);
        assert_eq!(twice.programs[1].ran_ms, None);
        let ran = [(0, "sh a.sh", 1, Some(5)), (0, "sh a.sh", 5, None)];
        let both = graph("sh a.sh && sh a.sh", &ran, State::Running);
        assert_eq!(states(&both), [Done, Running]);
        let ran = [(0, "sh a.sh", 1, Some(5)), (0, "sh b.sh", 5, Some(9))];
        let two = graph("sh a.sh && sh b.sh", &ran, State::Succeeded);
        assert_eq!(two.programs[1].runs, 1);
        let ran = [(0, "make", 1, Some(5))];
        let failed = graph("make && sh b.sh", &ran, State::Failed);
        assert_eq!(states(&failed), [Done, Skipped]);
    }

    #[test]
    fn what_cannot_be_seen_is_not_said_to_be_skipped() {
        let ran = [(0, "make a", 1, Some(5))];
        let failed = graph("make a && $X go && make c", &ran, State::Failed);
        assert_eq!(states(&failed), [Done, Unknown, Skipped]);
        let between = graph("make a && echo x && make c", &ran, State::Running);
        assert_eq!(states(&between), [Done, Unknown, NotStarted]);
        let waiting = graph("make a && make b", &ran, State::Running);
        assert_eq!(states(&waiting), [Done, NotStarted]);
        let ended = [(0, "make a", 1, None)];
        let over = graph("make a && make b", &ended, State::Failed);
        assert_eq!(states(&over), [Done, Skipped]);
        // After `exit` nothing need have run.
        let line = "make a && exit 0 && make c && make d";
        let exited = graph(line, &ran, State::Succeeded);
        assert_eq!(states(&exited), [Done, Done, Unknown, Unknown]);
    }

    #[test]
    fn follows_a_running_chain() {
        let line = "make a && make b && make c";
        let queued = graph(line, &[], State::Queued);
        assert_eq!(states(&queued), [NotStarted; 3]);
        let running = [(0, "make a", 1, Some(5)), (0, "make b", 5, None)];
        let running = graph(line, &running, State::Running);
        assert_eq!(states(&running), [Done, Running, NotStarted]);
        assert_eq!(running.programs[0].ran_ms, Some(4));
    }

    #[test]
    fn what_follows_a_failed_command_is_skipped() {
        let ran = [(0, "make a", 1, Some(5)), (0, "make b", 5, Some(9))];
        let failed = graph("make a && make b && make c", &ran, State::Failed);
        assert_eq!(states(&failed), [Done, Done, Skipped]);
        // What a built-in did cannot be told, but what follows it can.
        let ran = [(0, "make a", 1, Some(5))];
        let failed = graph("make a && echo x && make c", &ran, State::Failed);
        assert_eq!(states(&failed), [Done, Unknown, Skipped]);
    }

    #[test]
    fn the_same_program_twice_is_a_guess() {
        let ran = [(0, "make", 1, None)];
        let running = graph("make && make", &ran, State::Running);
        assert_eq!(states(&running), [Running, NotStarted]);
        assert!(running.programs[0].guessed);
    }

    #[test]
    fn a_built_in_before_a_program_that_ran_is_done() {
        let ran = [(0, "make", 5, None)];
        let running = graph("cd sub && make && echo x", &ran, State::Running);
        assert_eq!(states(&running), [Done, Running, NotStarted]);
        assert_eq!(running.programs[0].ran_ms, None);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::tests::graph;
    use super::{Parsed, Progress, parse, read, warning};
    use crate::model::{Spec, State};
    use crate::script::Dialect;
    use crate::testing::Folder;

    #[derive(Clone, Copy, Debug)]
    enum Command {
        /// A program of its own, or one that other commands run too.
        Program(Option<usize>),
        BuiltIn,
    }

    fn command() -> impl Strategy<Value = Command> {
        prop_oneof![
            Just(Command::Program(None)),
            (0..2usize).prop_map(|n| Command::Program(Some(n))),
            Just(Command::BuiltIn),
        ]
    }

    proptest! {
        /// The page shows where a box of a chain comes from: a command is the
        /// line of its number in the script made of the chain, and the script
        /// that a command calls is among those that script calls.
        #[test]
        fn each_box_is_found_in_the_scripts_of_the_chain(
            commands in proptest::collection::vec(0..5usize, 2..8),
        ) {
            let folder = Folder::new();
            let (kind, call, dialect) = if cfg!(windows) {
                ("cmd", "call ", Dialect::Cmd)
            } else {
                ("sh", "sh ./", Dialect::Sh)
            };
            for n in 0..2 {
                folder.write(&format!("t{n}.{kind}"), "one-program\n");
            }
            let commands: Vec<String> = commands
                .iter()
                .map(|&c| match c {
                    0 | 1 => format!("{call}t{c}.{kind}"),
                    2 => "echo x".into(),
                    c => format!("program{c} go"),
                })
                .collect();
            let spec = Spec {
                cwd: folder.path().display().to_string(),
                ..Spec::default()
            };
            let task = crate::testing::queued(1, spec);
            let (script, steps) = read(&task, &commands, dialect, None, true);
            let graph = crate::graph::build_chain(&script, &steps, None, &task, 1);
            let lines: Vec<&str> = script.text.as_deref().unwrap().split('\n').collect();
            for shown in graph.programs.iter().filter(|p| p.script == 0) {
                prop_assert_eq!(lines[shown.line - 1], &shown.written);
                if let Some(node) = shown.calls {
                    let path = &graph.nodes[node].path;
                    prop_assert!(script.calls.iter().any(|c| &c.path == path), "{}", path);
                    prop_assert!(graph.edges.contains(&(0, node)));
                }
            }
        }

        /// A chain is run up to where it fails or is looked at. Whatever it is
        /// made of, a command that ran is never said to be skipped or not
        /// started, and one that did not run is never said to be done.
        #[test]
        fn no_box_says_what_did_not_happen(
            commands in proptest::collection::vec(command(), 2..8),
            stop in 0..8usize,
            running in any::<bool>(),
        ) {
            let lines: Vec<String> = commands
                .iter()
                .enumerate()
                .map(|(i, c)| match c {
                    Command::Program(None) => format!("own{i} go"),
                    Command::Program(Some(n)) => format!("shared{n}"),
                    Command::BuiltIn => "echo x".into(),
                })
                .collect();
            // The command at `stop` is the last that runs: it failed, or runs
            // still. Past the end, all of them succeeded.
            let last = stop.min(commands.len() - 1);
            let state = match (running, stop < commands.len()) {
                (true, _) => State::Running,
                (false, true) => State::Failed,
                (false, false) => State::Succeeded,
            };
            let processes: Vec<(usize, &str, u64, Option<u64>)> = (0..=last)
                .filter(|&i| matches!(commands[i], Command::Program(_)))
                .map(|i| {
                    let start = 10 * i as u64 + 1;
                    let live = running && i == last;
                    (0, lines[i].as_str(), start, (!live).then_some(start + 5))
                })
                .collect();
            let graph = graph(&lines.join(" && "), &processes, state);
            prop_assert_eq!(graph.programs.len(), commands.len());
            for (i, shown) in graph.programs.iter().enumerate() {
                let what = (i, &lines, shown.state);
                prop_assert_eq!(&shown.written, &lines[i]);
                if i <= last {
                    prop_assert!(
                        !matches!(shown.state, Progress::Skipped | Progress::NotStarted),
                        "{:?}", what
                    );
                } else {
                    prop_assert!(
                        !matches!(shown.state, Progress::Done | Progress::Running),
                        "{:?}", what
                    );
                }
                let program = matches!(commands[i], Command::Program(_));
                prop_assert_eq!(shown.ran_ms.is_some(), program && i <= last, "{:?}", what);
                // A program that was seen says that all before it are done.
                if program && i <= last {
                    for before in &graph.programs[..i] {
                        prop_assert_eq!(before.state, Progress::Done, "{:?}", what);
                    }
                }
            }
        }

        /// Whatever pipelines a chain holds, it has a box for each command,
        /// and each program that ran is taken to be its own.
        #[test]
        fn a_chain_with_pipelines_has_a_box_for_each_command(
            sizes in proptest::collection::vec(1..4usize, 2..6),
        ) {
            let commands: Vec<Vec<String>> = sizes
                .iter()
                .enumerate()
                .map(|(i, &n)| (0..n).map(|k| format!("p{i}x{k} go")).collect())
                .collect();
            let processes: Vec<(usize, &str, u64, Option<u64>)> = commands
                .iter()
                .enumerate()
                .flat_map(|(i, parts)| {
                    let start = 10 * i as u64 + 1;
                    parts.iter().map(move |p| (0, p.as_str(), start, Some(start + 5)))
                })
                .collect();
            let written: Vec<String> = commands.iter().map(|c| c.join(" | ")).collect();
            let graph = graph(&written.join(" && "), &processes, State::Succeeded);
            prop_assert_eq!(graph.programs.len(), commands.len());
            for (shown, written) in graph.programs.iter().zip(&written) {
                prop_assert_eq!(&shown.written, written);
                prop_assert_eq!(shown.state, Progress::Done);
                prop_assert_eq!((shown.runs, shown.ran_ms, shown.guessed), (1, Some(5), false));
            }
        }

        /// A pipe between single quotes is warned of in a `cmd` line, and one
        /// outside them is not.
        #[test]
        fn a_pipe_is_warned_of_only_between_single_quotes(
            before in "[a-z ]{0,6}",
            inside in "[a-z() ]{0,6}",
        ) {
            let spec = |line: String| Spec {
                command: vec!["cmd".into(), "/c".into(), line],
                ..Spec::default()
            };
            let depth = inside.matches('(').count() == 0 && inside.matches(')').count() == 0;
            prop_assume!(depth);
            let quoted = spec(format!("x {before} '{inside}|{inside}'"));
            prop_assert!(warning(&quoted).is_some());
            let beside = spec(format!("x {before} '{inside}' | y"));
            prop_assert!(warning(&beside).is_none());
        }

        #[test]
        fn joined_commands_are_split_again(
            commands in proptest::collection::vec(
                ("[a-z]{1,4}", "[a-z &|;()]{0,6}").prop_map(|(name, text)| {
                    format!("{name} \"{text}\"")
                }),
                2..6,
            ),
            sh in any::<bool>(),
        ) {
            let dialect = if sh { Dialect::Sh } else { Dialect::Cmd };
            // A first word of its own cannot open a block.
            let commands: Vec<String> = commands.iter().map(|c| format!("x{c}")).collect();
            let found = parse(&commands.join(" && "), dialect);
            prop_assert_eq!(found, Some(Parsed::Steps(commands)));
        }

        #[test]
        fn any_line_is_parsed(
            text in crate::testing::text(&["a", " ", "&", "&&", "|", ";", "\"", "'", "^", "\\", "(", ")", "#", ">", "\n"]),
        ) {
            for dialect in [Dialect::Cmd, Dialect::Sh] {
                let _ = parse(&text, dialect);
            }
        }
    }
}
