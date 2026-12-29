//! The commands of a line such as `cargo clippy && cargo test`, for the graph.
//! Only `&&` is drawn: it is what says that a command ran because the one before
//! it succeeded. A line joined in another way is named, so that the page can say
//! why it has no graph.

use std::collections::HashSet;
use std::path::Path;

use crate::calls;
use crate::graph::{self, Node, Progress, Span};
use crate::model::Spec;
use crate::platform::SHELL_DIALECT;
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

/// Splits a line at each `&&` that is not inside quotes or parentheses. `None`
/// for a line with one command only.
pub(crate) fn parse(line: &str, dialect: Dialect) -> Option<Parsed> {
    let cmd = dialect == Dialect::Cmd;
    let chars: Vec<char> = line.chars().collect();
    let mut steps = vec![String::new()];
    let mut other = None;
    let mut quote = None;
    let mut depth = 0usize;
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        let next = chars.get(at + 1).copied();
        at += 1;
        let step = steps.last_mut()?;
        let escape = if cmd {
            c == '^' && quote.is_none()
        } else {
            c == '\\' && quote != Some('\'')
        };
        if escape {
            step.push(c);
            if let Some(next) = next {
                step.push(next);
                at += 1;
            }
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
            '#' if !cmd && step.chars().last().is_none_or(char::is_whitespace) => break,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            // Part of a redirection, as in `2>&1` and `&>file`.
            '&' if step.ends_with(['>', '<']) || (!cmd && next == Some('>')) => {}
            '&' if depth == 0 && next == Some('&') => {
                at += 1;
                steps.push(String::new());
                continue;
            }
            '|' if step.ends_with('>') => {}
            '|' if depth == 0 => {
                other.get_or_insert(if next == Some('|') {
                    why!("has ||")
                } else {
                    why!("has a pipe")
                });
                at += usize::from(next == Some('|'));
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
    let steps: Vec<String> = steps.iter().map(|s| s.trim().to_string()).collect();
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

/// One command of a chain.
pub(crate) struct Step {
    written: String,
    /// The program it runs; `None` for one that the shell carries out itself.
    line: Option<Line>,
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
    spec: &Spec,
    commands: &[String],
    dialect: Dialect,
    kept: Option<Script>,
    live: bool,
) -> (Script, Vec<Step>) {
    let name = match dialect {
        Dialect::Cmd => "chain.cmd",
        _ => "chain.sh",
    };
    let path = Path::new(&spec.cwd).join(name).display().to_string();
    let mut ctx = script::context(spec);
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
                (Some(copy), _) => copy.clone(),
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
        let line = match script {
            Some(_) => None,
            None => programs::read(&source, &ctx, &HashSet::new())
                .into_iter()
                .next(),
        };
        steps.push(Step {
            written: written.clone(),
            line,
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
            let lines = programs::read(source, ctx, &HashSet::new());
            inside.extend(lines.into_iter().map(|line| (i, line, false)));
        }
    }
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
        let is = |i: &usize| {
            steps[*i]
                .line
                .as_ref()
                .is_some_and(|l| fits(l, &words, &name))
        };
        let free: Vec<usize> = (last..steps.len())
            .filter(is)
            .filter(|&i| found[i].spans.is_empty())
            .collect();
        let Some(&at) = free.first() else {
            return true;
        };
        // What a script before it runs is that script's first.
        let script = inside
            .iter_mut()
            .find(|(i, line, taken)| !*taken && *i >= last && *i < at && fits(line, &words, &name));
        if let Some((_, _, taken)) = script {
            *taken = true;
            return true;
        }
        let alike = (0..steps.len()).filter(is).count();
        let open = steps[at].line.as_ref().is_some_and(|l| {
            l.args.iter().all(|w| !matches!(w, Word::Is(_))) && !l.args.is_empty()
        });
        found[at] = Found {
            spans: vec![process.span],
            seen: Some(process.command.to_string()),
            guessed: alike > 1 || open,
        };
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
    let observable = |i: usize| match (&steps[i].line, calls[i].0) {
        (Some(line), _) => line.name.is_some() && !line.elsewhere,
        (None, Some(n)) => nodes[n].state != Progress::Unknown,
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
            script: 0,
            line: i + 1,
            written: step.written.clone(),
            seen: here.seen,
            state: states[i],
            runs: here.spans.len() as u32,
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
    use crate::model::{State, Task};
    use crate::processes::{Entry, Tree};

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
            ("a && b | c", Dialect::Cmd),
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

    /// The graph of a chain after a task that started these processes, each
    /// with its parent, start and end. The first is the shell.
    pub(super) fn graph(
        line: &str,
        processes: &[(usize, &str, u64, Option<u64>)],
        state: State,
    ) -> Graph {
        let mut task = Task::new(
            1,
            Spec {
                command: vec!["sh".into(), "-c".into(), line.into()],
                cwd: "w".into(),
                ..Spec::default()
            },
        );
        task.state = state;
        task.started_ms = (state != State::Queued).then_some(0);
        task.finished_ms = state.is_finished().then_some(1000);
        let entry = |parent, command: &str, started_ms, ended_ms| Entry {
            pid: 1,
            parent,
            name: command.split(' ').next().unwrap_or_default().into(),
            command: command.into(),
            started_ms,
            ended_ms,
            left_running: false,
        };
        let shell = entry(None, "sh -c", 0, task.finished_ms);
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
        let (script, steps) = read(&task.spec, &commands, dialect, None, false);
        graph::build_chain(&script, &steps, Some(&tree), &task, 1000)
    }

    fn states(graph: &Graph) -> Vec<Progress> {
        let commands = graph.programs.iter().filter(|p| p.script == 0);
        commands.map(|p| p.state).collect()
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
    use super::{Parsed, Progress, parse};
    use crate::model::State;
    use crate::script::Dialect;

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
