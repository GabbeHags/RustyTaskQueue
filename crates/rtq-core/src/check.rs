//! What of a queue folder cannot be read, for `rtq check` and for an update.
//! It changes nothing, and quotes no command line, variable or task output.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config_version;
use crate::deny::Refusal;
use crate::formats::{self, Format, Unreadable};
use crate::found::Found;
use crate::lookup::FileCopy;
use crate::model::Task;
use crate::processes::Tree;
use crate::script::Script;
use crate::store::{FoundFile, HistoryEntry, PartEntry, Store};
use crate::usage::Usage;

/// Something that cannot be read. `rtq update` reads this from the new program,
/// so a field may be added but never changed or removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// Where it is in the queue folder, with `/` between the parts.
    pub file: String,
    /// The line, in a file of one entry a line.
    #[serde(default)]
    pub line: Option<u64>,
    pub why: String,
}

impl Problem {
    /// Whether the two are about the same thing, whatever each says of it.
    pub(crate) fn same_thing(&self, other: &Problem) -> bool {
        (&self.file, self.line) == (&other.file, other.line)
    }

    /// Whether it is the settings, without which rtq does not start.
    pub(crate) fn is_settings(&self) -> bool {
        self.file == SETTINGS
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}, line {line}: {}", self.file, self.why),
            None => write!(f, "{}: {}", self.file, self.why),
        }
    }
}

/// What `rtq check --json` prints.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub problems: Vec<Problem>,
}

const SETTINGS: &str = "config.toml";

type Read = fn(&Format, &Path, &[u8]) -> Result<(), Unreadable>;

fn reads<T: DeserializeOwned>(
    format: &Format,
    path: &Path,
    bytes: &[u8],
) -> Result<(), Unreadable> {
    formats::decode::<T>(format, path, bytes).map(drop)
}

/// The files of a task, with what each is read as.
const OF_A_TASK: [(Format, Read); formats::OF_A_TASK.len()] = [
    (formats::TASK, reads::<Task>),
    (formats::SCRIPT, reads::<Script>),
    (formats::CHAIN, reads::<Script>),
    (formats::ESTIMATOR_SCRIPT, reads::<Script>),
    (formats::FOUND, reads::<FoundFile<Found>>),
    (formats::ENV_FILE, reads::<FileCopy>),
    (formats::REFUSAL, reads::<Refusal>),
    (formats::PROCESSES, reads::<Tree>),
    (formats::USAGE, reads::<Usage>),
];

/// Reads everything that rtq keeps in the folder of `store`.
pub fn check(store: &Store) -> Report {
    let mut problems = Vec::new();
    settings(store, &mut problems);
    tasks(store, &mut problems);
    lines::<HistoryEntry>(store, &formats::HISTORY, &mut problems);
    lines::<PartEntry>(store, &formats::PARTS, &mut problems);
    Report { problems }
}

/// The content of a file of the folder; `None` when there is none.
fn bytes(store: &Store, file: &str, problems: &mut Vec<Problem>) -> Option<Vec<u8>> {
    match fs::read(store.home.join(file)) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            problems.push(problem(file, None, format!("it cannot be opened: {e}")));
            None
        }
    }
}

fn problem(file: &str, line: Option<u64>, why: String) -> Problem {
    Problem {
        file: file.to_string(),
        line,
        why,
    }
}

fn settings(store: &Store, problems: &mut Vec<Problem>) {
    let Some(bytes) = bytes(store, SETTINGS, problems) else {
        return;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        problems.push(problem(SETTINGS, None, "it is not text".into()));
        return;
    };
    let path = store.config_file();
    let Err(e) = config_version::parse(&path, &text, config_version::STEPS) else {
        return;
    };
    // Without the lines of the file that the whole error shows.
    let why = if let Some(why) = e.downcast_ref::<Unreadable>() {
        why.why()
    } else if let Some(e) = e.downcast_ref::<toml::de::Error>() {
        match e.span() {
            Some(span) => {
                let line = text[..span.start].matches('\n').count() + 1;
                format!("line {line}: {}", e.message())
            }
            None => e.message().to_string(),
        }
    } else {
        e.root_cause().to_string()
    };
    problems.push(problem(SETTINGS, None, why));
}

