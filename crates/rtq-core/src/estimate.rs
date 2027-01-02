//! How long the scripts of a task take, from earlier runs of the same scripts
//! and of the programs they start. No side effects.

use std::path::Path;

use crate::graph::{self, Progress};
use crate::model::{Asked, ProgramEstimate, ScriptEstimate, Spec, Task};
use crate::processes::Tree;
use crate::programs::{self, Source, Word};
use crate::project::{self, Project};
use crate::script::{self, Script};
use crate::store::History;

/// Names scripts and programs the same way from one run to the next.
struct Keys {
    project: Project,
    cwd: std::path::PathBuf,
}

impl Keys {
    fn new(spec: &Spec) -> Keys {
        let cwd = std::path::PathBuf::from(&spec.cwd);
        Keys {
            project: project::detect(&cwd),
            cwd,
        }
    }

    /// Scoped like the history of a task, so that all worktrees of a repository
    /// share it. A hash, as command lines are not to outlive their task on disk.
    fn key(&self, what: &str) -> String {
        let scoped = project::history_key(&self.project, &self.cwd, what);
        format!("{:016x}", hash(&drop_random(&scoped)))
    }

    fn program(&self, words: &[String]) -> String {
        self.key(&format!("program {}", words.join("\u{1f}")))
    }

    /// By name and contents: a generated script has a new name, and often new
    /// numbers inside, for every run.
    fn script(&self, path: &str, text: Option<&str>) -> String {
        let name = Path::new(path)
            .file_name()
            .map_or(path.into(), |n| n.to_string_lossy());
        let mut text = text.unwrap_or_default().replace("\r\n", "\n");
        if let Some(top) = &self.project.worktree {
            text = text.replace(&top.display().to_string(), ".");
        }
        self.key(&format!("script {name}\n{text}"))
    }
}

/// How often a script runs in one task, kept beside its time.
fn runs_of(key: &str) -> String {
    format!("{key}\truns")
}

/// FNV-1a: the hashes are saved, so they must not change with the compiler.
fn hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

/// Puts `#` for the parts that look made up for one run: long numbers, such as
/// dates, and long hexadecimal words with a digit in them.
fn drop_random(text: &str) -> String {
    let random = |word: &str| {
        word.bytes().any(|b| b.is_ascii_digit())
            && ((word.len() >= 4 && word.bytes().all(|b| b.is_ascii_digit()))
                || (word.len() >= 6 && word.bytes().all(|b| b.is_ascii_hexdigit())))
    };
    let mut kept = String::new();
    for piece in text.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
        let end = piece
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(piece.len());
        let (word, rest) = piece.split_at(end);
        kept.push_str(if random(word) { "#" } else { word });
        kept.push_str(rest);
    }
    kept
}

/// What every script of a task is expected to take, the task's own first. A
/// script that calls none and ran before takes what it took; any other takes
/// what its programs and the scripts it calls take.
pub(crate) fn scripts(script: &Script, asked: &impl Asked, parts: &History) -> Vec<ScriptEstimate> {
    let keys = Keys::new(asked.spec());
    let outline = graph::outline(script, &script::context(asked));
    let known: Vec<Option<u64>> = (outline.files.iter())
        .map(|file| parts.estimate(&keys.script(&file.path, file.text.as_deref())))
        .collect();
    (0..outline.files.len())
        .map(|place| {
            let mut counted = vec![false; outline.files.len()];
            let (ms, complete) = total(place, &outline, &known, &keys, parts, &mut counted);
            ScriptEstimate {
                path: outline.files[place].path.clone(),
                ms,
                complete,
            }
        })
        .collect()
}

/// What each program line of the scripts of a task is expected to take: what
/// the same command line took before.
pub(crate) fn programs(
    script: &Script,
    asked: &impl Asked,
    parts: &History,
) -> Vec<ProgramEstimate> {
    let keys = Keys::new(asked.spec());
    let ctx = script::context(asked);
    let outline = graph::outline(script, &ctx);
    let sources: Vec<Source> = (outline.files.iter())
        .map(|file| Source {
            path: &file.path,
            text: file.text.as_deref(),
            state: Progress::Unknown,
        })
        .collect();
    let (lines, _) = programs::lines(&sources, &ctx);
    let places = programs::places(&lines);
    (lines.iter().zip(places))
        .map(|((script, line), nth)| {
            // With a part of it left open, or run somewhere else, there is no
            // one command line to look up.
            let words: Option<Vec<String>> = match &line.name {
                Some(name) if !line.elsewhere => std::iter::once(Some(name.clone()))
                    .chain(line.args.iter().map(|word| match word {
                        Word::Is(text) => Some(text.clone()),
                        Word::One | Word::Any => None,
                    }))
                    .collect(),
                _ => None,
            };
            let ms = words.and_then(|words| parts.estimate(&keys.program(&words)));
            ProgramEstimate {
                path: sources[*script].path.to_string(),
                line: line.number,
                nth,
                ms,
            }
        })
        .collect()
}

