//! The calls whose file the text of a script does not tell, such as after a
//! change of folder, filled in once a task has finished from the processes that
//! were seen to run. Only a file that can be no other is taken.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::calls;
use crate::graph;
use crate::processes::Tree;
use crate::script::{self, Ctx, OWN, Script};
use crate::wrappers;

/// So that a script with very many changes of folder does not take long.
const FOLDERS: usize = 64;

/// Each call that could be filled in, by how the text names it.
pub(crate) type Found = BTreeMap<String, Script>;

fn each(script: &Script, visit: &mut impl FnMut(&Script)) {
    visit(script);
    for call in &script.calls {
        each(call, visit);
    }
}

/// The folders that the scripts can have been in: the task's, and those that
/// their changes of folder lead to. The second value is false when one of the
/// changes leads where the text does not say.
fn folders(script: &Script, ctx: &Ctx) -> (Vec<PathBuf>, bool) {
    let mut folders = vec![ctx.file("")];
    let mut told = true;
    each(script, &mut |script| {
        let path = Path::new(&script.path);
        let Some(text) = &script.text else {
            return;
        };
        let Some(dialect) = calls::language(path, text) else {
            return;
        };
        let own = path.parent().unwrap_or(Path::new("")).display().to_string();
        for line in calls::lines(text, dialect) {
            for words in calls::statements(&line, dialect) {
                // Such as `start /d` and `-WorkingDirectory`.
                told &= !wrappers::inner(&words, dialect).moved
                    && !words.iter().any(|w| {
                        let w = w.to_ascii_lowercase();
                        w == "-wd" || w.starts_with("-workingdirectory")
                    });
                if !script::changes_folder(&words[0]) {
                    continue;
                }
                let to: Vec<String> = words[1..]
                    .iter()
                    .filter(|w| !w.starts_with('-') && !w.eq_ignore_ascii_case("/d"))
                    .map(|w| w.replace(OWN, &own))
                    .collect();
                match &to[..] {
                    [to] if !to.contains(['$', '%', '!', '~', '*', '?']) => {
                        let next: Vec<PathBuf> = folders
                            .iter()
                            .map(|folder| folder.join(to).components().collect())
                            .collect();
                        for folder in next {
                            if folders.len() < FOLDERS && !folders.contains(&folder) {
                                folders.push(folder);
                            }
                        }
                    }
                    _ => told = false,
                }
            }
        }
    });
    (folders, told)
}

/// The one file that a word of a command line can mean.
fn only_file(word: &str, folders: &[PathBuf], told: bool) -> Option<PathBuf> {
    let relative = !Path::new(word).is_absolute();
    if relative && !told {
        return None;
    }
    // Arguments may be written for Windows on any system.
    let word = if cfg!(windows) {
        word.to_string()
    } else {
        word.replace('\\', "/")
    };
    let mut files: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for folder in folders {
        let file: PathBuf = folder.join(&word).components().collect();
        if file.is_file() {
            let same = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            files.entry(same).or_insert(file);
        }
    }
    (files.len() == 1)
        .then(|| files.into_values().next())
        .flatten()
}

/// Reads the files that the processes show the unnamed calls of a script to
/// have run.
pub(crate) fn find(script: &Script, tree: &Tree, ctx: &Ctx) -> Found {
    let mut written = BTreeSet::new();
    each(script, &mut |script| {
        if script.unresolved() {
            written.insert(script.path.clone());
        }
    });
    let mut found = Found::new();
    if written.is_empty() {
        return found;
    }
    let (folders, told) = folders(script, ctx);
    // For each call, the files its runs were of. `None` for a run that cannot
    // be placed, which leaves it unknown which file the call means.
    let mut ran: BTreeMap<&str, BTreeSet<Option<PathBuf>>> = BTreeMap::new();
    for word in graph::script_runs(tree, ctx) {
        let file = graph::key(&word);
        let mut can = written
            .iter()
            .filter(|w| graph::can_name(&graph::key(w), &file));
        if let (Some(one), None) = (can.next(), can.next()) {
            ran.entry(one)
                .or_default()
                .insert(only_file(&word, &folders, told));
        }
    }
    for (name, files) in ran {
        let mut files = files.into_iter();
        let (Some(Some(file)), None) = (files.next(), files.next()) else {
            continue;
        };
        let mut ctx = ctx.clone();
        // It may have run in a folder other than the task's.
        ctx.moved = folders.len() > 1 || !told;
        let mut read = calls::tree(&file, ctx, true);
        if read.text.is_some() {
            read.note = Some(script::FOUND.into());
            found.insert(name.to_string(), read);
        }
    }
    found
}

