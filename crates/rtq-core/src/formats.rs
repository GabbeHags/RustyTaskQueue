//! The version of each file that rtq stores, how an older one is brought up to
//! date, and why one cannot be read.
//!
//! A version goes up when older files need converting, or when an older rtq
//! would misread the new ones; a new field with a default needs none. With it
//! comes one step, from the version before. CI compares these numbers with
//! those of the latest release, so keep each on a line of its own.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CONFIG_VERSION: u32 = 1;
pub const TASK_VERSION: u32 = 1;
pub const SCRIPT_VERSION: u32 = 1;
pub const CHAIN_VERSION: u32 = 1;
pub const ESTIMATOR_SCRIPT_VERSION: u32 = 1;
pub const FOUND_VERSION: u32 = 1;
pub const ENV_FILE_VERSION: u32 = 1;
pub const REFUSAL_VERSION: u32 = 1;
pub const PROCESSES_VERSION: u32 = 1;
pub const USAGE_VERSION: u32 = 1;
pub const HISTORY_VERSION: u32 = 1;
pub const PARTS_VERSION: u32 = 1;
pub const DAEMON_VERSION: u32 = 1;
pub const UPDATE_VERSION: u32 = 1;

/// What says the version in a JSON file. Not `version`, which `daemon.json`
/// already uses for the version of the program.
const KEY: &str = "format_version";

/// Changes a file of one version into one of the next.
pub(crate) type Step = fn(&mut Map<String, Value>);

/// One kind of JSON file, or of line in a file of one entry a line.
#[derive(Clone, Copy)]
pub(crate) struct Format {
    pub file: &'static str,
    pub version: u32,
    /// The first is from version 1 to 2.
    pub steps: &'static [Step],
    /// Lays out a file without a version as version 1 is, where that differs.
    pub unversioned: Option<Step>,
    /// An older rtq reads a newer one too, as an update needs: what it uses is
    /// only ever added to.
    pub forward: bool,
}

const fn format(file: &'static str, version: u32) -> Format {
    Format {
        file,
        version,
        steps: &[],
        unversioned: None,
        forward: false,
    }
}

pub(crate) const TASK: Format = format("task.json", TASK_VERSION);
pub(crate) const SCRIPT: Format = format("script.json", SCRIPT_VERSION);
pub(crate) const CHAIN: Format = format("chain.json", CHAIN_VERSION);
pub(crate) const ESTIMATOR_SCRIPT: Format =
    format("estimator_script.json", ESTIMATOR_SCRIPT_VERSION);
pub(crate) const FOUND: Format = Format {
    // Without a version it was a map of the calls alone, where a key for the
    // version could have been the name of a script.
    unversioned: Some(|file| {
        let calls = std::mem::take(file);
        file.insert("calls".into(), Value::Object(calls));
    }),
    ..format("found.json", FOUND_VERSION)
};
pub(crate) const ENV_FILE: Format = format("env_file.json", ENV_FILE_VERSION);
pub(crate) const REFUSAL: Format = format("refusal.json", REFUSAL_VERSION);
pub(crate) const PROCESSES: Format = format("processes.json", PROCESSES_VERSION);
pub(crate) const USAGE: Format = format("usage.json", USAGE_VERSION);
pub(crate) const HISTORY: Format = format("history.jsonl", HISTORY_VERSION);
pub(crate) const PARTS: Format = format("parts.jsonl", PARTS_VERSION);
pub(crate) const DAEMON: Format = Format {
    forward: true,
    ..format("daemon.json", DAEMON_VERSION)
};
pub(crate) const UPDATE: Format = Format {
    forward: true,
    ..format("update.json", UPDATE_VERSION)
};

/// The files that a task's folder can hold, apart from its log.
pub(crate) const OF_A_TASK: [Format; 9] = [
    TASK,
    SCRIPT,
    CHAIN,
    ESTIMATOR_SCRIPT,
    FOUND,
    ENV_FILE,
    REFUSAL,
    PROCESSES,
    USAGE,
];

/// Why a stored file cannot be read. It quotes nothing from the file, which may
/// hold secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreadable {
    /// Written by a newer rtq, so it is left as it is.
    Newer {
        path: PathBuf,
        version: u64,
        supported: u32,
    },
    /// Its version is known, or cannot be told, and it is not what it should be.
    Damaged { path: PathBuf, why: String },
}