/// The time of one script, and whether all of it is known. `counted` keeps a
/// script that several call, or that calls itself, from counting twice.
fn total(
    place: usize,
    outline: &graph::Outline,
    known: &[Option<u64>],
    keys: &Keys,
    parts: &History,
    counted: &mut [bool],
) -> (u64, bool) {
    counted[place] = true;
    // The history of a script that calls others says nothing: a wrapper reads
    // the same from one run to the next while what it calls changes.
    let calls_none = outline.edges.iter().all(|&(caller, _)| caller != place);
    if let Some(ms) = known[place].filter(|_| calls_none) {
        return (ms, true);
    }
    let file = &outline.files[place];
    let mut complete = file.readable;
    let mut ms = 0;
    for (words, lines) in &file.commands {
        match parts.estimate(&keys.program(words)) {
            Some(each) => ms += each * u64::from(*lines),
            None => complete = false,
        }
    }
    for &(caller, child) in &outline.edges {
        if caller != place || counted[child] {
            continue;
        }
        let file = &outline.files[child];
        let runs = parts
            .estimate(&runs_of(&keys.script(&file.path, file.text.as_deref())))
            .unwrap_or(1);
        // One that is usually skipped need not be known.
        if runs > 0 {
            let (each, all) = total(child, outline, known, keys, parts, counted);
            ms += each * runs;
            complete &= all;
        }
    }
    (ms, complete)
}

