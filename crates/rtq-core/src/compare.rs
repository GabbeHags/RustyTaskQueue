//! What differs between a resubmitted task and the one it came from, for the
//! diff view of the web page. No side effects.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use similar::{ChangeTag, TextDiff};

use crate::model::{Asked, HIDDEN, Spec, Task, format_secs};
use crate::platform::name_key;
use crate::script::Script;

/// One thing that both tasks have, or one of them.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    pub name: String,
    /// `None` when that task has no such thing.
    pub old: Option<String>,
    pub new: Option<String>,
    pub differs: bool,
}

#[derive(Debug, Serialize)]
pub struct Side {
    pub path: String,
    /// Which text of the script this is, or why there is none.
    pub note: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tag {
    Same,
    Old,
    New,
}

/// One script of either task, line by line.
#[derive(Debug, Serialize)]
pub struct ScriptDiff {
    pub old: Option<Side>,
    pub new: Option<Side>,
    /// False when a task runs this script and there is no text of it, so that
    /// nothing is said about its lines.
    pub comparable: bool,
    pub differs: bool,
    pub lines: Vec<(Tag, String)>,
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    /// What was asked for.
    pub asked: Vec<Row>,
    pub variables: Vec<Row>,
    /// How it went.
    pub went: Vec<Row>,
    pub scripts: Vec<ScriptDiff>,
    /// What could not be compared.
    pub notes: Vec<String>,
}

/// A task with what is needed of it besides itself.
pub struct Compared<'a> {
    pub task: &'a Task,
    pub waited_secs: u64,
    pub run_secs: Option<u64>,
    pub script: Option<Script>,
}

fn row(name: impl Into<String>, old: Option<String>, new: Option<String>) -> Row {
    let differs = old != new;
    Row {
        name: name.into(),
        old,
        new,
        differs,
    }
}

fn command(spec: &Spec) -> String {
    match spec.shell {
        true => format!("--shell {}", spec.command_line()),
        false => spec.command_line(),
    }
}

fn asked(old: &Spec, new: &Spec, same_after: bool) -> Vec<Row> {
    let both = |name, of: &dyn Fn(&Spec) -> Option<String>| row(name, of(old), of(new));
    let mut rows = vec![
        both("Command", &|s| Some(command(s))),
        both("Folder", &|s| Some(s.cwd.clone())),
        both("Branch", &|s| s.branch.clone()),
        both("Title", &|s| Some(s.title())),
        both("Needs", &|s| {
            let needs: Vec<String> = s
                .needs
                .iter()
                .map(|n| format!("{n:?}").to_lowercase())
                .collect();
            (!needs.is_empty()).then(|| needs.join(", "))
        }),
        both("--estimate", &|s| s.estimate_secs.map(format_secs)),
        both("--estimator-shell", &|s| s.estimator_shell.clone()),
        both("Priority", &|s| {
            Some(format!("{:?}", s.priority).to_lowercase())
        }),
        both("--repeat", &|s| s.repeat.map(|times| times.to_string())),
        // Last, as it is the one looked at below.
        both("Waits for", &|s| s.after.map(|id| format!("task #{id}"))),
    ];
    // Arguments that join to the same line can still be split differently.
    if old.command != new.command && !rows[0].differs {
        let apart = |s: &Spec| Some(s.command.join("\n"));
        rows[0] = row("Command, one argument a line", apart(old), apart(new));
    }
    // A chain is added again as a whole, so the numbers change but not the tie.
    if same_after && let Some(after) = rows.last_mut() {
        after.differs = false;
    }
    rows.retain(|r| r.old.is_some() || r.new.is_some());
    rows
}

/// Each variable of a task by `name_key`, with its name and what may be shown of it.
/// An inherited value is never shown, only that the task had the variable.
fn variables_of(asked: &impl Asked) -> BTreeMap<String, (String, String)> {
    let spec = asked.spec();
    let mut all: BTreeMap<String, (String, String)> = asked
        .environment()
        .into_iter()
        .map(|(name, _)| (name_key(&name), (name, "inherited".to_string())))
        .collect();
    let mut given: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    // The last folder added is in front, so it is listed first.
    for (name, folder) in spec.prepended.iter().rev() {
        given
            .entry(name_key(name))
            .or_insert_with(|| (name.clone(), Vec::new()))
            .1
            .push(format!("prepend {folder}"));
    }
    for (name, value) in &spec.set_env {
        given.insert(name_key(name), (name.clone(), vec![value.clone()]));
    }
    for (key, (name, lines)) in given {
        all.insert(key, (name, lines.join("\n")));
    }
    all
}