fn tasks(store: &Store, problems: &mut Vec<Problem>) {
    let ids = match store.task_ids() {
        Ok(ids) => ids,
        Err(e) => {
            problems.push(problem("tasks", None, format!("it cannot be listed: {e}")));
            return;
        }
    };
    for id in ids {
        for (format, read) in &OF_A_TASK {
            let file = format!("tasks/{id}/{}", format.file);
            let Some(bytes) = bytes(store, &file, problems) else {
                continue;
            };
            let path = store.task_dir(id).join(format.file);
            if let Err(why) = read(format, &path, &bytes) {
                problems.push(problem(&file, None, why.why()));
            }
        }
    }
}

fn lines<T: DeserializeOwned>(store: &Store, format: &Format, problems: &mut Vec<Problem>) {
    let Some(text) = bytes(store, format.file, problems) else {
        return;
    };
    let path = store.home.join(format.file);
    for (number, line) in (1..).zip(text.split(|&b| b == b'\n')) {
        if line.is_empty() {
            continue;
        }
        if let Err(why) = reads::<T>(format, &path, line) {
            problems.push(problem(format.file, Some(number), why.why()));
        }
    }
}

/// The tasks that have a folder, in order.
impl Store {
    pub(crate) fn task_ids(&self) -> std::io::Result<BTreeSet<u64>> {
        let entries = match fs::read_dir(self.home.join("tasks")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(e) => return Err(e),
        };
        Ok(entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::Spec;
    use crate::testing::Folder;

    pub(crate) fn store(folder: &Folder) -> Store {
        Store {
            home: folder.path().to_path_buf(),
        }
    }

    /// Every file of one task, the settings and both histories, as rtq writes
    /// them, with `text` wherever the user's own words go.
    pub(crate) fn fill(store: &Store, id: u64, text: &str) {
        let spec = Spec {
            command: vec![text.to_string()],
            name: Some(text.to_string()),
            ..Spec::default()
        };
        store.save_task(&Task::new(id, spec)).unwrap();
        let script = Script {
            path: text.into(),
            text: Some(text.into()),
            note: None,
            as_now: false,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        };
        store.save_script(id, &script).unwrap();
        store.save_chain(id, &script).unwrap();
        store.save_estimator_script(id, &script).unwrap();
        store.save_found(id, &Found::default()).unwrap();
        let file = FileCopy {
            path: text.into(),
            text: text.into(),
        };
        store.save_env_file(id, &file).unwrap();
        let refusal = Refusal {
            path: text.into(),
            text: Some(text.into()),
            forced: false,
            matched: None,
        };
        store.save_refusal(id, &refusal).unwrap();
        store.save_processes(id, &Tree::default()).unwrap();
        store.save_usage(id, &Usage::default()).unwrap();
        store.set_config("env_file", "").unwrap();
        store.record_run(text, 1, 1).unwrap();
        store.record_parts(&[(text.to_string(), 2)], 1).unwrap();
    }

    /// The files that `fill` writes, for the task 1.
    pub(crate) fn files() -> Vec<String> {
        let of_task = OF_A_TASK
            .iter()
            .map(|(format, _)| format!("tasks/1/{}", format.file));
        [SETTINGS, formats::HISTORY.file, formats::PARTS.file]
            .map(String::from)
            .into_iter()
            .chain(of_task)
            .collect()
    }

    fn found(store: &Store) -> Vec<String> {
        check(store)
            .problems
            .iter()
            .map(|p| p.to_string())
            .collect()
    }

    #[test]
    fn every_kind_of_file_of_a_task_is_checked() {
        let checked: Vec<&str> = OF_A_TASK.iter().map(|(format, _)| format.file).collect();
        let stored: Vec<&str> = formats::OF_A_TASK.iter().map(|f| f.file).collect();
        assert_eq!(checked, stored);
    }

    #[test]
    fn a_folder_that_is_not_there_or_is_empty_passes() {
        let folder = Folder::new();
        assert_eq!(found(&store(&folder)), [""; 0]);
        let none = Store {
            home: folder.path().join("none"),
        };
        assert_eq!(found(&none), [""; 0]);
        assert!(!none.home.exists());
    }

    #[test]
    fn each_thing_that_cannot_be_read_is_named_with_why() {
        let folder = Folder::new();
        let store = store(&folder);
        folder.write("config.toml", "version = 1\nweb_port = \"hunter2\"\n");
        folder.write("tasks/10/task.json", "{");
        folder.write("tasks/2/script.json", r#"{"format_version":9}"#);
        folder.write("tasks/2/usage.json/a folder", "");
        folder.write("tasks/not a task/task.json", "{");
        let line = r#"{"key":"a","secs":1,"at_ms":1}"#;
        folder.write("history.jsonl", &format!("{line}\n\nhalf\n{line}\n"));
        folder.write("parts.jsonl", r#"{"format_version":2}"#);
        let found = found(&store);
        let wanted = [
            "config.toml: line 2: invalid type: string \"hunter2\", expected u16".to_string(),
            format!(
                "tasks/2/script.json: format version 9 is not supported: rtq {} supports version 1",
                crate::VERSION
            ),
            "tasks/2/usage.json: it cannot be opened: ".to_string(),
            "tasks/10/task.json: it ends too soon (line 1, column 1)".to_string(),
            "history.jsonl, line 3: it is not JSON (line 1, column 1)".to_string(),
            format!(
                "parts.jsonl, line 1: format version 2 is not supported: rtq {} supports version 1",
                crate::VERSION
            ),
        ];
        assert_eq!(found.len(), wanted.len(), "{found:#?}");
        for (found, wanted) in found.iter().zip(&wanted) {
            assert!(found.starts_with(wanted), "{found} is not {wanted}");
        }
    }

    #[test]
    fn settings_of_a_newer_rtq_and_ones_that_are_not_text_are_named() {
        let folder = Folder::new();
        let store = store(&folder);
        folder.write("config.toml", "version = 9\n");
        let wanted = format!(
            "config.toml: config version 9 is not supported: rtq {} supports version 1",
            crate::VERSION
        );
        assert_eq!(found(&store), [wanted]);
        folder.write("config.toml", "version = \"one\"\n");
        let said = found(&store).remove(0);
        assert!(said.contains("version is a whole number from 1"), "{said}");
        fs::write(folder.path().join("config.toml"), [0xff, 0xfe]).unwrap();
        assert_eq!(found(&store), ["config.toml: it is not text"]);
    }

    #[test]
    fn a_task_list_that_cannot_be_read_is_named() {
        let folder = Folder::new();
        folder.write("tasks", "not a folder");
        let said = found(&store(&folder)).remove(0);
        assert!(said.starts_with("tasks: it cannot be listed: "), "{said}");
    }

    #[test]
    fn what_a_check_prints_is_read_with_more_in_it() {
        let text = r#"{"problems":[{"file":"a","why":"b","new":1}],"more":true}"#;
        let report: Report = serde_json::from_str(text).unwrap();
        assert_eq!(report.problems, [problem("a", None, "b".into())]);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::tests::{files, fill, store};
    use super::*;
    use crate::testing::{Folder, text};

    const PIECES: &[&str] = &["\n", "\"", "\\", "{", "}", " ", "é", "format_version"];

    /// Every file of the folder, with what it holds.
    fn contents(folder: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut all = Vec::new();
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => all.extend(contents(&path)),
                false => all.push((path.clone(), fs::read(path).unwrap())),
            }
        }
        all.sort();
        all
    }

    proptest! {
        // Every case writes files.
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn whatever_rtq_writes_passes_and_is_left_as_it_is(
            said in text(PIECES),
            ids in proptest::collection::btree_set(1..50u64, 1..4),
        ) {
            let folder = Folder::new();
            let store = store(&folder);
            for id in ids {
                fill(&store, id, &said);
            }
            let before = contents(folder.path());
            prop_assert_eq!(check(&store).problems, Vec::new());
            prop_assert_eq!(contents(folder.path()), before);
        }

        /// Whichever file is damaged, it is the one that is named, and no
        /// secret in it is quoted.
        #[test]
        fn a_damaged_file_is_the_one_named(file in select(files()), cut in 1..20usize) {
            let folder = Folder::new();
            let store = store(&folder);
            fill(&store, 1, "hunter2");
            let path = folder.path().join(&file);
            // Too little of it to be read, whatever its kind.
            let mut bytes = fs::read(&path).unwrap();
            bytes.truncate(cut.min(bytes.len() / 2));
            bytes.extend_from_slice(b"[\"hunter2\"");
            fs::write(&path, &bytes).unwrap();
            let problems = check(&store).problems;
            prop_assert_eq!(problems.len(), 1, "{:?}", problems);
            prop_assert_eq!(&problems[0].file, &file);
            if file != SETTINGS {
                prop_assert!(!problems[0].why.contains("hunter2"), "{:?}", problems);
            }
        }
    }
}
