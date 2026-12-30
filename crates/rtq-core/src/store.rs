//! Everything rtq keeps on disk, under `~/.rtq` (or `RTQ_HOME`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub use crate::config_version::CONFIG_VERSION;
use crate::config_version::{self, Parsed, Step};
use crate::deny::Refusal;
use crate::formats::{self, Format, Unreadable};
use crate::found::{self, Found};
use crate::journal::{Journal, Level, Limits};
use crate::lookup::FileCopy;
use crate::model::Task;
use crate::platform;
use crate::processes::Tree;
use crate::sched;
use crate::script::Script;
use crate::usage::Usage;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    /// Shortest expected time first; waiting raises a task's priority.
    #[default]
    Shortest,
    /// First in, first out.
    Fifo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub order: Order,
    /// Seconds of expected run time that one second of waiting makes up for.
    pub aging: f64,
    pub web_port: u16,
    /// Seconds between the web page's full refreshes; 0 leaves it to the events.
    pub web_refresh_secs: u64,
    /// How many MB from the end of a task's log the web page shows; 0 shows all.
    pub web_log_mb: f64,
    /// How many GB of finished tasks and their logs to keep; 0 keeps all.
    pub keep_logs_gb: f64,
    /// How many kinds of task to keep run times for; 0 keeps all.
    pub keep_history: u64,
    /// The env file of tasks that have none of their own; empty for none.
    pub env_file: String,
    /// The refusal file of tasks that have none of their own; empty for none.
    pub deny_file: String,
    /// The size in MB at which rtq starts a new log of its own; 0 never does.
    pub rtq_log_mb: f64,
    /// How many of its older logs rtq keeps; 0 keeps all.
    pub rtq_log_keep: u64,
    /// A setting that was removed. It is still read, so that a config file which
    /// has it keeps loading, and it is not written back.
    #[serde(rename = "external_lock", skip_serializing)]
    pub(crate) removed_external_lock: serde::de::IgnoredAny,
    /// The version of the file's format. It is not a setting: `config_version`
    /// reads and writes it.
    #[serde(rename = "version", skip_serializing)]
    pub(crate) version_line: serde::de::IgnoredAny,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            order: Order::default(),
            aging: 1.0,
            web_port: 7878,
            web_refresh_secs: 30,
            web_log_mb: 5.0,
            keep_logs_gb: 0.0,
            keep_history: 0,
            env_file: String::new(),
            deny_file: String::new(),
            rtq_log_mb: 1.0,
            rtq_log_keep: 0,
            removed_external_lock: serde::de::IgnoredAny,
            version_line: serde::de::IgnoredAny,
        }
    }
}

/// The page asked this often before there were events.
const MIN_REFRESH_SECS: u64 = 2;

/// One setting as shown by `rtq config` and the web page.
#[derive(Clone, Debug, Serialize)]
pub struct Setting {
    pub key: &'static str,
    pub description: &'static str,
    pub value: String,
    pub default: String,
    /// The allowed values and what each does. Empty when any value of `kind` goes.
    pub choices: &'static [(&'static str, &'static str)],
    /// "choice", "number" or "text".
    pub kind: &'static str,
    pub needs_restart: bool,
}

const ORDERS: &[(&str, &str)] = &[
    (
        "shortest",
        "The task with the shortest expected time starts first. Waiting moves a task forward. Low priority tasks come after all others.",
    ),
    (
        "fifo",
        "First in, first out: tasks start in the order they were added, low priority ones after \
         all others.",
    ),
];

impl Config {
    fn value(&self, key: &str) -> String {
        match key {
            "order" => match self.order {
                Order::Shortest => "shortest".into(),
                Order::Fifo => "fifo".into(),
            },
            "aging" => self.aging.to_string(),
            "web_port" => self.web_port.to_string(),
            "web_refresh_secs" => self.web_refresh_secs.to_string(),
            "web_log_mb" => self.web_log_mb.to_string(),
            "keep_logs_gb" => self.keep_logs_gb.to_string(),
            "keep_history" => self.keep_history.to_string(),
            "env_file" => self.env_file.clone(),
            "deny_file" => self.deny_file.clone(),
            "rtq_log_mb" => self.rtq_log_mb.to_string(),
            "rtq_log_keep" => self.rtq_log_keep.to_string(),
            _ => String::new(),
        }
    }

    /// `web_refresh_secs` as the page is to use it: a config file written by
    /// hand may hold less than the lowest value.
    pub fn page_refresh_secs(&self) -> u64 {
        match self.web_refresh_secs {
            0 => 0,
            secs => secs.max(MIN_REFRESH_SECS),
        }
    }

    /// `web_log_mb` in bytes; `None` when the page is to show the whole log.
    pub fn page_log_bytes(&self) -> Option<u64> {
        (self.web_log_mb > 0.0).then(|| ((self.web_log_mb * f64::from(1u32 << 20)) as u64).max(1))
    }

    /// When rtq's own log is rotated, and how many older ones are kept.
    pub fn log_limits(&self) -> Limits {
        let bytes = (self.rtq_log_mb * f64::from(1u32 << 20)) as u64;
        Limits {
            bytes: (self.rtq_log_mb > 0.0).then_some(bytes.max(1)),
            keep: self.rtq_log_keep,
        }
    }

    /// The values of the settings that are only read when rtq starts.
    pub fn read_at_start(&self) -> BTreeMap<String, String> {
        self.settings()
            .into_iter()
            .filter(|setting| setting.needs_restart)
            .map(|setting| (setting.key.to_string(), setting.value))
            .collect()
    }

    /// The settings that a restart is needed for, given what the running rtq
    /// read when it started. One it has not told about counts too.
    pub fn restart_pending(&self, in_use: &BTreeMap<String, String>) -> Vec<&'static str> {
        self.settings()
            .into_iter()
            .filter(|setting| {
                setting.needs_restart && in_use.get(setting.key) != Some(&setting.value)
            })
            .map(|setting| setting.key)
            .collect()
    }

    /// Every setting with its current value and what it does.
    pub fn settings(&self) -> Vec<Setting> {
        let default = Config::default();
        let setting = |key, kind, description| Setting {
            key,
            description,
            value: self.value(key),
            default: default.value(key),
            choices: if kind == "choice" { ORDERS } else { &[] },
            kind,
            needs_restart: key == "web_port",
        };
        vec![
            setting("order", "choice", "Which waiting task starts next."),
            setting(
                "aging",
                "number",
                "Stops long tasks from waiting forever when the order is shortest first. Each minute \
                 a task waits counts as this many minutes off its expected time, which moves it \
                 forward in the queue. 1 is the default. Higher favours tasks that have waited long, \
                 lower favours short tasks, and 0 turns it off. Has no effect on low priority tasks, \
                 or when the order is first in, first out.",
            ),
            setting(
                "web_port",
                "number",
                "The port of this page. If it is taken, or set to 0, a free port is used.",
            ),
            setting(
                "web_refresh_secs",
                "number",
                "How many seconds pass between the times this page reads everything again. It also \
                 updates as soon as something happens to a task, and 0 leaves it to that alone. The \
                 lowest value above 0 is 2.",
            ),
            setting(
                "web_log_mb",
                "number",
                "How many MB (1024 KB) from the end of a task's log this page shows. A long log \
                 makes the browser use much more memory than the log's own size. Decimals such as \
                 0.5 work, and 0 shows the whole log. Opening the log on its own always shows all \
                 of it.",
            ),
            setting(
                "keep_logs_gb",
                "number",
                "How many GB (1024 MB) of finished tasks and their logs to keep. Decimals such as \
                 0.5 work. Over the limit, the tasks that finished longest ago are deleted for good, \
                 also one that is larger than the limit by itself. Running and waiting tasks, and \
                 those they wait for, are never removed and do not count. 0 keeps all.",
            ),
            setting(
                "keep_history",
                "number",
                "How many kinds of task to keep run times for, which the time estimates use, and \
                 as many scripts and programs within tasks. Over the limit, the one whose last \
                 successful run is oldest is forgotten for good. 0 keeps all.",
            ),
            setting(
                "env_file",
                "text",
                "The full path of a file of NAME=VALUE lines, whose variables are added to a new \
                 task. It is only used when the task has no --env-file and there is no .rtq.env in \
                 its folder or above. Empty for none.",
            ),
            setting(
                "deny_file",
                "text",
                "The full path of a file of regular expressions, one on each line. A new task whose \
                 command matches one is refused unless it is added with --force. It is only used \
                 when the task has no --deny-file and there is no .rtq-deny in its folder or above. \
                 Empty for none.",
            ),
            setting(
                "rtq_log_mb",
                "number",
                "The size in MB (1024 KB) at which rtq starts a new log of its own, the one \
                 under Logs. Decimals such as 0.5 work, and 0 keeps one log that only grows.",
            ),
            setting(
                "rtq_log_keep",
                "number",
                "How many older logs of its own rtq keeps, besides the one it writes to. Over \
                 the limit, the oldest are deleted for good. 0 keeps all.",
            ),
        ]
    }
}