fn variables(old: &impl Asked, new: &impl Asked, notes: &mut Vec<String>) -> Vec<Row> {
    let (before, after) = (variables_of(old), variables_of(new));
    let changed: Option<BTreeSet<String>> = new
        .spec()
        .changed_secrets
        .as_ref()
        .map(|names| names.iter().map(|n| name_key(n)).collect());
    let mut unknown = Vec::new();
    let mut inherited = false;
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let rows = names
        .into_iter()
        .map(|k| {
            let name = &after.get(k).or_else(|| before.get(k)).map(|v| &v.0);
            let name = name.cloned().unwrap_or_default();
            let value = |of: &BTreeMap<String, (String, String)>| of.get(k).map(|v| v.1.clone());
            let mut row = row(name, value(&before), value(&after));
            let both = |wanted: &str| {
                [&row.old, &row.new]
                    .iter()
                    .all(|v| v.as_deref() == Some(wanted))
            };
            inherited |= both("inherited");
            if both(HIDDEN) {
                match &changed {
                    None => unknown.push(row.name.clone()),
                    Some(changed) if changed.contains(k) => {
                        row.new = Some(format!("{HIDDEN} (changed)"));
                        row.differs = true;
                    }
                    Some(_) => {}
                }
            }
            row
        })
        .collect();
    if inherited {
        notes.push(
            "Inherited values are not compared: only the names of the old task's are kept.".into(),
        );
    }
    if !unknown.is_empty() {
        notes.push(format!(
            "It is not known whether these hidden values changed: {}.",
            unknown.join(", ")
        ));
    }
    rows
}

fn went(old: &Compared, new: &Compared) -> Vec<Row> {
    let both = |name, of: &dyn Fn(&Compared) -> Option<String>| row(name, of(old), of(new));
    let mut rows = vec![
        both("State", &|c| Some(c.task.state().label().to_string())),
        both("Exit code", &|c| c.task.exit_code().map(|x| x.to_string())),
        both("Waited", &|c| Some(format_secs(c.waited_secs))),
        both("Ran", &|c| c.run_secs.map(format_secs)),
    ];
    rows.retain(|r| r.old.is_some() || r.new.is_some());
    rows
}

fn side(script: &Script) -> Side {
    let note = match &script.note {
        Some(note) => note.clone(),
        None if script.as_now => "The file as it is now, as the task has not started.".into(),
        None => "The copy from when the task started.".into(),
    };
    Side {
        path: script.path.clone(),
        note,
    }
}

fn script_diff(old: Option<&Script>, new: Option<&Script>) -> ScriptDiff {
    let comparable = [old, new].iter().flatten().all(|s| s.text.is_some());
    // Or a file that only changed its line endings would differ on every line.
    let text = |s: Option<&Script>| {
        s.and_then(|s| s.text.as_deref())
            .unwrap_or_default()
            .replace("\r\n", "\n")
    };
    let (before, after) = (text(old), text(new));
    let lines: Vec<(Tag, String)> = match comparable {
        true => TextDiff::from_lines(&before, &after)
            .iter_all_changes()
            .map(|change| {
                let tag = match change.tag() {
                    ChangeTag::Equal => Tag::Same,
                    ChangeTag::Delete => Tag::Old,
                    ChangeTag::Insert => Tag::New,
                };
                (tag, change.value().trim_end_matches('\n').to_string())
            })
            .collect(),
        false => Vec::new(),
    };
    ScriptDiff {
        old: old.map(side),
        new: new.map(side),
        comparable,
        differs: old.is_none() || new.is_none() || lines.iter().any(|(tag, _)| *tag != Tag::Same),
        lines,
    }
}

/// The scripts that a script calls, and theirs, once for each file.
fn called<'a>(script: &'a Script, into: &mut BTreeMap<&'a str, &'a Script>) {
    for call in &script.calls {
        // A copy with the text wins over a later mention without it.
        let kept = into.entry(&call.path).or_insert(call);
        if kept.text.is_none() {
            *kept = call;
        }
        called(call, into);
    }
}