impl Unreadable {
    /// What is wrong, for where the file is named already.
    pub(crate) fn why(&self) -> String {
        match self {
            Unreadable::Newer {
                path,
                version,
                supported,
            } => {
                let supported = versions(*supported);
                let what = match is_settings(path) {
                    true => "config version",
                    false => "format version",
                };
                format!(
                    "{what} {version} is not supported: rtq {} supports {supported}",
                    crate::VERSION
                )
            }
            Unreadable::Damaged { why, .. } => why.clone(),
        }
    }
}

/// The versions up to `latest`, in words.
fn versions(latest: u32) -> String {
    match latest {
        1 => "version 1".into(),
        latest => format!("versions 1 to {latest}"),
    }
}

fn is_settings(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "config.toml")
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Unreadable::Newer {
                path,
                version,
                supported,
            } => {
                let supported = versions(*supported);
                let (what, then) = match is_settings(path) {
                    true => ("config version", "Update rtq, or restore a backup."),
                    false => ("format version", "It needs a newer rtq."),
                };
                write!(
                    f,
                    "{what} {version} of {} is not supported: rtq {} supports {supported}. {then}",
                    path.display(),
                    crate::VERSION
                )
            }
            Unreadable::Damaged { path, why } => {
                write!(f, "{} is damaged: {why}", path.display())
            }
        }
    }
}

impl std::error::Error for Unreadable {}

/// What is wrong with JSON, without the values that serde quotes.
fn fault(error: &serde_json::Error) -> String {
    let what = match error.classify() {
        serde_json::error::Category::Eof => "it ends too soon",
        serde_json::error::Category::Syntax => "it is not JSON",
        _ => "it does not hold what it should",
    };
    format!("{what} (line {}, column {})", error.line(), error.column())
}

#[derive(Deserialize)]
struct Head {
    #[serde(default)]
    format_version: Option<Value>,
}

/// Reads a file, bringing an older one up to date in memory only.
pub(crate) fn decode<T: DeserializeOwned>(
    format: &Format,
    path: &Path,
    bytes: &[u8],
) -> Result<T, Unreadable> {
    let damaged = |why: String| Unreadable::Damaged {
        path: path.to_path_buf(),
        why,
    };
    let bad = |e: serde_json::Error| damaged(fault(&e));
    let written = match serde_json::from_slice::<Head>(bytes).map_err(bad)? {
        Head {
            format_version: None,
        } => None,
        Head {
            format_version: Some(value),
        } => match value.as_u64() {
            Some(version) if version >= 1 => Some(version),
            _ => return Err(damaged(format!("{KEY} is not a whole number from 1"))),
        },
    };
    let version = written.unwrap_or(1);
    let latest = u64::from(format.version);
    if version > latest && !format.forward {
        return Err(Unreadable::Newer {
            path: path.to_path_buf(),
            version,
            supported: format.version,
        });
    }
    let unversioned = format.unversioned.filter(|_| written.is_none());
    // Straight from the bytes where nothing is to be changed: a file can be
    // many megabytes.
    if version >= latest && unversioned.is_none() {
        return serde_json::from_slice(bytes).map_err(bad);
    }
    let mut file: Map<String, Value> = serde_json::from_slice(bytes).map_err(bad)?;
    file.remove(KEY);
    if let Some(lay_out) = unversioned {
        lay_out(&mut file);
    }
    // Below the latest, so it fits.
    for step in format.steps.iter().skip(version as usize - 1) {
        step(&mut file);
    }
    serde_json::from_value(Value::Object(file)).map_err(bad)
}

#[derive(Serialize)]
struct Versioned<'a, T> {
    /// First, so that the start of a file tells its version.
    format_version: u32,
    #[serde(flatten)]
    content: &'a T,
}

/// A file or line as it is written, on one line.
pub(crate) fn encode<T: Serialize>(format: &Format, content: &T) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&Versioned {
        format_version: format.version,
        content,
    })
}