/// The limit in bytes that `keep_logs_gb` stands for; `None` for no limit.
pub fn limit_bytes(gb: f64) -> Option<u64> {
    (gb > 0.0).then(|| (gb * f64::from(1u32 << 30)) as u64)
}

/// A number of bytes as a person would say it.
fn size(bytes: u64) -> String {
    let units = [("GB", 1u64 << 30), ("MB", 1 << 20), ("KB", 1 << 10)];
    match units.iter().find(|(_, unit)| bytes >= *unit) {
        Some((name, unit)) => format!("{:.1} {name}", bytes as f64 / *unit as f64),
        None => format!("{bytes} bytes"),
    }
}

/// How to reach the running background process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    /// The port the page got, which may differ from the setting.
    pub web_port: u16,
    pub token: String,
    /// The settings read at start, by name; see `Config::read_at_start`. An
    /// older rtq does not write it.
    #[serde(default)]
    pub in_use: BTreeMap<String, String>,
    /// The newest config version it reads. 0 for an rtq from before there were
    /// versions, which cannot read a file with a version line.
    #[serde(default)]
    pub config_version: u32,
    /// The version of its program. An older rtq does not write it.
    #[serde(default)]
    pub version: String,
}

/// What `found.json` holds.
#[derive(Serialize, Deserialize)]
pub(crate) struct FoundFile<F> {
    pub calls: F,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PartEntry {
    key: String,
    /// Milliseconds, or how many times a script ran in one task.
    value: u64,
    at_ms: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct HistoryEntry {
    key: String,
    secs: u64,
    at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct Store {
    pub home: PathBuf,
}

impl Store {
    pub fn open() -> Result<Store> {
        let store = Store::find()?;
        let home = &store.home;
        fs::create_dir_all(home.join("tasks"))
            .with_context(|| format!("cannot create {}", home.display()))?;
        platform::keep_private(home)?;
        Ok(store)
    }

    /// Where the queue is, whether it is there or not. Makes nothing.
    pub fn find() -> Result<Store> {
        // Not under AppData: packaged apps get a private copy of it on Windows,
        // and then agents and your own terminal would see different queues.
        let home = match std::env::var_os("RTQ_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => std::env::home_dir()
                .context("cannot find your home folder; set RTQ_HOME")?
                .join(".rtq"),
        };
        // The background process is started inside the folder, where a relative
        // path to it would lead somewhere else.
        let home = std::path::absolute(&home)
            .with_context(|| format!("cannot use {:?} as the rtq folder", home))?;
        Ok(Store { home })
    }

    fn tasks_dir(&self) -> PathBuf {
        self.home.join("tasks")
    }

    pub fn task_dir(&self, id: u64) -> PathBuf {
        self.tasks_dir().join(id.to_string())
    }

    pub fn log_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("output.log")
    }

    fn history_file(&self) -> PathBuf {
        self.home.join("history.jsonl")
    }

    fn parts_file(&self) -> PathBuf {
        self.home.join("parts.jsonl")
    }

    /// The files and folders that a setting is about, for showing to a person.
    /// `<id>` stands for the id of any task. Empty for a setting that has none.
    pub fn setting_paths(&self, key: &str) -> Vec<PathBuf> {
        match key {
            "web_log_mb" => vec![self.tasks_dir().join("<id>").join("output.log")],
            "keep_logs_gb" => vec![self.tasks_dir()],
            "keep_history" => vec![self.history_file(), self.parts_file()],
            "rtq_log_mb" | "rtq_log_keep" => vec![self.log_dir()],
            _ => Vec::new(),
        }
    }

    fn script_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("script.json")
    }

    /// Keeps the script as a task ran it. It is in the task's folder, so it
    /// counts toward `keep_logs_gb` and is removed with the task.
    pub fn save_script(&self, id: u64, script: &Script) -> Result<()> {
        self.save(&formats::SCRIPT, &self.script_path(id), script)
    }

    pub fn load_script(&self, id: u64) -> Option<Script> {
        self.load(&formats::SCRIPT, &self.script_path(id))
    }

    fn found_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("found.json")
    }

    /// Keeps the scripts that only the processes of a task could name. Apart
    /// from the script, which stays as it was when the task started.
    pub(crate) fn save_found(&self, id: u64, found: &Found) -> Result<()> {
        let file = FoundFile { calls: found };
        self.save(&formats::FOUND, &self.found_path(id), &file)
    }

    pub(crate) fn load_found(&self, id: u64) -> Found {
        let file: Option<FoundFile<Found>> = self.load(&formats::FOUND, &self.found_path(id));
        file.map(|file| file.calls).unwrap_or_default()
    }