/// The two scripts the commands name, then those they call, matched by path.
fn scripts(old: Option<&Script>, new: Option<&Script>) -> Vec<ScriptDiff> {
    if old.is_none() && new.is_none() {
        return Vec::new();
    }
    let mut diffs = vec![script_diff(old, new)];
    let (mut before, mut after) = (BTreeMap::new(), BTreeMap::new());
    if let Some(script) = old {
        called(script, &mut before);
    }
    if let Some(script) = new {
        called(script, &mut after);
    }
    // A script that could not be read names none, so those of the other task
    // would all look added or removed.
    if [old, new].iter().flatten().any(|s| s.text.is_none()) {
        return diffs;
    }
    let paths: BTreeSet<&str> = before.keys().chain(after.keys()).copied().collect();
    diffs.extend(
        paths
            .into_iter()
            .map(|path| script_diff(before.get(path).copied(), after.get(path).copied())),
    );
    diffs
}

/// `same_after` says that the new task waits for what was added again from the
/// task that the old one waited for.
pub fn compare(old: &Compared, new: &Compared, same_after: bool) -> Comparison {
    let mut notes = Vec::new();
    let variables = variables(old.task, new.task, &mut notes);
    Comparison {
        asked: asked(&old.task.spec, &new.task.spec, same_after),
        variables,
        went: went(old, new),
        scripts: scripts(old.script.as_ref(), new.script.as_ref()),
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Submission;
    use crate::testing::spec;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    fn script(text: Option<&str>) -> Script {
        Script {
            path: "a.sh".into(),
            text: text.map(str::to_string),
            note: text.is_none().then(|| "no copy".into()),
            as_now: false,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        }
    }

    #[test]
    fn variables_show_what_was_added_removed_and_changed() {
        let old = Submission {
            spec: Spec {
                set_env: map(&[("A", "1"), ("SAME_TOKEN", HIDDEN), ("NEW_TOKEN", HIDDEN)]),
                ..Spec::default()
            },
            env: None,
            env_names: ["A", "GONE", "KEPT", "SAME_TOKEN", "NEW_TOKEN"]
                .map(String::from)
                .to_vec(),
        };
        let mut new = Submission {
            spec: Spec {
                set_env: map(&[("A", "2"), ("SAME_TOKEN", HIDDEN), ("NEW_TOKEN", HIDDEN)]),
                changed_secrets: Some(vec!["NEW_TOKEN".into()]),
                ..Spec::default()
            },
            env: None,
            env_names: ["A", "ADDED", "KEPT", "SAME_TOKEN", "NEW_TOKEN"]
                .map(String::from)
                .to_vec(),
        };
        let differing = |new: &Submission, notes: &mut Vec<String>| {
            variables(&old, new, notes)
                .into_iter()
                .filter(|r| r.differs)
                .map(|r| (r.name, r.old, r.new))
                .collect::<Vec<_>>()
        };
        let some = |text: &str| Some(text.to_string());
        let mut notes = Vec::new();
        assert_eq!(
            differing(&new, &mut notes),
            [
                ("A".to_string(), some("1"), some("2")),
                ("ADDED".to_string(), None, some("inherited")),
                ("GONE".to_string(), some("inherited"), None),
                (
                    "NEW_TOKEN".to_string(),
                    some(HIDDEN),
                    some("**** (changed)")
                ),
            ]
        );
        assert_eq!(notes.len(), 1, "{notes:?}");

        // Nothing is claimed when the old values were gone.
        new.spec.changed_secrets = None;
        notes.clear();
        assert_eq!(differing(&new, &mut notes).len(), 3);
        assert!(
            notes[1].ends_with("changed: NEW_TOKEN, SAME_TOKEN."),
            "{notes:?}"
        );
    }

    #[test]
    fn scripts_are_compared_line_by_line_when_both_have_a_text() {
        let old = script(Some("one\r\ntwo\r\n"));
        let new = script(Some("one\nthree\n"));
        let diff = script_diff(Some(&old), Some(&new));
        let line = |tag, text: &str| (tag, text.to_string());
        assert_eq!(
            diff.lines,
            [
                line(Tag::Same, "one"),
                line(Tag::Old, "two"),
                line(Tag::New, "three")
            ]
        );
        assert!(diff.comparable && diff.differs);
        assert!(!script_diff(Some(&old), Some(&old)).differs);

        let diff = script_diff(Some(&script(None)), Some(&new));
        assert!(!diff.comparable);
        assert!(diff.lines.is_empty());
        assert_eq!(diff.old.unwrap().note, "no copy");
    }

    fn compared<'a>(task: &'a Task, run_secs: Option<u64>) -> Compared<'a> {
        Compared {
            task,
            waited_secs: 0,
            run_secs,
            script: None,
        }
    }

    /// The row of that name, as what each task has.
    fn values<'a>(rows: &'a [Row], name: &str) -> Option<(Option<&'a str>, Option<&'a str>)> {
        rows.iter()
            .find(|r| r.name == name)
            .map(|r| (r.old.as_deref(), r.new.as_deref()))
    }

    #[test]
    fn a_comparison_keeps_what_only_one_task_has() {
        let old = crate::testing::queued(
            1,
            Spec {
                branch: Some("main".into()),
                ..spec(&["make", "test"])
            },
        );
        let mut new = crate::testing::queued(
            2,
            Spec {
                shell: true,
                estimate_secs: Some(60),
                ..spec(&["make", "all"])
            },
        );
        new.force_state(crate::model::State::Failed);
        new.force_exit_code(Some(3));
        let comparison = compare(&compared(&old, Some(5)), &compared(&new, None), false);

        let asked = &comparison.asked;
        assert_eq!(
            values(asked, "Command"),
            Some((Some("make test"), Some("--shell make all")))
        );
        assert_eq!(values(asked, "Branch"), Some((Some("main"), None)));
        let estimate = format_secs(60);
        assert_eq!(
            values(asked, "--estimate"),
            Some((None, Some(estimate.as_str())))
        );
        assert_eq!(values(asked, "Needs"), None);

        let went = &comparison.went;
        assert_eq!(values(went, "Exit code"), Some((None, Some("3"))));
        let ran = format_secs(5);
        assert_eq!(values(went, "Ran"), Some((Some(ran.as_str()), None)));
    }

    #[test]
    fn a_command_split_another_way_is_shown_one_argument_a_line() {
        let command = |old: &[&str], new: &[&str]| asked(&spec(old), &spec(new), false).remove(0);
        let split = command(&["a b"], &["a", "b"]);
        assert_eq!(split.name, "Command, one argument a line");
        assert_eq!(
            (split.old.as_deref(), split.new.as_deref(), split.differs),
            (Some("a b"), Some("a\nb"), true)
        );
        assert_eq!(command(&["a b"], &["a b"]).name, "Command");
        assert_eq!(command(&["a"], &["b"]).name, "Command");
    }

    #[test]
    fn a_script_says_which_text_of_it_is_shown() {
        let mut shown = script(Some("one\n"));
        assert_eq!(side(&shown).note, "The copy from when the task started.");
        shown.as_now = true;
        assert_eq!(
            side(&shown).note,
            "The file as it is now, as the task has not started."
        );
    }

    #[test]
    fn called_scripts_are_compared_when_only_one_task_has_them() {
        let mut caller = script(Some(""));
        caller.calls = vec![Script {
            path: "b.sh".into(),
            ..script(Some(""))
        }];
        for (old, new) in [(Some(&caller), None), (None, Some(&caller))] {
            let diffs = scripts(old, new);
            let paths: Vec<&str> = diffs
                .iter()
                .filter_map(|d| d.old.as_ref().or(d.new.as_ref()))
                .map(|side| side.path.as_str())
                .collect();
            assert_eq!(paths, ["a.sh", "b.sh"]);
            // Even an empty script differs from none.
            assert!(diffs.iter().all(|d| d.differs && d.lines.is_empty()));
        }
        assert!(scripts(None, None).is_empty());
    }
}