/// Puts the files that were found in the places of the calls that name them.
pub(crate) fn apply(script: &mut Script, found: &Found) {
    fill(script, found, &mut BTreeSet::new());
}

fn fill(script: &mut Script, found: &Found, filled: &mut BTreeSet<String>) {
    if script.unresolved()
        && let Some(file) = found.get(&script.path)
    {
        let (line, own_process) = (script.line, script.own_process);
        let again = std::mem::take(&mut script.again);
        // Once is enough: a tree shows each script once.
        if filled.insert(script.path.clone()) {
            *script = file.clone();
        } else {
            script.path = file.path.clone();
            script.note = Some("Shown elsewhere in this tree.".into());
        }
        (script.line, script.own_process) = (line, own_process);
        script.again = again;
        return;
    }
    for call in &mut script.calls {
        fill(call, found, filled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Spec;
    use crate::processes::Entry;
    use crate::testing::Folder;

    fn ran(commands: &[&str]) -> Tree {
        let entry = |parent, command: &str| Entry {
            pid: 1,
            parent,
            name: command.split(' ').next().unwrap_or_default().into(),
            command: command.into(),
            started_ms: 1,
            ended_ms: Some(2),
            left_running: false,
        };
        let mut processes = vec![entry(None, "cmd /c job.cmd")];
        processes.extend(commands.iter().map(|c| entry(Some(0), c)));
        Tree {
            processes,
            ..Tree::default()
        }
    }

    /// What is found for a job with these lines, among these files.
    fn found(folder: &Folder, lines: &str, files: &[&str], commands: &[&str]) -> Script {
        for file in files {
            folder.write(file, "echo built");
        }
        let job = folder.write("job.cmd", lines);
        let ctx = script::context(&crate::model::Submission::from(Spec {
            cwd: folder.path().display().to_string(),
            ..Spec::default()
        }));
        let mut script = calls::tree(&job, ctx.clone(), false);
        let found = find(&script, &ran(commands), &ctx);
        apply(&mut script, &found);
        script
    }

    const BUILD: &str = "powershell -File scripts/build.ps1";

    #[test]
    fn a_script_run_after_a_change_of_folder_is_found() {
        let folder = Folder::new();
        let lines = format!("cd sub\n{BUILD}");
        let job = found(&folder, &lines, &["sub/scripts/build.ps1"], &[BUILD]);
        let build = &job.calls[0];
        assert!(
            build
                .path
                .replace('\\', "/")
                .ends_with("sub/scripts/build.ps1")
        );
        assert_eq!(build.text.as_deref(), Some("echo built"));
        assert_eq!(build.note.as_deref(), Some(script::FOUND));
        assert_eq!(build.line, Some(2));
        let job = found(
            &folder,
            &format!("{lines}\n{BUILD}"),
            &["sub/scripts/build.ps1"],
            &[BUILD],
        );
        assert_eq!(job.calls[0].again, [3]);
    }

    #[test]
    fn neither_of_two_files_is_picked() {
        let folder = Folder::new();
        let lines = format!("cd sub\n{BUILD}");
        let files = ["scripts/build.ps1", "sub/scripts/build.ps1"];
        let job = found(&folder, &lines, &files, &[BUILD]);
        assert!(job.calls[0].unresolved());
    }

    #[test]
    fn nothing_is_picked_from_a_folder_the_text_does_not_tell() {
        for change in [
            "cd %WHERE%",
            "start /d sub cmd /c echo",
            "powershell -wd sub -Command echo",
            "powershell -WorkingDirectory sub -Command echo",
        ] {
            let folder = Folder::new();
            let lines = format!("cd sub\n{change}\n{BUILD}");
            let job = found(&folder, &lines, &["sub/scripts/build.ps1"], &[BUILD]);
            assert!(job.calls.iter().all(|c| c.text.is_none()), "{change}");
        }
    }

    #[test]
    fn the_options_of_a_change_of_folder_are_no_folder() {
        for change in ["cd /d sub", "Set-Location -Path sub"] {
            let folder = Folder::new();
            let lines = format!("{change}\n{BUILD}");
            let job = found(&folder, &lines, &["sub/scripts/build.ps1"], &[BUILD]);
            assert!(job.calls[0].text.is_some(), "{change}");
        }
    }

    #[test]
    fn each_folder_is_listed_once_and_not_without_end() {
        let folders_of = |lines: &str| {
            let folder = Folder::new();
            let job = folder.write("job.cmd", lines);
            let ctx = script::context(&crate::model::Submission::from(Spec {
                cwd: folder.path().display().to_string(),
                ..Spec::default()
            }));
            folders(&Script::read(&job), &ctx).0.len()
        };
        assert_eq!(folders_of("cd .\ncd ."), 1);
        let many: String = (0..100).map(|i| format!("cd d{i}\n")).collect();
        assert_eq!(folders_of(&many), FOLDERS);
    }

    #[test]
    fn what_a_found_script_calls_is_told_only_from_a_known_folder() {
        const VARIABLE: &str = "cmd /c %NAME%.cmd";
        for (lines, told) in [
            (VARIABLE.to_string(), true),
            (format!("cd .\n{VARIABLE}"), true),
            (format!("cd sub\n{VARIABLE}"), false),
        ] {
            let folder = Folder::new();
            folder.write("inner.cmd", "echo inner");
            folder.write("tool.cmd", "call inner.cmd");
            let job = folder.write("job.cmd", &lines);
            let ctx = script::context(&crate::model::Submission::from(Spec {
                cwd: folder.path().display().to_string(),
                ..Spec::default()
            }));
            let script = calls::tree(&job, ctx.clone(), false);
            let found = find(&script, &ran(&["cmd /c tool.cmd"]), &ctx);
            let inner = &found["%NAME%.cmd"].calls[0];
            assert_eq!(inner.text.is_some(), told, "{lines}");
        }
    }

    #[test]
    fn a_call_that_no_process_shows_stays_unknown() {
        let folder = Folder::new();
        let lines = format!("cd sub\n{BUILD}");
        let job = found(&folder, &lines, &["sub/scripts/build.ps1"], &["ninja"]);
        assert!(job.calls[0].unresolved());
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{apply, find};
    use crate::calls;
    use crate::graph::{self, Progress};
    use crate::model::{Spec, State};
    use crate::processes::{Entry, Tree};
    use crate::script;
    use crate::testing::Folder;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// However deep the folder a job goes to, and whichever of its folders
        /// also hold a file of that name: the graph says the script ran as
        /// often as it did, and shows its text only if just one file fits.
        #[test]
        fn a_finished_graph_has_what_ran_after_changes_of_folder(
            depth in 1..4usize,
            other in proptest::option::of(0..4usize),
            runs in 1..4u64,
        ) {
            let folder = Folder::new();
            let mut lines = String::new();
            let mut inside = String::new();
            let mut other_is_there = false;
            for level in 0..depth {
                lines.push_str(&format!("cd d{level}\n"));
                if other == Some(level) {
                    folder.write(&format!("{inside}tool.cmd"), "echo other");
                    other_is_there = true;
                }
                inside.push_str(&format!("d{level}/"));
            }
            folder.write(&format!("{inside}tool.cmd"), "echo tool");
            lines.push_str("cmd /c tool.cmd\n");
            let job = folder.write("job.cmd", &lines);

            let mut task = crate::testing::queued(1, Spec {
                command: vec!["cmd".into(), "/c".into(), "job.cmd".into()],
                cwd: folder.path().display().to_string(),
                ..Spec::default()
            });
            task.force_state(State::Succeeded);
            task.force_started(Some(0));
            task.force_finished(100);
            let entry = |parent, command: &str, at: u64| Entry {
                pid: 1,
                parent,
                name: "cmd".into(),
                command: command.into(),
                started_ms: at,
                ended_ms: Some(at + 5),
                left_running: false,
            };
            let mut processes = vec![entry(None, "cmd /c job.cmd", 0)];
            processes.extend((0..runs).map(|i| entry(Some(0), "cmd /c tool.cmd", 10 * (i + 1))));
            let tree = Tree { processes, ..Tree::default() };

            let ctx = script::context(&task);
            let mut script = calls::tree(&job, ctx.clone(), false);
            let found = find(&script, &tree, &ctx);
            apply(&mut script, &found);
            let graph = graph::build(&script, Some(&tree), &task, 100);

            prop_assert_eq!(found.len(), usize::from(!other_is_there));
            prop_assert_eq!(
                script.calls[0].text.as_deref(),
                (!other_is_there).then_some("echo tool")
            );
            let tool: Vec<_> = graph
                .nodes
                .iter()
                .filter(|n| n.path.ends_with("tool.cmd") && n.runs > 0)
                .collect();
            prop_assert_eq!(tool.len(), 1, "{:?}", graph.nodes);
            prop_assert_eq!(tool[0].state, Progress::Done);
            prop_assert_eq!(tool[0].runs, runs as u32);
            prop_assert_eq!(tool[0].ran_ms, Some(5 * runs));
        }
    }
}