    fn estimator_script_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("estimator_script.json")
    }

    /// Keeps the script of a task's estimator, in its folder like the script.
    pub fn save_estimator_script(&self, id: u64, script: &Script) -> Result<()> {
        let path = self.estimator_script_path(id);
        self.save(&formats::ESTIMATOR_SCRIPT, &path, script)
    }

    pub fn load_estimator_script(&self, id: u64) -> Option<Script> {
        self.load(&formats::ESTIMATOR_SCRIPT, &self.estimator_script_path(id))
    }

    fn chain_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("chain.json")
    }

    /// Keeps the scripts that the commands of a chain call, as they were.
    pub fn save_chain(&self, id: u64, script: &Script) -> Result<()> {
        self.save(&formats::CHAIN, &self.chain_path(id), script)
    }

    pub fn load_chain(&self, id: u64) -> Option<Script> {
        self.load(&formats::CHAIN, &self.chain_path(id))
    }

    fn env_file_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("env_file.json")
    }

    /// Keeps the env file of a task. Like the script, it is in the task's folder.
    pub fn save_env_file(&self, id: u64, file: &FileCopy) -> Result<()> {
        self.save(&formats::ENV_FILE, &self.env_file_path(id), file)
    }

    pub fn load_env_file(&self, id: u64) -> Option<FileCopy> {
        self.load(&formats::ENV_FILE, &self.env_file_path(id))
    }

    fn refusal_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("refusal.json")
    }

    /// Keeps the refusal file that a task was checked against. Like the script,
    /// it counts toward `keep_logs_gb` and is removed with the task.
    pub fn save_refusal(&self, id: u64, refusal: &Refusal) -> Result<()> {
        self.save(&formats::REFUSAL, &self.refusal_path(id), refusal)
    }

    pub fn load_refusal(&self, id: u64) -> Option<Refusal> {
        self.load(&formats::REFUSAL, &self.refusal_path(id))
    }

    /// The text of what is kept of a task beside the task itself, for a search:
    /// its env file and scripts, each as it may be shown. Not the processes,
    /// which like the log record what a task did, and can be many megabytes.
    pub(crate) fn kept_texts(&self, id: u64) -> Vec<String> {
        let mut texts = Vec::new();
        if let Some(file) = self.load_env_file(id) {
            texts.extend([file.path, file.text]);
        }
        // Only where it was: a command it refuses is in every task it checked.
        texts.extend(self.load_refusal(id).map(|refusal| refusal.path));
        let found = self.load_found(id);
        let mut scripts: Vec<Script> = [self.load_script(id), self.load_chain(id)]
            .into_iter()
            .flatten()
            .collect();
        for script in &mut scripts {
            found::apply(script, &found);
        }
        scripts.extend(self.load_estimator_script(id));
        while let Some(script) = scripts.pop() {
            texts.push(script.path);
            texts.extend(script.text);
            texts.extend(script.note);
            scripts.extend(script.calls);
        }
        texts
    }

    fn processes_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("processes.json")
    }

    /// Keeps the processes a task started, in its folder like the script.
    pub fn save_processes(&self, id: u64, tree: &Tree) -> Result<()> {
        self.save(&formats::PROCESSES, &self.processes_path(id), tree)
    }

    pub fn load_processes(&self, id: u64) -> Option<Tree> {
        self.load(&formats::PROCESSES, &self.processes_path(id))
    }

    fn usage_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("usage.json")
    }

    /// Keeps what a task used, in its folder like the script.
    pub fn save_usage(&self, id: u64, usage: &Usage) -> Result<()> {
        self.save(&formats::USAGE, &self.usage_path(id), usage)
    }

    pub fn load_usage(&self, id: u64) -> Option<Usage> {
        self.load(&formats::USAGE, &self.usage_path(id))
    }

    pub fn daemon_file(&self) -> PathBuf {
        self.home.join("daemon.json")
    }

    pub fn daemon_lock(&self) -> PathBuf {
        self.home.join("daemon.lock")
    }

    /// The record that rtq is being updated; see `update`.
    pub(crate) fn update_file(&self) -> PathBuf {
        self.home.join("update.json")
    }

    /// Locked by every command that runs for a while, so that an update can
    /// tell that none does.
    pub(crate) fn in_use_lock(&self) -> PathBuf {
        self.home.join("in_use.lock")
    }

    pub fn save_task(&self, task: &Task) -> Result<()> {
        fs::create_dir_all(self.task_dir(task.id))?;
        let path = self.task_file(task.id);
        refuse_newer(&formats::TASK, &path)?;
        write_replace(&path, &formats::encode_pretty(&formats::TASK, task)?)
    }

    fn task_file(&self, id: u64) -> PathBuf {
        self.task_dir(id).join(formats::TASK.file)
    }

    pub fn load_task(&self, id: u64) -> Option<Task> {
        self.load(&formats::TASK, &self.task_file(id))
    }

    /// What to say of a task that is not in the queue: that there is none, or
    /// why its file cannot be read.
    pub fn no_task(&self, id: u64) -> String {
        match self.read::<Task>(&formats::TASK, &self.task_file(id)) {
            Err(why) => format!("task {id} cannot be read: {why}"),
            Ok(_) => format!("there is no task {id}"),
        }
    }

    /// Reads one file of the queue; `None` when it is not there.
    fn read<T: DeserializeOwned>(
        &self,
        format: &Format,
        path: &Path,
    ) -> Result<Option<T>, Unreadable> {
        match fs::read(path) {
            Ok(bytes) => formats::decode(format, path, &bytes).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Unreadable::Damaged {
                path: path.to_path_buf(),
                why: format!("it cannot be opened: {e}"),
            }),
        }
    }

    /// The same, with a warning in rtq's log for one that cannot be read.
    fn load<T: DeserializeOwned>(&self, format: &Format, path: &Path) -> Option<T> {
        self.read(format, path).unwrap_or_else(|why| {
            self.warn_once(path, &why);
            None
        })
    }

    /// Says in rtq's log that a file is left out. Once for each file, as it is
    /// read again and again.
    fn warn_once(&self, path: &Path, why: &Unreadable) {
        static SAID: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.insert(path.to_path_buf()) {
            return;
        }
        let limits = self.config().unwrap_or_default().log_limits();
        let message = format!("left out: {why}");
        // A log that cannot be written has nowhere else to say so.
        let _ = Journal::new(self.log_dir()).write(
            Level::Warning,
            &message,
            limits,
            crate::model::now_ms(),
        );
    }

    fn save<T: Serialize>(&self, format: &Format, path: &Path, content: &T) -> Result<()> {
        refuse_newer(format, path)?;
        write_replace(path, &formats::encode(format, content)?)
    }

    pub fn load_tasks(&self) -> Vec<Task> {
        let Ok(entries) = fs::read_dir(self.home.join("tasks")) else {
            return Vec::new();
        };
        let mut tasks: Vec<Task> = entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .filter_map(|id| self.load_task(id))
            .collect();
        tasks.sort_by_key(|t| t.id);
        tasks
    }

    /// How much disk a task takes: its log and what is known about it.
    pub fn task_bytes(&self, id: u64) -> u64 {
        fs::read_dir(self.task_dir(id))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.metadata().ok())
            .map(|m| m.len())
            .sum()
    }

    /// Deletes a task and its log. Its id is not used again.
    pub fn remove_task(&self, id: u64) -> Result<()> {
        if id > self.removed_id() {
            write_replace(&self.home.join("last_id"), id.to_string().as_bytes())?;
        }
        let dir = self.task_dir(id);
        // What a newer rtq wrote is not deleted.
        for format in &formats::OF_A_TASK {
            refuse_newer(format, &dir.join(format.file))?;
        }
        fs::remove_dir_all(&dir).with_context(|| format!("cannot remove {}", dir.display()))
    }

    /// The highest id among removed tasks.
    fn removed_id(&self) -> u64 {
        fs::read_to_string(self.home.join("last_id"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// The highest id ever used, including folders without a readable task file.
    pub fn last_id(&self) -> u64 {
        let present = fs::read_dir(self.home.join("tasks"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .max()
            .unwrap_or(0);
        present.max(self.removed_id())
    }

    /// Where rtq's own log is, apart from the folders of the tasks.
    pub fn log_dir(&self) -> PathBuf {
        self.home.join("logs")
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// The settings. A file of an older version is brought up to date in memory
    /// only.
    pub fn config(&self) -> Result<Config> {
        let read = self.read_config(config_version::STEPS)?;
        Ok(read.map_or_else(Config::default, |(parsed, _)| parsed.config))
    }

    /// The config file, parsed and as it is; `None` when there is none.
    fn read_config(&self, steps: &[Step]) -> Result<Option<(Parsed, String)>> {
        let path = self.config_file();
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some((config_version::parse(&path, &text, steps)?, text))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Copies what `check` reads to the folder `to`, and returns the queue
    /// there: a new program can be tried on it.
    pub(crate) fn copy_for_trial(&self, to: &Path) -> Result<Store> {
        let copy = Store {
            home: to.to_path_buf(),
        };
        // One left by an update that was cut off.
        match fs::remove_dir_all(to) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("cannot empty {}", to.display()));
            }
            _ => {}
        }
        fs::create_dir_all(copy.tasks_dir())?;
        let copied = |from: PathBuf| -> Result<()> {
            let into = to.join(from.strip_prefix(&self.home)?);
            copy_readable(&from, &into)
        };
        copied(self.config_file())?;
        copied(self.history_file())?;
        copied(self.parts_file())?;
        // Of every folder: what cannot be read of one task must not hide the
        // rest of it. A list that cannot be read has nothing to copy.
        for id in self.task_ids().unwrap_or_default() {
            fs::create_dir_all(copy.task_dir(id))?;
            for format in &formats::OF_A_TASK {
                copied(self.task_dir(id).join(format.file))?;
            }
        }
        Ok(copy)
    }

    /// Rewrites a file of an older version in the newest one, after backing it
    /// up. For the background process when it starts, and before a save.
    pub(crate) fn migrate_config(&self) -> Result<()> {
        self.migrate_config_with(config_version::STEPS)
    }

    /// The same, unless `held`: a new program that is not confirmed yet leaves
    /// the file as the old one reads it.
    pub(crate) fn migrate_config_unless(&self, held: bool) -> Result<()> {
        match held {
            true => Ok(()),
            false => self.migrate_config(),
        }
    }

    fn migrate_config_with(&self, steps: &[Step]) -> Result<()> {
        let Some((parsed, text)) = self.read_config(steps)? else {
            return Ok(());
        };
        if parsed.version == config_version::latest(steps) {
            return Ok(());
        }
        let path = self.config_file();
        config_version::back_up(&path, parsed.version, text.as_bytes())?;
        let new = config_version::file_text(&parsed.config, steps)?;
        write_replace(&path, new.as_bytes())
    }

    /// Saves one setting. Other front ends than the running rtq itself use
    /// `client::set_config`.
    pub fn set_config(&self, key: &str, value: &str) -> Result<()> {
        let config = self.changed_config(key, value)?;
        // For the backup: the file may be of an older version.
        self.migrate_config()?;
        let text = config_version::file_text(&config, config_version::STEPS)?;
        write_replace(&self.config_file(), text.as_bytes())
    }

    /// What saving a setting would delete, to ask before doing it. `None` when
    /// it deletes nothing that the current settings would keep.
    pub fn deletion_warning(&self, key: &str, value: &str) -> Result<Option<String>> {
        let old = self.config()?;
        let new = self.changed_config(key, value)?;
        let extra = |have: usize, keep: u64| match keep {
            0 => 0,
            keep => have.saturating_sub(usize::try_from(keep).unwrap_or(usize::MAX)),
        };
        Ok(match key {
            "keep_logs_gb" => {
                let tasks: BTreeMap<u64, Task> =
                    self.load_tasks().into_iter().map(|t| (t.id, t)).collect();
                let kept = sched::waited_for(&tasks);
                let sized: Vec<(&Task, u64)> = tasks
                    .values()
                    .filter(|t| t.state.is_finished() && !kept.contains(&t.id))
                    .map(|t| (t, self.task_bytes(t.id)))
                    .collect();
                let over = |gb| sched::over_limit(sized.clone(), limit_bytes(gb));
                let goes = over(new.keep_logs_gb);
                (goes.len() > over(old.keep_logs_gb).len()).then(|| {
                    let bytes: u64 = sized
                        .iter()
                        .filter(|(t, _)| goes.contains(&t.id))
                        .map(|(_, bytes)| bytes)
                        .sum();
                    let tasks = match goes.len() {
                        1 => "1 finished task and its log".into(),
                        n => format!("{n} finished tasks and their logs"),
                    };
                    format!("{tasks}, {} in all, will be deleted for good.", size(bytes))
                })
            }
            "keep_history" => {
                let lost = |have: usize| {
                    let goes = extra(have, new.keep_history);
                    (goes > extra(have, old.keep_history)).then_some(goes)
                };
                let tasks = lost(self.history().len()).map(|n| match n {
                    1 => "1 kind of task".into(),
                    n => format!("{n} kinds of task"),
                });
                let parts = lost(self.parts().kinds()).map(|n| match n {
                    1 => "1 script or program".into(),
                    n => format!("{n} scripts and programs"),
                });
                let both: Vec<String> = tasks.into_iter().chain(parts).collect();
                (!both.is_empty()).then(|| {
                    let both = both.join(" and ");
                    format!("The run times of {both} will be deleted for good.")
                })
            }
            "rtq_log_mb" | "rtq_log_keep" => {
                let journal = Journal::new(self.log_dir());
                let goes = journal.would_delete(old.log_limits(), new.log_limits());
                (goes > 0).then(|| match goes {
                    1 => "1 older log of rtq will be deleted for good.".into(),
                    n => format!("{n} older logs of rtq will be deleted for good."),
                })
            }
            _ => None,
        })
    }

    /// The current settings with one of them changed.
    fn changed_config(&self, key: &str, value: &str) -> Result<Config> {
        let mut config = self.config()?;
        match key {
            "order" => {
                config.order = match value {
                    "shortest" => Order::Shortest,
                    "fifo" => Order::Fifo,
                    _ => bail!("order is 'shortest' or 'fifo'"),
                }
            }
            "aging" => {
                config.aging = value.parse().context("aging is a number")?;
                if !(config.aging >= 0.0 && config.aging.is_finite()) {
                    bail!("aging must be zero or more");
                }
            }
            "web_port" => config.web_port = value.parse().context("web_port is a port number")?,
            "web_refresh_secs" => {
                config.web_refresh_secs = value
                    .parse()
                    .context("web_refresh_secs is a whole number of seconds")?;
                if (1..MIN_REFRESH_SECS).contains(&config.web_refresh_secs) {
                    bail!("web_refresh_secs is 0, or {MIN_REFRESH_SECS} or more");
                }
            }
            "web_log_mb" => {
                config.web_log_mb = value.parse().context("web_log_mb is a number")?;
                if !(config.web_log_mb >= 0.0 && config.web_log_mb.is_finite()) {
                    bail!("web_log_mb must be zero or more");
                }
            }
            "keep_logs_gb" => {
                config.keep_logs_gb = value.parse().context("keep_logs_gb is a number")?;
                if !(config.keep_logs_gb >= 0.0 && config.keep_logs_gb.is_finite()) {
                    bail!("keep_logs_gb must be zero or more");
                }
            }
            "keep_history" => {
                config.keep_history = value.parse().context("keep_history is a whole number")?;
            }
            "env_file" => {
                if !value.is_empty() && !Path::new(value).is_absolute() {
                    bail!("env_file is a full path, or empty");
                }
                config.env_file = value.to_string();
            }
            "deny_file" => {
                if !value.is_empty() && !Path::new(value).is_absolute() {
                    bail!("deny_file is a full path, or empty");
                }
                config.deny_file = value.to_string();
            }
            "rtq_log_mb" => {
                config.rtq_log_mb = value.parse().context("rtq_log_mb is a number")?;
                if !(config.rtq_log_mb >= 0.0 && config.rtq_log_mb.is_finite()) {
                    bail!("rtq_log_mb must be zero or more");
                }
            }
            "rtq_log_keep" => {
                config.rtq_log_keep = value.parse().context("rtq_log_keep is a whole number")?;
            }
            _ => bail!(
                "unknown setting '{key}' \
                 (order, aging, web_port, web_refresh_secs, web_log_mb, keep_logs_gb, keep_history, \
                 env_file, deny_file, rtq_log_mb, rtq_log_keep)"
            ),
        }
        Ok(config)
    }

    /// Records how long a successful task took.
    pub fn record_run(&self, key: &str, secs: u64, at_ms: u64) -> Result<()> {
        let entry = HistoryEntry {
            key: key.to_string(),
            secs,
            at_ms,
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.history_file())?;
        let mut line = formats::encode(&formats::HISTORY, &entry)?;
        line.push(b'\n');
        file.write_all(&line)?;
        Ok(())
    }

    /// The lines of a file of one entry a line that can be read, and whether a
    /// newer rtq wrote any of the others.
    fn lines<T: DeserializeOwned>(&self, format: &Format, path: &Path) -> (Vec<T>, bool) {
        let text = fs::read(path).unwrap_or_default();
        let mut newer = false;
        let mut entries = Vec::new();
        for (number, line) in (1..).zip(text.split(|&b| b == b'\n')) {
            if line.is_empty() {
                continue;
            }
            match formats::decode(format, path, line) {
                Ok(entry) => entries.push(entry),
                Err(mut why) => {
                    newer |= matches!(why, Unreadable::Newer { .. });
                    if let Unreadable::Damaged { why, .. } = &mut why {
                        *why = format!("line {number}: {why}");
                    }
                    self.warn_once(path, &why);
                }
            }
        }
        (entries, newer)
    }

    fn runs(&self) -> Vec<HistoryEntry> {
        self.lines(&formats::HISTORY, &self.history_file()).0
    }

    pub fn history(&self) -> History {
        History::from_runs(self.runs().into_iter().map(|e| (e.key, e.secs)))
    }

    /// Keeps the run times of scripts and programs, apart from those of tasks
    /// so that they cannot push each other out.
    pub(crate) fn record_parts(&self, parts: &[(String, u64)], at_ms: u64) -> Result<()> {
        let mut text = Vec::new();
        for (key, value) in parts {
            let entry = PartEntry {
                key: key.clone(),
                value: *value,
                at_ms,
            };
            text.extend(formats::encode(&formats::PARTS, &entry)?);
            text.push(b'\n');
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.parts_file())?;
        file.write_all(&text)?;
        Ok(())
    }

    fn part_runs(&self) -> Vec<PartEntry> {
        self.lines(&formats::PARTS, &self.parts_file()).0
    }

    pub(crate) fn parts(&self) -> History {
        History::from_runs(self.part_runs().into_iter().map(|e| (e.key, e.value)))
    }

    /// Forgets all but the `keep` kinds of task that ran most recently, and as
    /// many scripts and programs.
    pub fn trim_history(&self, keep: usize) -> Result<()> {
        // A file with lines of a newer rtq is left whole: rewriting it would
        // lose them.
        let (runs, newer) = self.lines::<HistoryEntry>(&formats::HISTORY, &self.history_file());
        if !newer {
            trim(
                &formats::HISTORY,
                &self.history_file(),
                &runs,
                keep,
                |run| (&run.key, run.at_ms),
            )?;
        }
        let (parts, newer) = self.lines::<PartEntry>(&formats::PARTS, &self.parts_file());
        if parts.is_empty() || newer {
            return Ok(());
        }
        trim(&formats::PARTS, &self.parts_file(), &parts, keep, |part| {
            (kind_of(&part.key), part.at_ms)
        })
    }
}

/// Copies a file. One that is not there, or that cannot be read here either,
/// is left out: what is damaged already must not stop an update.
fn copy_readable(from: &Path, into: &Path) -> Result<()> {
    match fs::copy(from, into) {
        Err(e) if fs::read(from).is_ok() => {
            Err(e).with_context(|| format!("cannot copy {}", from.display()))
        }
        _ => Ok(()),
    }
}

fn refuse_newer(format: &Format, path: &Path) -> Result<()> {
    match formats::newer_on_disk(format, path) {
        Some(why) => Err(why.into()),
        None => Ok(()),
    }
}

/// The key without what says which of a kind's numbers a line holds.
fn kind_of(key: &str) -> &str {
    key.split('\t').next().unwrap_or(key)
}

/// Rewrites a file of one entry a line with the `keep` kinds that ran last.
fn trim<T: Serialize>(
    format: &Format,
    path: &Path,
    entries: &[T],
    keep: usize,
    kind: impl Fn(&T) -> (&str, u64),
) -> Result<()> {
    // When each kind last ran; the place in the file settles a tie.
    let mut last = std::collections::HashMap::new();
    for (place, entry) in entries.iter().enumerate() {
        let (key, at_ms) = kind(entry);
        last.insert(key, (at_ms, place));
    }
    let mut newest: Vec<_> = last.into_iter().collect();
    newest.sort_by_key(|(_, when)| std::cmp::Reverse(*when));
    let kept: std::collections::HashSet<&str> =
        newest.into_iter().take(keep).map(|(key, _)| key).collect();
    let mut text = Vec::new();
    for entry in entries.iter().filter(|e| kept.contains(kind(e).0)) {
        text.extend(formats::encode(format, entry)?);
        text.push(b'\n');
    }
    write_replace(path, &text)
}
/// Run times of earlier successful tasks, by key.
#[derive(Clone, Debug, Default)]
pub struct History {
    runs: std::collections::HashMap<String, Vec<u64>>,
}

impl History {
    /// `runs` is oldest first.
    pub fn from_runs(runs: impl IntoIterator<Item = (String, u64)>) -> History {
        let mut history = History::default();
        for (key, secs) in runs {
            history.add(key, secs);
        }
        history
    }

    pub fn add(&mut self, key: String, secs: u64) {
        let times = self.runs.entry(key).or_default();
        times.push(secs);
        if times.len() > 5 {
            times.remove(0);
        }
    }

    /// How many kinds of task have run times.
    pub fn len(&self) -> usize {
        self.runs.len()
    }

    /// Like `len`, counting once what has two numbers.
    fn kinds_of(&self) -> std::collections::HashSet<&str> {
        self.runs.keys().map(|key| kind_of(key)).collect()
    }

    pub(crate) fn kinds(&self) -> usize {
        self.kinds_of().len()
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// The median of the last five runs.
    pub fn estimate(&self, key: &str) -> Option<u64> {
        let mut times = self.runs.get(key)?.clone();
        times.sort_unstable();
        Some(times[times.len() / 2])
    }
}

/// Writes through a temporary file, so readers never see half a file.
pub fn write_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    // Windows refuses the rename for an instant while another process has the
    // target open in a way that forbids it, such as a virus scanner.
    for _ in 0..20 {
        if fs::rename(&tmp, path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Spec, State};

    #[test]
    fn all_that_is_kept_of_a_task_is_read_for_a_search() {
        let store = scratch("kept-texts");
        assert!(store.kept_texts(1).is_empty());
        fs::create_dir_all(store.task_dir(1)).unwrap();
        let script = |name: &str, calls| Script {
            path: format!("{name}.path"),
            text: Some(format!("{name} text")),
            note: Some(format!("{name} note")),
            as_now: false,
            calls,
            line: None,
            again: Vec::new(),
            own_process: false,
        };
        let called = vec![script("called", Vec::new())];
        store.save_script(1, &script("own", called)).unwrap();
        store.save_chain(1, &script("chain", Vec::new())).unwrap();
        let estimator = script("estimator", Vec::new());
        store.save_estimator_script(1, &estimator).unwrap();
        let file = FileCopy {
            path: "env.path".into(),
            text: "env text".into(),
        };
        store.save_env_file(1, &file).unwrap();
        let refusal = Refusal {
            path: "refusal.path".into(),
            text: Some("never this".into()),
            forced: false,
            matched: None,
        };
        store.save_refusal(1, &refusal).unwrap();
        let mut texts = store.kept_texts(1);
        texts.sort();
        let mut wanted = vec!["env.path", "env text", "refusal.path"];
        let scripts: Vec<String> = ["own", "called", "chain", "estimator"]
            .into_iter()
            .flat_map(|name| ["path", "text", "note"].map(|part| (name, part)))
            .map(|(name, part)| match part {
                "path" => format!("{name}.path"),
                part => format!("{name} {part}"),
            })
            .collect();
        wanted.extend(scripts.iter().map(String::as_str));
        wanted.sort_unstable();
        assert_eq!(texts, wanted);
    }

    #[test]
    fn a_trial_gets_a_copy_of_what_rtq_reads_when_it_starts() {
        let folder = crate::testing::Folder::new();
        let store = Store {
            home: folder.path().join("queue"),
        };
        let into = folder.path().join("trial");
        // Left by an update that was cut off.
        folder.write("trial/history.jsonl", "old");
        folder.write("trial/tasks/9/task.json", "{}");
        store.save_task(&Task::new(3, Spec::default())).unwrap();
        folder.write("queue/config.toml", "web_port = 1\n");
        folder.write("queue/logs/rtq.log", "not wanted");

        let copy = store.copy_for_trial(&into).unwrap();
        assert_eq!(copy.home, into);
        assert_eq!(copy.config().unwrap().web_port, 1);
        let ids: Vec<u64> = copy.load_tasks().iter().map(|t| t.id).collect();
        assert_eq!(ids, [3]);
        assert!(!into.join("history.jsonl").exists() && !into.join("logs").exists());
        // Nothing to copy is no error, but a folder that cannot be made is.
        let empty = Store {
            home: folder.path().join("empty"),
        };
        assert!(empty.copy_for_trial(&into).unwrap().load_tasks().is_empty());
        let file = folder.write("file", "");
        let e = format!("{:#}", store.copy_for_trial(&file).unwrap_err());
        assert!(e.starts_with("cannot empty"), "{e}");
        // What cannot be read here either is left out.
        folder.write("queue/history.jsonl/a folder", "");
        store.copy_for_trial(&into).unwrap();
        assert!(!into.join("history.jsonl").exists());
        // What can be read but not written is not left out without a word.
        let from = folder.write("readable", "");
        let e = format!("{:#}", copy_readable(&from, folder.path()).unwrap_err());
        assert!(e.starts_with("cannot copy"), "{e}");
    }

    #[test]
    fn the_settings_of_a_held_program_are_not_touched() {
        let folder = crate::testing::Folder::new();
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        // One that cannot be read shows whether it was looked at.
        folder.write("config.toml", "version = 999\n");
        assert!(store.migrate_config_unless(true).is_ok());
        assert!(store.migrate_config_unless(false).is_err());
    }

    /// `rtq update` hands the queue of one version to the next, which leaves
    /// out a task it cannot read without a word. So a field that is added to
    /// a task needs a default: do not change this text to make the test pass.
    /// Every file of one task, with what each is read by.
    fn read_all(store: &Store) -> [bool; 9] {
        [
            store.load_task(1).is_some(),
            store.load_script(1).is_some(),
            store.load_chain(1).is_some(),
            store.load_estimator_script(1).is_some(),
            !store.load_found(1).is_empty(),
            store.load_env_file(1).is_some(),
            store.load_refusal(1).is_some(),
            store.load_processes(1).is_some(),
            store.load_usage(1).is_some(),
        ]
    }

    fn save_all(store: &Store) -> Vec<Result<()>> {
        let script = Script::read(Path::new("none.sh"));
        let found = Found::from([("a.sh".to_string(), script.clone())]);
        vec![
            store.save_task(&Task::new(1, Spec::default())),
            store.save_script(1, &script),
            store.save_chain(1, &script),
            store.save_estimator_script(1, &script),
            store.save_found(1, &found),
            store.save_env_file(1, &FileCopy::default()),
            store.save_refusal(
                1,
                &Refusal {
                    path: String::new(),
                    text: None,
                    forced: false,
                    matched: None,
                },
            ),
            store.save_processes(1, &Tree::default()),
            store.save_usage(1, &Usage::default()),
        ]
    }

    fn logged(store: &Store) -> String {
        Journal::new(store.log_dir())
            .read(None, 1 << 20)
            .map_or_else(|_| String::new(), |chunk| chunk.text)
    }

    #[test]
    fn every_file_of_a_task_is_written_with_its_version_and_read_back() {
        let folder = crate::testing::Folder::new();
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        fs::create_dir_all(store.task_dir(1)).unwrap();
        assert!(save_all(&store).into_iter().all(|saved| saved.is_ok()));
        assert_eq!(read_all(&store), [true; 9]);
        for format in &formats::OF_A_TASK {
            let text = fs::read_to_string(store.task_dir(1).join(format.file)).unwrap();
            let start: String = text.split_whitespace().take(3).collect();
            assert!(
                start.starts_with("{\"format_version\":1"),
                "{}",
                format.file
            );
        }
        store.remove_task(1).unwrap();
    }

    #[test]
    fn a_file_of_a_newer_rtq_is_left_as_it_is() {
        let newer = r#"{"format_version":2,"something":"new"}"#;
        for (place, format) in formats::OF_A_TASK.iter().enumerate() {
            let folder = crate::testing::Folder::new();
            let store = Store {
                home: folder.path().to_path_buf(),
            };
            fs::create_dir_all(store.task_dir(1)).unwrap();
            assert!(save_all(&store).into_iter().all(|saved| saved.is_ok()));
            let file = store.task_dir(1).join(format.file);
            fs::write(&file, newer).unwrap();

            let mut read = [true; 9];
            read[place] = false;
            assert_eq!(read_all(&store), read, "{}", format.file);
            let saved = save_all(&store);
            let refused: Vec<bool> = saved.iter().map(Result::is_err).collect();
            let wanted: Vec<bool> = read.iter().map(|read| !read).collect();
            assert_eq!(refused, wanted, "{}", format.file);
            let why = store.remove_task(1).unwrap_err().to_string();
            assert!(why.contains("needs a newer rtq") || why.contains("It needs a newer rtq"));
            assert_eq!(fs::read_to_string(&file).unwrap(), newer);
            let said = logged(&store);
            assert_eq!(said.matches("left out:").count(), 1, "{said}");
            assert!(said.contains(format.file), "{said}");
        }
    }

    #[test]
    fn why_a_task_is_not_there_is_said() {
        let folder = crate::testing::Folder::new();
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        assert_eq!(store.no_task(1), "there is no task 1");
        folder.write("tasks/1/task.json", r#"{"format_version":2}"#);
        let why = store.no_task(1);
        assert!(
            why.starts_with("task 1 cannot be read: format version 2"),
            "{why}"
        );
        folder.write("tasks/1/task.json", "{}");
        let why = store.no_task(1);
        assert!(why.contains("is damaged"), "{why}");
        // A folder in its place cannot be opened as a file.
        fs::create_dir_all(store.task_dir(2).join("task.json")).unwrap();
        let why = store.no_task(2);
        assert!(why.contains("it cannot be opened"), "{why}");
    }

    #[test]
    fn lines_of_a_newer_rtq_are_neither_used_nor_lost() {
        let folder = crate::testing::Folder::new();
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        let newer = "{\"format_version\":2,\"key\":\"new\"}\n";
        for name in ["history.jsonl", "parts.jsonl"] {
            folder.write(name, newer);
        }
        store.record_run("a", 1, 1).unwrap();
        store.record_run("b", 2, 2).unwrap();
        store
            .record_parts(&[("p".into(), 3), ("q".into(), 4)], 3)
            .unwrap();
        assert_eq!(store.history().len(), 2);
        assert_eq!(store.parts().len(), 2);
        let files = || {
            ["history.jsonl", "parts.jsonl"]
                .map(|f| fs::read_to_string(store.home.join(f)).unwrap())
        };
        let before = files();
        store.trim_history(1).unwrap();
        assert_eq!(files(), before);
        assert!(logged(&store).contains("It needs a newer rtq"));

        // A damaged line is left out when the file is trimmed, as before.
        for name in ["history.jsonl", "parts.jsonl"] {
            fs::remove_file(store.home.join(name)).unwrap();
        }
        let other = Store {
            home: folder.path().join("damaged"),
        };
        folder.write("damaged/history.jsonl", "half a li\n");
        other.record_run("a", 1, 1).unwrap();
        other.record_run("b", 2, 2).unwrap();
        other.trim_history(1).unwrap();
        let left = fs::read_to_string(other.home.join("history.jsonl")).unwrap();
        assert_eq!(
            left,
            "{\"format_version\":1,\"key\":\"b\",\"secs\":2,\"at_ms\":2}\n"
        );
        assert!(
            logged(&other).contains("is damaged: line 1:"),
            "{}",
            logged(&other)
        );
    }

    #[test]
    fn a_task_saved_by_an_earlier_version_is_still_read() {
        let folder = crate::testing::Folder::new();
        folder.write(
            "tasks/3/task.json",
            r#"{"id":3,"spec":{"command":["cargo","test"],"shell":false,"cwd":"/w",
            "name":null,"needs":["cpu"],"estimate_secs":60,"priority":"low","key":"k",
            "worktree":null,"branch":"main","env":{"A":"b"},"after":2},
            "state":"queued","submitted_ms":1,"started_ms":null,"finished_ms":null,
            "exit_code":null,"note":null}"#,
        );
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        let task = store.load_tasks().pop().expect("the task is read");
        assert_eq!((task.id, task.state), (3, State::Queued));
        assert_eq!(task.spec.command, ["cargo", "test"]);
        assert_eq!(task.spec.after, Some(2));
    }

    #[test]
    fn every_setting_is_listed_and_its_value_can_be_set() {
        let config = Config::default();
        let settings = config.settings();
        let fields = toml::to_string(&config).unwrap().lines().count();
        assert_eq!(settings.len(), fields);
        let home = std::env::temp_dir().join(format!("rtq-settings-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let store = Store { home: home.clone() };
        for setting in settings {
            assert!(!setting.description.is_empty(), "{}", setting.key);
            store.set_config(setting.key, &setting.default).unwrap();
        }
        assert_eq!(
            toml::to_string(&store.config().unwrap()).unwrap(),
            toml::to_string(&config).unwrap()
        );
        // The version line is in the file, but is not one of the settings.
        let written = fs::read_to_string(store.config_file()).unwrap();
        assert_eq!(written.lines().count(), fields + 1);
        assert!(store.set_config("version", "1").is_err());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_restart_is_pending_while_the_port_differs() {
        let mut config = Config::default();
        let in_use = config.read_at_start();
        assert!(config.restart_pending(&in_use).is_empty());
        config.aging = 2.0;
        assert!(config.restart_pending(&in_use).is_empty());
        config.web_port = 8000;
        assert_eq!(config.restart_pending(&in_use), ["web_port"]);
        assert_eq!(config.restart_pending(&BTreeMap::new()), ["web_port"]);
    }

    #[test]
    fn the_log_limit_of_the_page_takes_any_size_from_zero() {
        let home = std::env::temp_dir().join(format!("rtq-log-limit-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let store = Store { home: home.clone() };
        assert_eq!(store.config().unwrap().page_log_bytes(), Some(5 << 20));
        for (value, bytes) in [("25", Some(25 << 20)), ("0.5", Some(1 << 19)), ("0", None)] {
            store.set_config("web_log_mb", value).unwrap();
            assert_eq!(store.config().unwrap().page_log_bytes(), bytes);
        }
        for bad in ["-1", "inf", "NaN", "big"] {
            assert!(store.set_config("web_log_mb", bad).is_err(), "{bad}");
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_refresh_time_is_off_or_at_least_two_seconds() {
        let home = std::env::temp_dir().join(format!("rtq-refresh-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let store = Store { home: home.clone() };
        assert_eq!(store.config().unwrap().page_refresh_secs(), 30);
        let refused = store.set_config("web_refresh_secs", "1").unwrap_err();
        assert!(refused.to_string().contains("2 or more"), "{refused}");
        for secs in [0, 2, 600] {
            store
                .set_config("web_refresh_secs", &secs.to_string())
                .unwrap();
            assert_eq!(store.config().unwrap().page_refresh_secs(), secs);
        }
        fs::write(home.join("config.toml"), "web_refresh_secs = 1\n").unwrap();
        assert_eq!(store.config().unwrap().page_refresh_secs(), 2);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn estimate_is_median_of_last_five() {
        let history = History::from_runs(
            [900, 10, 20, 30, 40, 50]
                .into_iter()
                .map(|s| ("k".to_string(), s)),
        );
        assert_eq!(history.estimate("k"), Some(30));
        assert_eq!(history.estimate("other"), None);
    }

    #[test]
    fn a_config_with_the_removed_setting_still_loads() {
        let old = "order = \"fifo\"\nexternal_lock = \"Global\\\\old\"\n";
        let config: Config = toml::from_str(old).unwrap();
        assert_eq!(config.order, Order::Fifo);
        assert!(!toml::to_string(&config).unwrap().contains("external_lock"));
        assert!(toml::from_str::<Config>("no_such_setting = 1").is_err());
    }

    pub(super) fn scratch(name: &str) -> Store {
        let home = std::env::temp_dir().join(format!("rtq-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("tasks")).unwrap();
        Store { home }
    }

    /// A step for the tests: there are no real ones yet.
    fn double_aging(table: &mut toml::Table) {
        let aging = table.get("aging").and_then(toml::Value::as_float);
        table.insert("aging".into(), (aging.unwrap_or(1.0) * 2.0).into());
    }

    fn rename_order(table: &mut toml::Table) {
        if let Some(order) = table.remove("sorting") {
            table.insert("order".into(), order);
        }
    }

    fn read(store: &Store, name: &str) -> String {
        fs::read_to_string(store.home.join(name)).unwrap()
    }

    /// Fails a backup that never returns, such as one that tries the same name
    /// again and again, where the test would hang. The thread left behind ends
    /// with the test run.
    fn within<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work()));
        result
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("did not finish")
    }

    #[test]
    fn a_file_without_a_version_gets_one_when_written_with_no_backup() {
        let store = scratch("unversioned");
        store.migrate_config().unwrap();
        assert!(!store.config_file().exists());
        fs::write(store.config_file(), "order = \"fifo\"\n").unwrap();
        store.migrate_config().unwrap();
        assert_eq!(read(&store, "config.toml"), "order = \"fifo\"\n");
        store.set_config("aging", "2").unwrap();
        assert!(read(&store, "config.toml").starts_with("version = 1\n"));
        assert_eq!(store.config().unwrap().order, Order::Fifo);
        assert!(!store.home.join("config.toml.v1.bak").exists());
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn only_a_supported_version_is_read() {
        let store = scratch("versions");
        let error = |text: &str| {
            fs::write(store.config_file(), text).unwrap();
            let error = format!("{:#}", store.config().unwrap_err());
            // Neither migrated nor overwritten.
            assert!(store.migrate_config().is_err());
            assert!(store.set_config("aging", "2").is_err());
            assert_eq!(read(&store, "config.toml"), text);
            error
        };
        let newer = error("version = 2\nnew_setting = true\n");
        for part in [
            "config version 2 of",
            "config.toml is not supported",
            crate::VERSION,
            "supports version 1",
            "Update rtq, or restore a backup",
        ] {
            assert!(newer.contains(part), "{part}: {newer}");
        }
        for bad in ["0", "-1", "1.0", "\"1\""] {
            let error = error(&format!("version = {bad}\n"));
            assert!(error.contains("version is a whole number"), "{error}");
        }
        let unknown = error("version = 1\nno_such_setting = 1\n");
        assert!(unknown.contains("from a newer rtq"), "{unknown}");
        let broken = error("order = \n");
        assert!(broken.contains("bad config"), "{broken}");
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn an_older_file_is_migrated_step_by_step_and_backed_up() {
        let store = scratch("migrate");
        let steps: &'static [Step] = &[double_aging, rename_order];
        let old = "# mine\naging = 3.0\nsorting = \"fifo\"\n";
        for backup in ["v1.bak", "v1.2.bak", "v1.3.bak"] {
            fs::write(store.config_file(), old).unwrap();
            let home = store.home.clone();
            within(move || Store { home }.migrate_config_with(steps)).unwrap();
            assert_eq!(read(&store, &format!("config.toml.{backup}")), old);
        }
        let new = read(&store, "config.toml");
        assert!(new.starts_with("version = 3\n"), "{new}");
        let (parsed, _) = store.read_config(steps).unwrap().unwrap();
        assert_eq!(parsed.config.aging, 6.0);
        assert_eq!(parsed.config.order, Order::Fifo);
        // Now up to date, so nothing more happens.
        store.migrate_config_with(steps).unwrap();
        assert!(!store.home.join("config.toml.v3.bak").exists());

        // Only the steps after the file's version run.
        fs::write(store.config_file(), "version = 2\nsorting = \"fifo\"\n").unwrap();
        store.migrate_config_with(steps).unwrap();
        assert_eq!(read(&store, "config.toml.v2.bak").lines().count(), 2);
        let (parsed, _) = store.read_config(steps).unwrap().unwrap();
        assert_eq!(parsed.config.aging, 1.0);
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_backup_that_cannot_be_written_is_an_error() {
        let store = scratch("no-backup");
        let missing = store.home.join("missing").join("config.toml");
        assert!(within(move || crate::config_version::back_up(&missing, 1, b"x")).is_err());
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn trimming_history_forgets_the_kinds_that_ran_longest_ago() {
        let store = scratch("trim");
        for (key, at) in [("a", 1), ("b", 2), ("c", 3), ("a", 4)] {
            store.record_run(key, at, at).unwrap();
        }
        assert_eq!(
            store
                .deletion_warning("keep_history", "2")
                .unwrap()
                .unwrap(),
            "The run times of 1 kind of task will be deleted for good."
        );
        assert_eq!(store.deletion_warning("keep_history", "3").unwrap(), None);
        assert_eq!(store.deletion_warning("keep_history", "0").unwrap(), None);
        store.trim_history(2).unwrap();
        let history = store.history();
        assert_eq!(history.len(), 2);
        assert_eq!(history.estimate("b"), None);
        assert_eq!(history.estimate("a"), Some(4));
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn the_id_of_a_removed_task_is_not_used_again() {
        let store = scratch("ids");
        fs::create_dir_all(store.task_dir(7)).unwrap();
        store.remove_task(7).unwrap();
        assert!(!store.task_dir(7).exists());
        assert_eq!(store.last_id(), 7);
        fs::remove_dir_all(store.home).unwrap();
    }

    fn finished(id: u64, after: Option<u64>) -> Task {
        let mut task = Task::new(
            id,
            Spec {
                after,
                ..Spec::default()
            },
        );
        task.state = State::Succeeded;
        task.finished_ms = Some(id);
        task
    }

    #[test]
    fn each_setting_shows_the_value_it_was_given() {
        let store = scratch("shown-values");
        let file = store.home.join("some.env").display().to_string();
        for (key, value) in [
            ("order", "fifo"),
            ("order", "shortest"),
            ("aging", "2.5"),
            ("web_port", "81"),
            ("web_refresh_secs", "7"),
            ("web_log_mb", "3"),
            ("keep_logs_gb", "4"),
            ("keep_history", "5"),
            ("env_file", file.as_str()),
            ("deny_file", file.as_str()),
            ("rtq_log_mb", "6"),
            ("rtq_log_keep", "8"),
        ] {
            store.set_config(key, value).unwrap();
            let settings = store.config().unwrap().settings();
            let shown = settings.iter().find(|s| s.key == key).unwrap();
            assert_eq!(shown.value, value, "{key}");
        }
        for setting in Config::default().settings() {
            let choices: &[(&str, &str)] = if setting.key == "order" { ORDERS } else { &[] };
            assert_eq!(setting.choices, choices, "{}", setting.key);
        }
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_setting_takes_only_values_that_make_sense() {
        let store = scratch("bad-values");
        for key in ["aging", "web_log_mb", "keep_logs_gb", "rtq_log_mb"] {
            for bad in ["-1", "inf", "NaN"] {
                assert!(store.set_config(key, bad).is_err(), "{key} {bad}");
            }
            store.set_config(key, "0").unwrap();
        }
        for key in ["env_file", "deny_file"] {
            assert!(store.set_config(key, "relative.txt").is_err(), "{key}");
            store.set_config(key, "").unwrap();
        }
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_config_file_that_cannot_be_read_is_an_error() {
        let store = scratch("unreadable-config");
        fs::create_dir(store.config_file()).unwrap();
        let error = format!("{:#}", store.config().unwrap_err());
        assert!(error.contains("cannot read"), "{error}");
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_limit_on_logs_is_in_bytes_and_zero_is_none() {
        assert_eq!(limit_bytes(0.0), None);
        assert_eq!(limit_bytes(-1.0), None);
        assert_eq!(limit_bytes(2.0), Some(2 << 30));
        assert_eq!(limit_bytes(0.5), Some(1 << 29));
    }

    #[test]
    fn a_size_is_said_in_the_largest_unit_it_fills() {
        for (bytes, said) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (1 << 10, "1.0 KB"),
            (3 << 19, "1.5 MB"),
            (1 << 20, "1.0 MB"),
            (5 << 30, "5.0 GB"),
        ] {
            assert_eq!(size(bytes), said);
        }
    }

    #[test]
    fn the_log_of_rtq_is_rotated_at_the_size_that_is_set() {
        let limits = |rtq_log_mb| {
            Config {
                rtq_log_mb,
                rtq_log_keep: 3,
                ..Config::default()
            }
            .log_limits()
        };
        assert_eq!(limits(2.0).bytes, Some(2 << 20));
        assert_eq!(limits(0.5).bytes, Some(1 << 19));
        assert_eq!(limits(0.0).bytes, None);
        assert_eq!(limits(-1.0).bytes, None);
        assert_eq!(limits(2.0).keep, 3);
    }

    #[test]
    fn a_setting_about_files_says_which_they_are() {
        let store = Store {
            home: PathBuf::from("home"),
        };
        let home = &store.home;
        for (key, paths) in [
            ("web_log_mb", vec![home.join("tasks/<id>/output.log")]),
            ("keep_logs_gb", vec![home.join("tasks")]),
            (
                "keep_history",
                vec![home.join("history.jsonl"), home.join("parts.jsonl")],
            ),
            ("rtq_log_mb", vec![home.join("logs")]),
            ("rtq_log_keep", vec![home.join("logs")]),
            ("aging", vec![]),
        ] {
            assert_eq!(store.setting_paths(key), paths, "{key}");
        }
    }

    #[test]
    fn what_is_kept_of_a_task_is_read_back_from_its_folder() {
        let store = scratch("kept");
        fs::create_dir_all(store.task_dir(1)).unwrap();
        assert_eq!(store.load_script(1), None);
        assert_eq!(store.load_env_file(1), None);
        assert_eq!(store.load_refusal(1), None);
        assert_eq!(store.load_processes(1), None);
        assert_eq!(store.load_usage(1), None);

        let script = Script {
            path: "a.sh".into(),
            text: Some("echo".into()),
            note: None,
            as_now: false,
            calls: Vec::new(),
            line: None,
            again: Vec::new(),
            own_process: false,
        };
        let file = FileCopy {
            path: "a.env".into(),
            text: "A=1".into(),
        };
        let refusal = Refusal {
            path: "a.deny".into(),
            text: None,
            forced: true,
            matched: Some(3),
        };
        let tree = Tree {
            unread: 2,
            ..Tree::default()
        };
        let mut usage = Usage::default();
        usage.cores = 4;
        store.save_script(1, &script).unwrap();
        store.save_env_file(1, &file).unwrap();
        store.save_refusal(1, &refusal).unwrap();
        store.save_processes(1, &tree).unwrap();
        store.save_usage(1, &usage).unwrap();

        assert_eq!(store.load_script(1), Some(script));
        assert_eq!(store.load_env_file(1), Some(file));
        assert_eq!(store.load_refusal(1), Some(refusal));
        assert_eq!(store.load_processes(1), Some(tree));
        assert_eq!(store.load_usage(1), Some(usage));
        for name in [
            "script.json",
            "env_file.json",
            "refusal.json",
            "processes.json",
            "usage.json",
        ] {
            assert!(store.task_dir(1).join(name).is_file(), "{name}");
        }
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn the_files_of_the_background_process_are_in_the_home_folder() {
        let store = Store {
            home: PathBuf::from("home"),
        };
        assert_eq!(store.daemon_file(), store.home.join("daemon.json"));
        assert_eq!(store.daemon_lock(), store.home.join("daemon.lock"));
    }

    #[test]
    fn saved_tasks_are_read_in_the_order_of_their_ids() {
        let store = scratch("tasks");
        assert!(store.load_tasks().is_empty());
        for id in [10, 2] {
            store.save_task(&finished(id, None)).unwrap();
        }
        assert_eq!(store.load_task(2).map(|t| t.id), Some(2));
        let ids: Vec<u64> = store.load_tasks().iter().map(|t| t.id).collect();
        assert_eq!(ids, [2, 10]);
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_task_takes_as_much_disk_as_its_files() {
        let store = scratch("task-bytes");
        assert_eq!(store.task_bytes(1), 0);
        fs::create_dir_all(store.task_dir(1)).unwrap();
        fs::write(store.log_path(1), [0; 30]).unwrap();
        fs::write(store.task_dir(1).join("other"), [0; 12]).unwrap();
        assert_eq!(store.task_bytes(1), 42);
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn removing_an_older_task_leaves_the_highest_removed_id_alone() {
        let store = scratch("last-id");
        // Written by hand, so that writing it again would show.
        fs::write(store.home.join("last_id"), "7\n").unwrap();
        for id in [7, 3] {
            fs::create_dir_all(store.task_dir(id)).unwrap();
            store.remove_task(id).unwrap();
            assert_eq!(read(&store, "last_id"), "7\n");
        }
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn a_lower_limit_on_logs_warns_of_the_finished_tasks_it_deletes() {
        let store = scratch("log-warning");
        // The first is kept for the task that waits for it, the other two go.
        let mut waiting = Task::new(
            3,
            Spec {
                after: Some(1),
                ..Spec::default()
            },
        );
        waiting.state = State::Queued;
        for task in [finished(1, None), finished(2, None), waiting] {
            store.save_task(&task).unwrap();
            fs::write(store.log_path(task.id), [0; 4096]).unwrap();
        }
        let tiny = "0.000001";
        let bytes = size(store.task_bytes(2));
        assert_eq!(
            store.deletion_warning("keep_logs_gb", tiny).unwrap(),
            Some(format!(
                "1 finished task and its log, {bytes} in all, will be deleted for good."
            ))
        );
        store.save_task(&finished(4, None)).unwrap();
        fs::write(store.log_path(4), [0; 4096]).unwrap();
        let both = size(store.task_bytes(2) + store.task_bytes(4));
        assert_eq!(
            store.deletion_warning("keep_logs_gb", tiny).unwrap(),
            Some(format!(
                "2 finished tasks and their logs, {both} in all, will be deleted for good."
            ))
        );
        // Nothing more goes than with the setting as it is.
        assert_eq!(store.deletion_warning("keep_logs_gb", "0").unwrap(), None);
        store.set_config("keep_logs_gb", tiny).unwrap();
        for value in [tiny, "1", "0"] {
            assert_eq!(store.deletion_warning("keep_logs_gb", value).unwrap(), None);
        }
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn keeping_fewer_logs_of_rtq_warns_of_those_it_deletes() {
        let store = scratch("rtq-log-warning");
        fs::create_dir_all(store.log_dir()).unwrap();
        for name in ["rtq.1.log", "rtq.2.log", "rtq.3.log", "rtq.log"] {
            fs::write(store.log_dir().join(name), "line\n").unwrap();
        }
        let warned = |value| store.deletion_warning("rtq_log_keep", value).unwrap();
        assert_eq!(
            warned("2").as_deref(),
            Some("1 older log of rtq will be deleted for good.")
        );
        assert_eq!(
            warned("1").as_deref(),
            Some("2 older logs of rtq will be deleted for good.")
        );
        assert_eq!(warned("3"), None);
        assert_eq!(warned("0"), None);
        fs::remove_dir_all(store.home).unwrap();
    }

    #[test]
    fn run_times_of_scripts_are_kept_apart_and_counted_once_each() {
        let store = scratch("parts");
        assert!(store.history().is_empty());
        assert_eq!(store.parts().kinds(), 0);
        let parts = [("a", 3), ("a\truns", 2), ("b", 9)].map(|(k, v)| (k.to_string(), v));
        store.record_parts(&parts, 1).unwrap();
        let kept = store.parts();
        assert!(!kept.is_empty());
        assert_eq!(kept.len(), 3);
        assert_eq!(kept.kinds(), 2);
        assert_eq!(kept.estimate("a"), Some(3));
        assert_eq!(kept.estimate("a\truns"), Some(2));
        assert!(store.history().is_empty());
        assert_eq!(kind_of("a\truns"), "a");
        assert_eq!(kind_of("b"), "b");
        fs::remove_dir_all(store.home).unwrap();
    }
}

#[cfg(test)]
mod properties {
    use std::fs;

    use proptest::prelude::*;
    use proptest::sample::select;

    use super::{History, kind_of, tests::scratch};
    use crate::model::{Spec, Task};

    /// What the lines of a file should be after trimming: all those of the
    /// `keep` kinds found first from the end, in the order they were written.
    fn last_run(written: &[(String, u64, u64)], keep: usize) -> Vec<(String, u64, u64)> {
        let mut kept: Vec<&str> = Vec::new();
        for (key, ..) in written.iter().rev() {
            if kept.len() < keep && !kept.contains(&kind_of(key)) {
                kept.push(kind_of(key));
            }
        }
        written
            .iter()
            .filter(|(key, ..)| kept.contains(&kind_of(key)))
            .cloned()
            .collect()
    }

    // Each case writes files, so fewer are tried than usual.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn trimming_keeps_the_kinds_that_ran_last_and_no_more(
            // A key and how long after the line before it was written, which
            // is often no time at all.
            tasks in proptest::collection::vec(
                (select(&["a", "b", "c", "d", "e", "f"][..]), 0..3u64),
                0..30,
            ),
            // Some of these are the two numbers of one script.
            parts in proptest::collection::vec(
                (select(&["a", "a\truns", "b", "b\truns", "c", "d"][..]), 0..3u64),
                0..30,
            ),
            keep in 0..8usize,
        ) {
            let store = scratch("trim-properties");
            // The value is the line's number, so that no two lines look alike.
            let lines = |input: &[(&str, u64)]| {
                let mut at_ms = 0;
                input
                    .iter()
                    .zip(0u64..)
                    .map(|(&(key, later), n)| {
                        at_ms += later;
                        (key.to_string(), n, at_ms)
                    })
                    .collect::<Vec<_>>()
            };
            let (tasks, parts) = (lines(&tasks), lines(&parts));
            for (key, secs, at_ms) in &tasks {
                store.record_run(key, *secs, *at_ms).unwrap();
            }
            for (key, value, at_ms) in &parts {
                store.record_parts(&[(key.clone(), *value)], *at_ms).unwrap();
            }

            store.trim_history(keep).unwrap();

            let runs: Vec<_> = store.runs().into_iter().map(|e| (e.key, e.secs, e.at_ms)).collect();
            prop_assert_eq!(runs, last_run(&tasks, keep));
            let left: Vec<_> = store
                .part_runs()
                .into_iter()
                .map(|e| (e.key, e.value, e.at_ms))
                .collect();
            prop_assert_eq!(left, last_run(&parts, keep));
            fs::remove_dir_all(store.home).unwrap();
        }
    }

    proptest! {
        #[test]
        fn an_estimate_is_one_of_the_last_five_runs(
            runs in proptest::collection::vec(any::<u64>(), 0..20),
        ) {
            let history = |runs: &[u64]| {
                History::from_runs(runs.iter().map(|&secs| ("key".to_string(), secs)))
            };
            let last = &runs[runs.len().saturating_sub(5)..];
            let estimate = history(&runs).estimate("key");
            prop_assert_eq!(estimate, history(last).estimate("key"));
            match estimate {
                Some(secs) => prop_assert!(last.contains(&secs), "{} of {:?}", secs, last),
                None => prop_assert!(runs.is_empty()),
            }
        }
    }

    // These write files too.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn saved_tasks_are_listed_until_removed_and_no_id_comes_back(
            ids in proptest::collection::btree_set(1..40u64, 1..10),
            removed in proptest::collection::vec(any::<proptest::sample::Index>(), 0..10),
        ) {
            let store = scratch("task-properties");
            let mut left: Vec<u64> = ids.iter().copied().collect();
            for &id in &left {
                store.save_task(&Task::new(id, Spec::default())).unwrap();
            }
            let highest = *left.last().unwrap();
            for index in removed {
                if left.is_empty() {
                    break;
                }
                let id = left.remove(index.index(left.len()));
                store.remove_task(id).unwrap();
                prop_assert_eq!(store.task_bytes(id), 0);
            }
            let listed: Vec<u64> = store.load_tasks().iter().map(|t| t.id).collect();
            prop_assert_eq!(listed, left);
            prop_assert_eq!(store.last_id(), highest);
            fs::remove_dir_all(store.home).unwrap();
        }

        #[test]
        fn saving_one_setting_changes_that_one_only(
            saved in proptest::collection::vec(
                prop_oneof![
                    select(&["shortest", "fifo"][..]).prop_map(|v| ("order", v.to_string())),
                    (0..100u32).prop_map(|v| ("aging", v.to_string())),
                    any::<u16>().prop_map(|v| ("web_port", v.to_string())),
                    (2..100u64).prop_map(|v| ("web_refresh_secs", v.to_string())),
                    (0..100u32).prop_map(|v| ("web_log_mb", v.to_string())),
                    (0..100u32).prop_map(|v| ("keep_logs_gb", v.to_string())),
                    any::<u32>().prop_map(|v| ("keep_history", v.to_string())),
                    (0..100u32).prop_map(|v| ("rtq_log_mb", v.to_string())),
                    any::<u32>().prop_map(|v| ("rtq_log_keep", v.to_string())),
                ],
                1..8,
            ),
        ) {
            let store = scratch("setting-properties");
            let values = || -> Vec<(&str, String)> {
                let settings = store.config().unwrap().settings();
                settings.into_iter().map(|s| (s.key, s.value)).collect()
            };
            let mut expected = values();
            for (key, value) in saved {
                store.set_config(key, &value).unwrap();
                expected.iter_mut().find(|(k, _)| *k == key).unwrap().1 = value;
                prop_assert_eq!(values(), expected.clone());
            }
            fs::remove_dir_all(store.home).unwrap();
        }
    }
}