/// What a successful task adds to the run times of scripts and programs, each a
/// key with milliseconds, or with how many times a script ran.
pub(crate) fn learned(script: Option<&Script>, tree: &Tree, task: &Task) -> Vec<(String, u64)> {
    let keys = Keys::new(&task.spec);
    let mut learned: Vec<(String, u64)> = graph::programs(tree, &script::context(task))
        .into_iter()
        .map(|(words, ms)| (keys.program(&words), ms))
        .collect();
    let Some(script) = script else {
        return learned;
    };
    let finished = task.finished_ms().unwrap_or_default();
    let graph = graph::build(script, Some(tree), task, finished);
    let outline = graph::outline(script, &script::context(task));
    for (place, (node, file)) in graph.nodes.iter().zip(&outline.files).enumerate() {
        let key = keys.script(&file.path, file.text.as_deref());
        let runs = u64::from(node.runs);
        match (node.state, node.ran_ms) {
            (Progress::Done, Some(ms)) if runs > 0 => {
                if place > 0 {
                    learned.push((runs_of(&key), runs));
                }
                learned.push((key, ms / runs));
            }
            (Progress::Skipped, _) => learned.push((runs_of(&key), 0)),
            _ => {}
        }
    }
    learned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::State;
    use crate::processes::Entry;
    use crate::testing;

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

    fn spec() -> Spec {
        Spec {
            cwd: "w".into(),
            ..testing::spec(&["cmd", "/c", "job.cmd"])
        }
    }

    fn asked() -> crate::model::Submission {
        spec().into()
    }

    fn history(times: &[(String, u64)]) -> History {
        History::from_runs(times.iter().cloned())
    }

    fn program(line: &str) -> String {
        let words: Vec<String> = line.split(' ').map(String::from).collect();
        Keys::new(&spec()).program(&words)
    }

    fn shown(estimates: &[ScriptEstimate]) -> Vec<(u64, bool)> {
        estimates.iter().map(|e| (e.ms, e.complete)).collect()
    }

    fn job(name: &str) -> Script {
        script(
            "w/job.cmd",
            "call a.cmd\ncall b.cmd\nlint",
            vec![
                script(name, "cargo build\ncargo test", Vec::new()),
                script("w/b.cmd", "echo hello", Vec::new()),
            ],
        )
    }

    #[test]
    fn a_new_script_is_built_up_from_its_programs_and_calls() {
        let times = history(&[
            (program("cargo build"), 10),
            (program("cargo test"), 20),
            (program("lint"), 5),
        ]);
        let found = scripts(&job("w/a.cmd"), &asked(), &times);
        assert_eq!(shown(&found), [(35, true), (30, true), (0, true)]);
    }

    #[test]
    fn a_script_with_an_unknown_part_is_only_at_least_so_long() {
        let times = history(&[(program("cargo build"), 10)]);
        let found = scripts(&job("w/a.cmd"), &asked(), &times);
        assert_eq!(shown(&found), [(10, false), (10, false), (0, true)]);
    }

    #[test]
    fn a_scripts_own_time_is_used_instead_of_its_parts() {
        let inner = job("w/a.cmd").calls.remove(0);
        let keys = Keys::new(&spec());
        let own = keys.script(&inner.path, inner.text.as_deref());
        let times = history(&[
            (own.clone(), 100),
            (program("cargo build"), 10),
            (program("lint"), 5),
        ]);
        let found = scripts(&job("w/a.cmd"), &asked(), &times);
        assert_eq!(shown(&found), [(105, true), (100, true), (0, true)]);
        // As often as it usually runs.
        let times = history(&[(own.clone(), 100), (runs_of(&own), 3), (program("lint"), 5)]);
        assert_eq!(scripts(&job("w/a.cmd"), &asked(), &times)[0].ms, 305);
        let times = history(&[(runs_of(&own), 0), (program("lint"), 5)]);
        let found = scripts(&job("w/a.cmd"), &asked(), &times);
        assert_eq!(shown(&found)[0], (5, true));
    }

    /// As a job that only calls a generated script, which reads the same
    /// whatever that script has in it this time.
    #[test]
    fn a_script_that_calls_others_is_built_up_whatever_it_took_before() {
        let wrapper = script(
            "w/job.cmd",
            "call a.cmd",
            vec![script("w/a.cmd", "cargo build\nlint", Vec::new())],
        );
        let keys = Keys::new(&spec());
        let own = keys.script(&wrapper.path, wrapper.text.as_deref());
        let found = scripts(&wrapper, &asked(), &history(&[(own.clone(), 100)]));
        assert_eq!(shown(&found), [(0, false), (0, false)]);
        let times = history(&[(own, 100), (program("lint"), 5)]);
        let found = scripts(&wrapper, &asked(), &times);
        assert_eq!(shown(&found), [(5, false), (5, false)]);
    }

    #[test]
    fn each_program_line_takes_what_its_command_line_took() {
        let job = script(
            "w/job.cmd",
            "lint\ncargo test && lint\ncargo build %FLAGS%\ncargo doc",
            Vec::new(),
        );
        let times = history(&[(program("lint"), 5), (program("cargo test"), 20)]);
        let found: Vec<_> = programs(&job, &asked(), &times)
            .into_iter()
            .map(|e| (e.path, e.line, e.nth, e.ms))
            .collect();
        let at = |line, nth, ms| ("w/job.cmd".to_string(), line, nth, ms);
        assert_eq!(
            found,
            [
                at(1, 0, Some(5)),
                at(2, 0, Some(20)),
                at(2, 1, Some(5)),
                at(3, 0, None),
                at(4, 0, None),
            ]
        );
    }

    /// Its processes are not seen, so a time of the same command line here is
    /// not one of it.
    #[test]
    fn a_program_that_runs_elsewhere_is_unknown() {
        let job = script(
            "w/job.ps1",
            "lint\nInvoke-Command -ComputerName other -FilePath lint",
            Vec::new(),
        );
        let found: Vec<_> = programs(&job, &asked(), &history(&[(program("lint"), 5)]))
            .into_iter()
            .map(|e| (e.line, e.ms))
            .collect();
        assert_eq!(found, [(1, Some(5)), (2, None)]);
    }

    #[test]
    fn each_script_keeps_its_own_number_of_runs() {
        let job = job("w/a.cmd");
        let keys = Keys::new(&spec());
        let [a, b] =
            [&job.calls[0], &job.calls[1]].map(|s| keys.script(&s.path, s.text.as_deref()));
        let times = history(&[
            (a.clone(), 100),
            (b.clone(), 10),
            (runs_of(&a), 3),
            (runs_of(&b), 0),
            (program("lint"), 5),
        ]);
        assert_eq!(scripts(&job, &asked(), &times)[0].ms, 305);
    }

    #[test]
    fn a_program_counts_once_for_each_line_that_runs_it() {
        let found = scripts(
            &script("w/job.cmd", "lint\nlint\nlint", Vec::new()),
            &asked(),
            &history(&[(program("lint"), 5)]),
        );
        assert_eq!(shown(&found), [(15, true)]);
    }

    #[test]
    fn what_cannot_be_read_off_a_script_leaves_it_unknown() {
        for line in ["for %%f in (*) do cargo test", "start x", "cargo %FLAGS%"] {
            let found = scripts(
                &script("w/job.cmd", line, Vec::new()),
                &asked(),
                &History::default(),
            );
            assert!(!found[0].complete, "{line}");
        }
        let labels = script("w/job.cmd", ":again\nset X=%Y%\ngoto :eof", Vec::new());
        assert!(scripts(&labels, &asked(), &History::default())[0].complete);
    }

    /// Each process as parent, command, start and end. The first is the task.
    fn tree(processes: &[(Option<usize>, &str, u64, u64)]) -> Tree {
        let processes = processes
            .iter()
            .map(|&(parent, command, started_ms, ended_ms)| Entry {
                pid: 1,
                parent,
                name: graph::program(command.split(' ').next().unwrap()),
                command: command.into(),
                started_ms,
                ended_ms: Some(ended_ms),
                left_running: false,
            })
            .collect();
        Tree {
            processes,
            ..Tree::default()
        }
    }

    #[test]
    fn a_task_teaches_the_times_of_its_programs_and_scripts() {
        let tool = script("w/tool.ps1", "cargo doc", Vec::new());
        let job = script(
            "w/job.cmd",
            "call build.cmd\ncall test.cmd\ncall never.cmd",
            vec![
                script("w/build.cmd", "cargo build", Vec::new()),
                // Seen only through what it calls, so its runs cannot be told.
                script("w/test.cmd", "powershell -File tool.ps1", vec![tool]),
                script("w/never.cmd", "cargo clippy", Vec::new()),
            ],
        );
        let tree = tree(&[
            (None, "cmd /c job.cmd", 0, 100),
            (Some(0), "cargo build", 10, 30),
            (Some(0), "cargo build", 40, 60),
            (Some(0), "powershell -File tool.ps1", 60, 90),
            (Some(3), "cargo doc", 70, 80),
        ]);
        let mut task = testing::task(1, State::Succeeded, spec());
        task.force_started(Some(0));
        task.force_finished(100);

        let keys = Keys::new(&spec());
        let of = |s: &Script| keys.script(&s.path, s.text.as_deref());
        let [build, test, never] = [&job.calls[0], &job.calls[1], &job.calls[2]];
        let tool = &test.calls[0];
        let programs = [
            (program("cargo build"), 20),
            (program("cargo build"), 20),
            (program("cargo doc"), 10),
        ];
        let expected = [
            // The task's own script has no number of runs.
            (of(&job), 100),
            (runs_of(&of(build)), 2),
            (of(build), 20),
            (runs_of(&of(tool)), 1),
            (of(tool), 30),
            (runs_of(&of(never)), 0),
        ];
        assert_eq!(
            learned(Some(&job), &tree, &task),
            [&programs[..], &expected[..]].concat()
        );
        assert_eq!(learned(None, &tree, &task), programs);
    }

    /// The hashes are saved, so these are the published values of FNV-1a.
    #[test]
    fn a_hash_stays_what_it_was() {
        assert_eq!(hash(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(hash("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(hash("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn a_generated_name_does_not_make_a_script_new() {
        let keys = Keys::new(&spec());
        let first = keys.script(
            "t/job-20261226-152449-117d73.cmd",
            Some("call x-92d78f5e.cmd"),
        );
        let second = keys.script(
            "t/job-20261227-090000-a0b1c2.cmd",
            Some("call x-01234abc.cmd"),
        );
        assert_eq!(first, second);
        assert_ne!(
            first,
            keys.script("t/other.cmd", Some("call x-92d78f5e.cmd"))
        );
        assert_eq!(
            drop_random("x86_64 -j8 utf8 facade"),
            "x86_64 -j8 utf8 facade"
        );
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{Keys, drop_random, programs, scripts};
    use crate::graph;
    use crate::model::Spec;
    use crate::script::Script;
    use crate::store::History;

    /// Numbers and hexadecimal words on both sides of the length limits, what
    /// splits words, and characters of several bytes, digits among them.
    const PIECES: &[&str] = &[
        "1",
        "123",
        "2026",
        "92d78f",
        "a",
        "g",
        "cafe",
        "facade",
        "DEADBEEF",
        " ",
        "\n",
        "-",
        "_",
        ".",
        "\\",
        "#",
        "é",
        "日本",
        "🙂",
        "\u{301}",
        "١٢٣٤",
        "１２３４",
    ];

    const PROGRAMS: [&str; 5] = ["lint", "make all", "cargo test", "cargo build", "ninja -v"];

    fn script(path: String, lines: Vec<String>, calls: Vec<Script>) -> Script {
        Script {
            path,
            text: Some(lines.join("\n")),
            note: None,
            as_now: false,
            calls,
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    proptest! {
        /// A job that only calls scripts, with any part of their programs run
        /// before: each box says what is known, the boxes below a script add up
        /// to it, and what the job itself took before says nothing.
        #[test]
        fn what_the_boxes_say_adds_up(
            called in prop::collection::vec(
                prop::collection::vec(0..PROGRAMS.len(), 1..30),
                1..4,
            ),
            times in prop::collection::vec(prop::option::of(1..1000u64), PROGRAMS.len()),
            own in 1..1000u64,
        ) {
            let spec = Spec {
                command: vec!["cmd".into(), "/c".into(), "job.cmd".into()],
                cwd: "w".into(),
                ..Spec::default()
            };
            let subs: Vec<Script> = (called.iter().enumerate())
                .map(|(i, lines)| {
                    let lines = lines.iter().map(|&p| PROGRAMS[p].to_string());
                    script(format!("w/s{i}.cmd"), lines.collect(), Vec::new())
                })
                .collect();
            let calls = (0..called.len()).map(|i| format!("call s{i}.cmd"));
            let job = script("w/job.cmd".into(), calls.collect(), subs);

            let keys = Keys::new(&spec);
            let mut runs = vec![(keys.script(&job.path, job.text.as_deref()), own)];
            for (line, ms) in PROGRAMS.iter().zip(&times) {
                let words: Vec<String> = line.split(' ').map(String::from).collect();
                runs.extend(ms.map(|ms| (keys.program(&words), ms)));
            }
            let parts = History::from_runs(runs);

            let mut task = crate::testing::queued(1, spec.clone());
            task.script_estimates = scripts(&job, &task, &parts);
            task.program_estimates = programs(&job, &task, &parts);
            let graph = graph::build(&job, None, &task, 1);

            let sum = |lines: &[usize]| lines.iter().filter_map(|&p| times[p]).sum::<u64>();
            let unknown = |lines: &[usize]| lines.iter().any(|&p| times[p].is_none());
            let all: Vec<usize> = called.concat();
            let whole = &graph.nodes[0];
            prop_assert_eq!(whole.expected_ms.unwrap_or(0), sum(&all));
            prop_assert_eq!(whole.expected_at_least, unknown(&all));
            for (at, lines) in called.iter().enumerate() {
                let node = &graph.nodes[at + 1];
                prop_assert_eq!(node.expected_ms.unwrap_or(0), sum(lines));
                prop_assert_eq!(node.expected_at_least, unknown(lines));
                let boxes: Vec<_> = (graph.programs.iter())
                    .filter(|p| p.script == at + 1)
                    .collect();
                let added: u64 = boxes.iter().filter_map(|p| p.expected_ms).sum();
                prop_assert_eq!(added, sum(lines));
                prop_assert_eq!(boxes.iter().any(|p| p.expected_at_least), unknown(lines));
                for program in boxes.iter().filter(|p| p.more == 0) {
                    let which = PROGRAMS.iter().position(|&p| p == program.written).unwrap();
                    prop_assert_eq!(program.expected_ms, times[which]);
                    prop_assert_eq!(program.expected_at_least, times[which].is_none());
                }
            }
        }

        #[test]
        fn dropping_never_panics(text in crate::testing::text(PIECES)) {
            drop_random(&text);
        }

        #[test]
        fn text_without_digits_is_left_as_it_was(
            text in crate::testing::text(PIECES)
                .prop_map(|text| text.replace(|c: char| c.is_ascii_digit(), "")),
        ) {
            prop_assert_eq!(drop_random(&text), text);
        }
    }
}
