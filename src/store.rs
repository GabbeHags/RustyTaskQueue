//! Everything rtq keeps on disk, under `~/.rtq` (or `RTQ_HOME`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::Task;
use crate::platform::ExternalLock;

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
    /// Windows only: a named mutex to hold while a task runs, so that scripts
    /// which take the same mutex do not run at the same time as rtq's tasks.
    pub external_lock: String,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            order: Order::default(),
            aging: 1.0,
            web_port: 7878,
            external_lock: String::new(),
        }
    }
}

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
        "The task with the shortest expected time starts first. Waiting raises a task's priority.",
    ),
    (
        "fifo",
        "First in, first out: tasks start in the order they were added.",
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
            _ => self.external_lock.clone(),
        }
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
                "Only for the shortest order: how many seconds of expected run time one second \
                 of waiting makes up for. Higher lets long tasks go sooner; 0 ignores waiting.",
            ),
            setting(
                "web_port",
                "number",
                "The port of this page. If it is taken, or set to 0, a free port is used.",
            ),
            setting(
                "external_lock",
                "text",
                "Windows only: the name of a Global\\ mutex to hold while a task runs, so that scripts \
                 which take the same mutex do not run at the same time as rtq's tasks. \
                 Leave empty for none.",
            ),
        ]
    }
}

/// How to reach the running background process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub web_port: u16,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
struct HistoryEntry {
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
        // Not under AppData: packaged apps get a private copy of it on Windows,
        // and then agents and your own terminal would see different queues.
        let home = match std::env::var_os("RTQ_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => std::env::home_dir()
                .context("cannot find your home folder; set RTQ_HOME")?
                .join(".rtq"),
        };
        Store::at(home)
    }

    /// Uses `home`, creating it if needed.
    pub fn at(home: PathBuf) -> Result<Store> {
        fs::create_dir_all(home.join("tasks"))
            .with_context(|| format!("cannot create {}", home.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Store { home })
    }

    pub fn task_dir(&self, id: u64) -> PathBuf {
        self.home.join("tasks").join(id.to_string())
    }

    pub fn log_path(&self, id: u64) -> PathBuf {
        self.task_dir(id).join("output.log")
    }

    pub fn daemon_file(&self) -> PathBuf {
        self.home.join("daemon.json")
    }

    pub fn daemon_lock(&self) -> PathBuf {
        self.home.join("daemon.lock")
    }

    pub fn save_task(&self, task: &Task) -> Result<()> {
        let dir = self.task_dir(task.id);
        fs::create_dir_all(&dir)?;
        write_replace(&dir.join("task.json"), &serde_json::to_vec_pretty(task)?)
    }

    pub fn load_task(&self, id: u64) -> Option<Task> {
        let bytes = fs::read(self.task_dir(id).join("task.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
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

    /// The highest id ever used, including folders without a readable task file.
    pub fn last_id(&self) -> u64 {
        fs::read_dir(self.home.join("tasks"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .max()
            .unwrap_or(0)
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    pub fn config(&self) -> Result<Config> {
        let path = self.config_file();
        match fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("bad config {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_config(&self, key: &str, value: &str) -> Result<()> {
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
            "external_lock" => {
                let name = value.trim();
                // A name Windows refuses would stall the queue.
                if !name.is_empty() {
                    ExternalLock::open(name)
                        .with_context(|| format!("cannot use '{name}' as external_lock"))?;
                }
                config.external_lock = name.to_string();
            }
            _ => bail!("unknown setting '{key}' (order, aging, web_port, external_lock)"),
        }
        write_replace(&self.config_file(), toml::to_string(&config)?.as_bytes())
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
            .open(self.home.join("history.jsonl"))?;
        writeln!(file, "{}", serde_json::to_string(&entry)?)?;
        Ok(())
    }

    pub fn history(&self) -> History {
        let text = fs::read_to_string(self.home.join("history.jsonl")).unwrap_or_default();
        History::from_runs(text.lines().filter_map(|line| {
            let entry: HistoryEntry = serde_json::from_str(line).ok()?;
            Some((entry.key, entry.secs))
        }))
    }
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
}