#[cfg(test)]
mod properties {
    use crate::model::Submission;
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;
    use crate::model::{Priority, Resource, State};
    use crate::testing;

    const PIECES: &[&str] = &["a", "echo ", " ", "\t", "\n", "\r", "\r\n"];

    fn text() -> impl Strategy<Value = String> {
        crate::testing::text(PIECES)
    }

    /// Few names and values, so that one variable is often named in more than
    /// one way, also in another case, and often has a hidden value.
    fn name() -> impl Strategy<Value = String> {
        select(vec!["A", "a", "PATH", "Path", "TOKEN", "api_key"]).prop_map(str::to_string)
    }

    fn value() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(HIDDEN.to_string()),
            select(vec!["", "1", "inherited"]).prop_map(str::to_string),
            text(),
        ]
    }

    fn spec() -> impl Strategy<Value = Submission> {
        let command = (
            proptest::collection::vec(text(), 0..4),
            any::<bool>(),
            text(),
            proptest::option::of(text()),
            proptest::option::of(text()),
        );
        let asked = (
            proptest::collection::vec(
                select(vec![Resource::Cpu, Resource::Gpu, Resource::Disk]),
                0..4,
            ),
            proptest::option::of(any::<u64>()),
            proptest::option::of(text()),
            select(vec![Priority::Normal, Priority::Low]),
            proptest::option::of(any::<u64>()),
        );
        let environment = (
            proptest::option::of(proptest::collection::btree_map(name(), value(), 0..6)),
            proptest::collection::vec(name(), 0..6),
            proptest::collection::btree_map(name(), value(), 0..6),
            proptest::collection::vec((name(), text()), 0..4),
            // What `resubmit` records when nothing changed: no name, or nothing
            // at all when the old values were gone.
            proptest::option::of(Just(Vec::new())),
        );
        (command, asked, environment).prop_map(|(command, asked, environment)| {
            let (command, shell, cwd, name, branch) = command;
            let (needs, estimate_secs, estimator_shell, priority, after) = asked;
            let (env, env_names, set_env, prepended, changed_secrets) = environment;
            let spec = Spec {
                command,
                shell,
                cwd,
                name,
                branch,
                needs,
                estimate_secs,
                estimator_shell,
                priority,
                after,
                set_env,
                prepended,
                changed_secrets,
                ..Spec::default()
            };
            Submission {
                spec,
                env,
                env_names,
            }
        })
    }

    fn task() -> impl Strategy<Value = Task> {
        let state = select(vec![
            State::Queued,
            State::Running,
            State::Succeeded,
            State::Failed,
            State::Cancelled,
            State::Interrupted,
        ]);
        (any::<u64>(), spec(), state, any::<Option<i32>>()).prop_map(
            |(id, spec, state, exit_code)| {
                let mut task = testing::task(id, state, spec);
                // Only a task that failed can have ended with any code.
                if state == State::Failed {
                    task.force_exit_code(exit_code);
                }
                task
            },
        )
    }

    /// A script and those it calls. Few paths, so that one is often called more
    /// than once, with and without its text.
    fn script() -> impl Strategy<Value = Script> {
        let alone = (
            select(vec!["a.sh", "b.cmd", "c.py"]),
            proptest::option::of(text()),
            proptest::option::of(text()),
            any::<bool>(),
        )
            .prop_map(|(path, text, note, as_now)| Script {
                path: path.to_string(),
                text,
                note,
                as_now,
                calls: Vec::new(),
                line: None,
                again: Vec::new(),
                own_process: false,
            })
            .boxed();
        alone.clone().prop_recursive(3, 12, 3, move |inner| {
            (alone.clone(), proptest::collection::vec(inner, 0..4))
                .prop_map(|(script, calls)| Script { calls, ..script })
        })
    }

    proptest! {
        #[test]
        fn a_task_compared_with_itself_shows_no_difference(
            task in task(),
            waited_secs in any::<u64>(),
            run_secs in any::<Option<u64>>(),
            script in proptest::option::of(script()),
            same_after in any::<bool>(),
        ) {
            let compared = || Compared {
                task: &task,
                waited_secs,
                run_secs,
                script: script.clone(),
            };
            let comparison = compare(&compared(), &compared(), same_after);
            let rows = comparison
                .asked
                .iter()
                .chain(&comparison.variables)
                .chain(&comparison.went);
            for row in rows {
                prop_assert!(!row.differs && row.old == row.new, "{row:?}");
            }
            for diff in &comparison.scripts {
                prop_assert!(!diff.differs, "{diff:?}");
                prop_assert!(diff.lines.iter().all(|(tag, _)| *tag == Tag::Same), "{diff:?}");
            }
        }
    }
}