/// The same, on lines of its own for a person to read.
pub(crate) fn encode_pretty<T: Serialize>(
    format: &Format,
    content: &T,
) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec_pretty(&Versioned {
        format_version: format.version,
        content,
    })
}

/// The version that the start of a file gives, without reading the rest.
fn version_at(start: &[u8]) -> Option<u64> {
    let start: Vec<u8> = start
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let rest = start.strip_prefix(format!("{{\"{KEY}\":").as_bytes())?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()
}

/// Why the file at `path` must not be written over or removed: a newer rtq
/// wrote it.
pub(crate) fn newer_on_disk(format: &Format, path: &Path) -> Option<Unreadable> {
    let mut start = Vec::new();
    let file = std::fs::File::open(path);
    match file.and_then(|file| file.take(64).read_to_end(&mut start)) {
        Ok(_) => {}
        // Nothing there, or nothing that writing would get at either.
        Err(_) => return None,
    }
    let version = version_at(&start)?;
    (version > u64::from(format.version) && !format.forward).then(|| Unreadable::Newer {
        path: path.to_path_buf(),
        version,
        supported: format.version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Folder;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Thing {
        name: String,
        #[serde(default)]
        count: u32,
    }

    fn thing(name: &str, count: u32) -> Thing {
        Thing {
            name: name.into(),
            count,
        }
    }

    /// A format whose version 1 called `name` `title`, and 2 had no `count`.
    const THREE: Format = Format {
        steps: &[
            |file| {
                let title = file.remove("title").unwrap_or_default();
                file.insert("name".into(), title);
            },
            |file| {
                let count = file.get("name").and_then(Value::as_str).map_or(0, str::len);
                file.insert("count".into(), count.into());
            },
        ],
        ..format("thing.json", 3)
    };

    fn read(format: &Format, text: &str) -> Result<Thing, Unreadable> {
        decode(format, Path::new("thing.json"), text.as_bytes())
    }

    fn why(text: &str) -> String {
        read(&THREE, text).unwrap_err().to_string()
    }

    #[test]
    fn an_older_file_goes_through_each_step_from_its_own_version() {
        assert_eq!(read(&THREE, r#"{"title":"abc"}"#), Ok(thing("abc", 3)));
        let first = r#"{"format_version":1,"title":"abc"}"#;
        assert_eq!(read(&THREE, first), Ok(thing("abc", 3)));
        let second = r#"{"format_version":2,"name":"ab"}"#;
        assert_eq!(read(&THREE, second), Ok(thing("ab", 2)));
        let third = r#"{"format_version":3,"name":"ab","count":9}"#;
        assert_eq!(read(&THREE, third), Ok(thing("ab", 9)));
    }

    #[test]
    fn a_newer_file_and_a_damaged_one_are_told_apart() {
        assert_eq!(
            read(&THREE, r#"{"format_version":4,"other":1}"#),
            Err(Unreadable::Newer {
                path: "thing.json".into(),
                version: 4,
                supported: 3,
            })
        );
        let newer = why(r#"{"format_version":4}"#);
        let supports = format!(
            "format version 4 of thing.json is not supported: rtq {} supports versions 1 to 3. \
             It needs a newer rtq.",
            crate::VERSION
        );
        assert_eq!(newer, supports);
        assert_eq!(
            why("{\n"),
            "thing.json is damaged: it ends too soon (line 2, column 0)"
        );
        assert_eq!(
            why("nonsense"),
            "thing.json is damaged: it is not JSON (line 1, column 2)"
        );
        for version in ["0", "-1", "1.5", "\"2\""] {
            let said = why(&format!(r#"{{"format_version":{version}}}"#));
            let wanted = "thing.json is damaged: format_version is not a whole number from 1";
            assert_eq!(said, wanted, "{version}");
        }
        // What the file holds is not quoted, as it may be a secret.
        let said = why(r#"{"format_version":3,"name":"a","count":"hunter2"}"#);
        assert!(said.contains("does not hold what it should"), "{said}");
        assert!(!said.contains("hunter2"), "{said}");
        // An older one that the steps cannot make right is damaged too.
        let said = why(r#"{"format_version":2}"#);
        assert!(said.starts_with("thing.json is damaged"), "{said}");
    }

    #[test]
    fn a_file_that_an_older_rtq_must_read_is_read_when_newer() {
        let ahead = r#"{"format_version":2,"name":"a","added":true}"#;
        let forward = Format {
            forward: true,
            ..format("thing.json", 1)
        };
        assert_eq!(read(&forward, ahead), Ok(thing("a", 0)));
        assert!(read(&format("thing.json", 1), ahead).is_err());
        let folder = Folder::new();
        let file = folder.write("thing.json", ahead);
        assert_eq!(newer_on_disk(&forward, &file), None);
    }

    /// The old program reads these two during an update.
    #[test]
    fn a_newer_record_of_rtq_and_of_an_update_is_still_read() {
        for format in [DAEMON, UPDATE] {
            let newer = r#"{"format_version":2,"name":"a"}"#;
            assert_eq!(read(&format, newer), Ok(thing("a", 0)), "{}", format.file);
        }
    }

    #[test]
    fn the_start_of_a_file_tells_whether_it_is_newer() {
        let folder = Folder::new();
        let two = format("thing.json", 2);
        let mut long = thing(&"x".repeat(10_000), 1);
        for (version, newer) in [(1, false), (2, false), (3, true), (12, true)] {
            let format = format("thing.json", version);
            for bytes in [
                encode(&format, &long).unwrap(),
                encode_pretty(&format, &long).unwrap(),
            ] {
                let file = folder.write("thing.json", &String::from_utf8(bytes).unwrap());
                assert_eq!(newer_on_disk(&two, &file).is_some(), newer, "{version}");
            }
            long.count += 1;
        }
        let file = folder.write("thing.json", r#"{"name":"a"}"#);
        assert_eq!(newer_on_disk(&two, &file), None);
        assert_eq!(newer_on_disk(&two, &folder.path().join("none")), None);
    }

    #[test]
    fn each_number_is_one_more_than_the_steps_to_it() {
        for format in OF_A_TASK.iter().chain([&HISTORY, &PARTS, &DAEMON, &UPDATE]) {
            assert_eq!(
                format.version as usize,
                format.steps.len() + 1,
                "{}",
                format.file
            );
        }
        assert_eq!(
            CONFIG_VERSION,
            crate::config_version::latest(crate::config_version::STEPS)
        );
    }
}

/// The files that released versions of rtq have written, kept as they were.
/// A change that fails here needs a new version and a step, never a changed
/// example.
#[cfg(test)]
mod examples {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::found::Found;
    use crate::ipc::{Envelope, Response};
    use crate::lookup::FileCopy;
    use crate::model::{Priority, Resource, State, Task};
    use crate::store::{DaemonInfo, FoundFile, HistoryEntry, PartEntry};
    use crate::testing::Folder;

    fn releases() -> Vec<PathBuf> {
        let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("stored-files");
        let releases: Vec<PathBuf> = fs::read_dir(kept)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(releases.len() >= 2);
        releases
    }

    /// Everything in `old` is still in `new`, which may have more.
    fn assert_kept(old: &Value, new: &Value, at: &str) {
        match (old, new) {
            (Value::Object(old), Value::Object(new)) => {
                for (key, value) in old {
                    let new = new.get(key);
                    let new = new.unwrap_or_else(|| panic!("{at}.{key} is gone"));
                    assert_kept(value, new, &format!("{at}.{key}"));
                }
            }
            (Value::Array(old), Value::Array(new)) => {
                assert_eq!(old.len(), new.len(), "{at}");
                for (n, (old, new)) in old.iter().zip(new).enumerate() {
                    assert_kept(old, new, &format!("{at}[{n}]"));
                }
            }
            _ => assert_eq!(old, new, "{at}"),
        }
    }

    fn check<T: Serialize + DeserializeOwned>(format: &Format, path: &Path, text: &[u8]) {
        let content: T = decode(format, path, text).unwrap_or_else(|why| panic!("{why}"));
        let written = encode(format, &content).unwrap();
        let written: Value = serde_json::from_slice(&written).unwrap();
        let mut old: Map<String, Value> = serde_json::from_slice(text).unwrap();
        // What this rtq writes is what the steps make of the old one. There are
        // none yet, so it holds all of it.
        if let Some(lay_out) = format.unversioned.filter(|_| !old.contains_key(KEY)) {
            lay_out(&mut old);
        }
        old.remove(KEY);
        if format.file == TASK.file {
            leave_out_what_has_no_place(&mut old);
        }
        assert_kept(&Value::Object(old), &written, &path.display().to_string());
    }

    /// The example of a task holds more than one in its state can: a finished
    /// task has neither the values of its environment nor a place in line.
    fn leave_out_what_has_no_place(task: &mut Map<String, Value>) {
        if !serde_json::from_value::<State>(task["state"].clone())
            .unwrap()
            .is_finished()
        {
            return;
        }
        task.remove("first");
        task["spec"]["env"] = Value::Null;
    }

    fn check_file(folder: &Path, format: &Format) {
        let path = folder.join(format.file);
        let text = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        match format.file {
            "task.json" => check::<Task>(format, &path, &text),
            "script.json" | "chain.json" | "estimator_script.json" => {
                check::<crate::script::Script>(format, &path, &text)
            }
            "found.json" => check::<FoundFile<Found>>(format, &path, &text),
            "env_file.json" => check::<FileCopy>(format, &path, &text),
            "refusal.json" => check::<crate::deny::Refusal>(format, &path, &text),
            "processes.json" => check::<crate::processes::Tree>(format, &path, &text),
            "usage.json" => check::<crate::usage::Usage>(format, &path, &text),
            "daemon.json" => check::<DaemonInfo>(format, &path, &text),
            "update.json" => check::<crate::update::Record>(format, &path, &text),
            "history.jsonl" => lines(&text, |line| check::<HistoryEntry>(format, &path, line)),
            "parts.jsonl" => lines(&text, |line| check::<PartEntry>(format, &path, line)),
            other => panic!("no example is read of {other}"),
        }
    }

    fn lines(text: &[u8], check: impl Fn(&[u8])) {
        let lines: Vec<&[u8]> = text
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .collect();
        assert!(!lines.is_empty());
        lines.into_iter().for_each(check);
    }

    #[test]
    fn every_file_of_every_release_is_still_read_and_keeps_all_it_held() {
        for release in releases() {
            for format in OF_A_TASK.iter().chain([&HISTORY, &PARTS, &DAEMON, &UPDATE]) {
                check_file(&release, format);
            }
            let folder = Folder::new();
            fs::copy(
                release.join("config.toml"),
                folder.path().join("config.toml"),
            )
            .unwrap();
            let store = folder.store();
            let config = store.config().unwrap();
            let written = toml::to_string(&config).unwrap();
            let written: toml::Table = toml::from_str(&written).unwrap();
            let text = fs::read_to_string(release.join("config.toml")).unwrap();
            let mut old: toml::Table = toml::from_str(&text).unwrap();
            old.remove("version");
            assert_eq!(written, old, "{}", release.display());
        }
    }

    /// The old program and the new one talk during an update.
    #[test]
    fn the_messages_of_every_release_are_still_understood() {
        for release in releases() {
            let read = |name: &str| fs::read(release.join(name)).unwrap();
            let same = |line: &[u8], written: String| {
                let old: Value = serde_json::from_slice(line).unwrap();
                let new: Value = serde_json::from_str(&written).unwrap();
                assert_kept(&old, &new, &release.display().to_string());
            };
            lines(&read("requests.jsonl"), |line| {
                let request: Envelope = serde_json::from_slice(line).unwrap();
                same(line, serde_json::to_string(&request).unwrap());
            });
            lines(&read("responses.jsonl"), |line| {
                let response: Response = serde_json::from_slice(line).unwrap();
                same(line, serde_json::to_string(&response).unwrap());
            });
        }
    }

    /// A value that an older rtq does not know makes it misread a file, which
    /// no example shows. A new one does not compile here: raise the version of
    /// the files that hold it, then add it.
    #[test]
    fn the_values_that_are_stored_are_those_of_version_1() {
        let state = |state| match state {
            State::Queued
            | State::Running
            | State::Succeeded
            | State::Failed
            | State::Cancelled
            | State::Interrupted => TASK_VERSION,
        };
        let priority = |priority| match priority {
            Priority::Normal | Priority::Low => TASK_VERSION,
        };
        let resource = |resource| match resource {
            Resource::Cpu | Resource::Gpu | Resource::Disk => TASK_VERSION,
        };
        assert_eq!(state(State::Queued), 1);
        assert_eq!(priority(Priority::Low), 1);
        assert_eq!(resource(Resource::Cpu), 1);
    }
}

#[cfg(test)]
mod properties {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;
    use crate::lookup::FileCopy;
    use crate::model::Spec;
    use crate::processes::{Entry, Tree};
    use crate::testing::Folder;

    const PIECES: &[&str] = &[
        "\n",
        "\"",
        "\\",
        "{",
        "}",
        " ",
        "é",
        "format_version",
        ":2,",
    ];

    fn text() -> impl Strategy<Value = String> {
        crate::testing::text(PIECES)
    }

    /// Steps that only add, so that all else must come through.
    const THREE: Format = Format {
        steps: &[
            |file| {
                file.insert("second".into(), 2.into());
            },
            |file| {
                file.insert("third".into(), 3.into());
            },
        ],
        ..format("thing.json", 3)
    };

    proptest! {
        // Every case writes files.
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Through the queue itself, as rtq writes and reads them.
        #[test]
        fn what_is_saved_is_read_back(
            name in text(),
            command in proptest::collection::vec(text(), 0..4),
            (path, content) in (text(), text()),
            started in proptest::collection::vec(any::<u64>(), 0..4),
            (key, secs) in (text(), any::<u64>()),
        ) {
            let folder = Folder::new();
            let store = folder.store();
            let spec = Spec {
                command,
                name: Some(name),
                ..Spec::default()
            };
            let task = crate::testing::queued(1, spec);
            store.save_task(&task).unwrap();
            let file = FileCopy { path, text: content.clone() };
            store.save_env_file(1, &file).unwrap();
            let processes = started
                .iter()
                .map(|&started_ms| Entry {
                    pid: 1,
                    parent: None,
                    name: content.clone(),
                    command: content.clone(),
                    started_ms,
                    ended_ms: None,
                    left_running: true,
                })
                .collect();
            let tree = Tree { processes, ..Tree::default() };
            store.save_processes(1, &tree).unwrap();
            store.record_run(&key, secs, 1).unwrap();

            let read = store.load_task(1).unwrap();
            prop_assert_eq!(
                serde_json::to_value(read).unwrap(),
                serde_json::to_value(task).unwrap()
            );
            prop_assert_eq!(store.load_env_file(1), Some(file));
            prop_assert_eq!(store.load_processes(1), Some(tree));
            prop_assert_eq!(store.history().estimate(&key), Some(secs));
        }
    }

    proptest! {
        #[test]
        fn an_older_file_keeps_everything_through_the_steps(
            mut held in proptest::collection::btree_map("[a-r]{1,6}", text(), 0..6),
            version in 1..=3u32,
        ) {
            let older = Format { version, ..THREE };
            let bytes = encode(&older, &held).unwrap();
            let read: BTreeMap<String, Value> =
                decode(&THREE, Path::new("thing.json"), &bytes).unwrap();
            let mut wanted: BTreeMap<String, Value> = std::mem::take(&mut held)
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect();
            if version < 2 {
                wanted.insert("second".into(), 2.into());
            }
            if version < 3 {
                wanted.insert("third".into(), 3.into());
            } else {
                // Nothing was to be changed, so the version is still in it.
                wanted.insert(KEY.into(), 3.into());
            }
            prop_assert_eq!(read, wanted);
        }

        #[test]
        fn any_text_is_read_or_refused_and_never_written_over_if_newer(
            text in text(),
            version in 1..1000u32,
        ) {
            let _ = decode::<Value>(&THREE, Path::new("thing.json"), text.as_bytes());
            let _ = version_at(text.as_bytes());
            let written = format("thing.json", version);
            let held = BTreeMap::from([("text", text)]);
            for bytes in [encode(&written, &held).unwrap(), encode_pretty(&written, &held).unwrap()] {
                prop_assert_eq!(version_at(&bytes), Some(u64::from(version)));
            }
        }
    }
}
