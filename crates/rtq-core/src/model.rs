//! The data shared by the command line, the background process and the web page.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::deny::Refusal;
use crate::launch;
use crate::lookup::FileCopy;
use crate::script::Script;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A time as rtq writes every one it saves or shows: `2026-01-31 23:59:59`, in
/// local time.
pub fn date_text(ms: u64) -> String {
    match rtq_sys::local_time(ms) {
        Some(t) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        ),
        // Only for a time no calendar reaches.
        None => format!("{ms} ms after 1970"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    Cpu,
    Gpu,
    Disk,
}

impl Resource {
    pub fn label(self) -> &'static str {
        match self {
            Resource::Cpu => "cpu",
            Resource::Gpu => "gpu",
            Resource::Disk => "disk",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    /// rtq stopped while the task was running.
    Interrupted,
}

impl State {
    pub fn is_finished(self) -> bool {
        !matches!(self, State::Queued | State::Running)
    }

    pub fn label(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Succeeded => "succeeded",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Interrupted => "interrupted",
        }
    }
}

/// What rtq does once the running task has ended, when it was asked to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stopping {
    Stop,
    Restart,
}

/// The text shown and saved in place of a hidden value.
pub const HIDDEN: &str = "****";

/// Whether a variable's name says that its value is likely secret.
pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASS", "KEY", "AUTH"]
        .iter()
        .any(|word| name.contains(word))
}

/// How urgent the submitter says a task is. In the order they are picked: every
/// waiting task of one comes before any of the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    #[default]
    Normal,
    Low,
}

/// What the submitter asked for.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Spec {
    /// Program and arguments, or one command line when `shell` is set.
    pub command: Vec<String>,
    #[serde(default)]
    pub shell: bool,
    pub cwd: String,
    pub name: Option<String>,
    #[serde(default)]
    pub needs: Vec<Resource>,
    pub estimate_secs: Option<u64>,
    /// The command line that is asked how long the task will take.
    #[serde(default)]
    pub estimator_shell: Option<String>,
    /// What it answered. Only carried to the background process, which keeps it
    /// in `own_estimates`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimator_secs: Option<u64>,
    /// The script that line names, as it was before it was asked. Only carried
    /// to the background process, which keeps it apart, as it can be large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimator_script: Option<Script>,
    #[serde(default)]
    pub priority: Priority,
    /// Tasks with the same key share their run time history.
    pub key: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    /// The submitter's environment. Removed from disk when the task finishes.
    pub env: Option<BTreeMap<String, String>>,
    /// The variables given with `--env`, `--secret-env` or an env file, as they
    /// may be shown: hidden values are already replaced.
    #[serde(default)]
    pub set_env: BTreeMap<String, String>,
    /// Folders an env file added in front of inherited variables, as name and
    /// folder in the order they were added. Kept apart from `set_env`, so that
    /// no inherited value is saved with them.
    #[serde(default)]
    pub prepended: Vec<(String, String)>,
    /// The names in `env`, kept once that is removed.
    #[serde(default)]
    pub env_names: Vec<String>,
    /// The `rtq` command that added the task, with its flags. Tasks added
    /// before this was recorded do not have it.
    #[serde(default)]
    pub rtq_command: Option<String>,
    /// The options given in that command, by name, with their values as typed.
    #[serde(default)]
    pub rtq_options: Option<Vec<(String, String)>>,
    /// The task this one was made from with `resubmit`. Tasks resubmitted
    /// before this was recorded do not have it.
    #[serde(default)]
    pub resubmit_of: Option<u64>,
    /// The variables with a hidden value that `resubmit` changed, found while
    /// the old values were still there. `None` when they were gone, so that it
    /// cannot be known.
    #[serde(default)]
    pub changed_secrets: Option<Vec<String>>,
    /// The task that must succeed before this one starts. Always an earlier
    /// one, so tasks cannot wait for each other in a circle.
    #[serde(default)]
    pub after: Option<u64>,
    /// How many times to run the command. None runs it once, without counting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
    /// The env file as it may be shown. Only carried to the background process,
    /// which keeps it apart, as only the view of one task needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<FileCopy>,
    /// Only on the way to the background process, which puts it in a file of
    /// its own: it can be large, and only the view of one task shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
}

impl Spec {
    /// How many times the command runs.
    pub fn runs(&self) -> u32 {
        self.repeat.map_or(1, |times| times.max(1))
    }

    pub fn command_line(&self) -> String {
        self.command.join(" ")
    }

    /// Removes the values of the environment, which may hold secrets, and
    /// keeps the names.
    pub fn forget_env(&mut self) {
        if let Some(env) = self.env.take() {
            self.env_names = env.into_keys().collect();
        }
    }

    /// Every variable of the task, as it may be shown. There is no value for an
    /// inherited variable of a finished task.
    pub fn environment(&self) -> Vec<(String, Option<String>)> {
        let shown = |name: &String, value: Option<&String>| match self.set_env.get(name) {
            Some(given) => Some(given.clone()),
            None if value.is_some() && is_secret_name(name) => Some(HIDDEN.into()),
            None => value.cloned(),
        };
        match &self.env {
            Some(env) => env
                .iter()
                .map(|(name, value)| (name.clone(), shown(name, Some(value))))
                .collect(),
            None => self
                .env_names
                .iter()
                .map(|name| (name.clone(), shown(name, None)))
                .collect(),
        }
    }

    /// The submitter's `PATH`, where programs are looked up.
    pub fn search_path(&self) -> Option<&str> {
        launch::search_path(self.env.as_ref()?)
    }

    pub fn title(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.command_line())
    }
}

/// What a task was expected to take apart from `--estimate`, worked out when it
/// was added, whether or not that was used. Saved because history moves on, and
/// soon includes the task's own run, and a program is asked only once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnEstimates {
    /// From earlier runs with the same key. None when there were none.
    pub history_secs: Option<u64>,
    /// What the line given with `--estimator-shell` answered.
    #[serde(default)]
    pub estimator_secs: Option<u64>,
    /// What the scripts add up to, when every part of them was known.
    #[serde(default)]
    pub scripts_secs: Option<u64>,
    /// What the known parts add up to, when some were not.
    #[serde(default)]
    pub scripts_at_least_secs: Option<u64>,
}

/// What one script of a task was expected to take.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptEstimate {
    pub path: String,
    pub ms: u64,
    /// Every part of it was known.
    pub complete: bool,
}

/// What one program line of a script was expected to take. Told apart by where
/// it stands rather than by what it says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramEstimate {
    /// The script that has the line.
    pub path: String,
    pub line: usize,
    /// Which of the programs of that line, the first being 0.
    pub nth: usize,
    /// None if this command line was not run before, or cannot be told.
    pub ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub spec: Spec,
    pub state: State,
    pub submitted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// The three times above as `date_text` wrote them when they came, so that
    /// a later change of time zone does not rewrite what happened. Tasks saved
    /// before this was recorded do not have them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    pub note: Option<String>,
    /// Waits ahead of every other task: it was killed to stop rtq at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
    /// Tasks added before this was recorded do not have it.
    #[serde(default)]
    pub own_estimates: Option<OwnEstimates>,
    /// Of each script, the task's own first; none for a task without scripts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_estimates: Vec<ScriptEstimate>,
    /// Of each line of those scripts that runs a program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub program_estimates: Vec<ProgramEstimate>,
}

impl Task {
    pub fn new(id: u64, spec: Spec) -> Task {
        let now = now_ms();
        Task {
            id,
            spec,
            state: State::Queued,
            submitted_ms: now,
            started_ms: None,
            finished_ms: None,
            added_at: Some(date_text(now)),
            started_at: None,
            finished_at: None,
            exit_code: None,
            note: None,
            first: false,
            own_estimates: None,
            script_estimates: Vec::new(),
            program_estimates: Vec::new(),
        }
    }

    /// Sets or, for a task that is to run again, takes back when it started.
    pub fn set_started(&mut self, ms: Option<u64>) {
        self.started_ms = ms;
        self.started_at = ms.map(date_text);
    }

    pub fn set_finished(&mut self, ms: u64) {
        self.finished_ms = Some(ms);
        self.finished_at = Some(date_text(ms));
    }

    /// When it was added, as saved, or else made the same way.
    pub fn added_text(&self) -> String {
        (self.added_at.clone()).unwrap_or_else(|| date_text(self.submitted_ms))
    }

    pub fn started_text(&self) -> Option<String> {
        (self.started_at.clone()).or_else(|| self.started_ms.map(date_text))
    }

    pub fn finished_text(&self) -> Option<String> {
        (self.finished_at.clone()).or_else(|| self.finished_ms.map(date_text))
    }

    /// Seconds the task has run, or ran.
    pub fn run_secs(&self, now: u64) -> Option<u64> {
        let start = self.started_ms?;
        Some(self.finished_ms.unwrap_or(now).saturating_sub(start) / 1000)
    }
}

/// Parses "90", "90s", "5m", "1h30m".
pub fn parse_duration(text: &str) -> Result<u64, String> {
    let bad = || format!("'{text}' is not a duration (examples: 45s, 5m, 1h30m)");
    let text = text.trim();
    if let Ok(secs) = text.parse::<u64>() {
        return Ok(secs);
    }
    let mut total: u64 = 0;
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return Err(bad()),
        };
        let n: u64 = digits.parse().map_err(|_| bad())?;
        total = n
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(bad)?;
        digits.clear();
    }
    if !digits.is_empty() || text.is_empty() {
        return Err(bad());
    }
    Ok(total)
}

pub fn format_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_the_clock_in_milliseconds() {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        assert!(now_ms().abs_diff(clock.as_millis() as u64) < 60_000);
    }

    #[test]
    fn a_time_is_written_as_a_date_and_a_time_of_day_here() {
        let ms = 1_798_496_415_123;
        let t = rtq_sys::local_time(ms).unwrap();
        assert_eq!(
            date_text(ms),
            format!(
                "{}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            )
        );
        assert_eq!(date_text(ms).len(), 19);
        assert_eq!(date_text(u64::MAX), format!("{} ms after 1970", u64::MAX));
    }

    #[test]
    fn a_time_is_saved_as_text_when_it_comes() {
        let mut task = Task::new(1, Spec::default());
        assert_eq!(task.added_at, Some(date_text(task.submitted_ms)));
        assert_eq!((task.started_text(), task.finished_text()), (None, None));
        task.set_started(Some(1_000_000));
        task.set_finished(2_000_000);
        assert_eq!(task.started_at, Some(date_text(1_000_000)));
        assert_eq!(task.finished_at, Some(date_text(2_000_000)));
        assert_eq!(task.finished_ms, Some(2_000_000));
        task.set_started(None);
        assert_eq!((task.started_ms, task.started_text()), (None, None));
    }

    /// What was saved is what is shown, and a task saved without it gets the
    /// same text from its milliseconds.
    #[test]
    fn the_saved_text_is_shown_or_else_made() {
        let mut task = Task::new(1, Spec::default());
        task.added_at = Some("then".into());
        task.started_at = Some("later".into());
        task.finished_at = Some("last".into());
        assert_eq!(task.added_text(), "then");
        assert_eq!(task.started_text().as_deref(), Some("later"));
        assert_eq!(task.finished_text().as_deref(), Some("last"));
        task.added_at = None;
        task.started_at = None;
        task.finished_at = None;
        (task.started_ms, task.finished_ms) = (Some(5000), Some(9000));
        assert_eq!(task.added_text(), date_text(task.submitted_ms));
        assert_eq!(task.started_text(), Some(date_text(5000)));
        assert_eq!(task.finished_text(), Some(date_text(9000)));
    }

    #[test]
    fn a_resource_is_called_as_it_is_saved() {
        for resource in [Resource::Cpu, Resource::Gpu, Resource::Disk] {
            let saved = serde_json::to_string(&resource).unwrap();
            assert_eq!(saved, format!("\"{}\"", resource.label()));
        }
    }

    #[test]
    fn programs_are_looked_up_in_the_path_of_the_task() {
        let mut spec = Spec::default();
        assert_eq!(spec.search_path(), None);
        spec.env = Some(BTreeMap::from([("HOME".into(), "home".into())]));
        assert_eq!(spec.search_path(), None);
        spec.env = Some(BTreeMap::from([("PATH".into(), "programs".into())]));
        assert_eq!(spec.search_path(), Some("programs"));
    }

    #[test]
    fn a_task_is_titled_by_its_name_or_else_its_command() {
        let mut spec = Spec {
            command: vec!["cargo".into(), "test".into()],
            ..Spec::default()
        };
        assert_eq!(spec.title(), "cargo test");
        spec.name = Some("checks".into());
        assert_eq!(spec.title(), "checks");
    }

    #[test]
    fn secret_names() {
        for name in [
            "GITHUB_TOKEN",
            "client_secret",
            "PGPASSWORD",
            "ApiKey",
            "AUTH",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["PATH", "RUST_LOG", "CARGO_TERM_COLOR"] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn a_finished_task_keeps_names_and_only_the_given_values() {
        let pairs = |list: &[(&str, &str)]| {
            list.iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        let mut spec = Spec {
            env: Some(pairs(&[
                ("GIVEN", "a"),
                ("HOME", "b"),
                ("HUSH", "c"),
                ("NPM_TOKEN", "d"),
            ])),
            set_env: pairs(&[("GIVEN", "a"), ("HUSH", HIDDEN)]),
            ..Spec::default()
        };
        let shown = |spec: &Spec| {
            spec.environment()
                .into_iter()
                .map(|(n, v)| format!("{n}={}", v.unwrap_or("?".into())))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shown(&spec),
            ["GIVEN=a", "HOME=b", "HUSH=****", "NPM_TOKEN=****"]
        );
        spec.forget_env();
        // Cancelling or finishing again must not lose the names.
        spec.forget_env();
        assert_eq!(spec.env, None);
        assert_eq!(
            shown(&spec),
            ["GIVEN=a", "HOME=?", "HUSH=****", "NPM_TOKEN=?"]
        );
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Ok(90));
        assert_eq!(parse_duration("45s"), Ok(45));
        assert_eq!(parse_duration("5m"), Ok(300));
        assert_eq!(parse_duration("1h30m"), Ok(5400));
        for bad in ["", "5x", "m", "1h30"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn seconds_are_shown_in_the_two_largest_units() {
        for (secs, shown) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m 00s"),
            (3599, "59m 59s"),
            (3600, "1h 00m"),
            (3725, "1h 02m"),
        ] {
            assert_eq!(format_secs(secs), shown);
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::{format_secs, parse_duration};

    const PIECES: &[&str] = &[
        "0",
        "1",
        "9",
        "99999999999999999999",
        "s",
        "m",
        "h",
        " ",
        "+",
    ];

    proptest! {
        #[test]
        fn any_text_is_read_or_refused(text in crate::testing::text(PIECES)) {
            let _ = parse_duration(&text);
        }

        #[test]
        fn a_number_with_a_unit_is_that_many_seconds(
            number in prop_oneof![0..100_000u64, any::<u64>()],
            (unit, secs) in prop_oneof![Just(("s", 1)), Just(("m", 60)), Just(("h", 3600))],
        ) {
            let read = parse_duration(&format!("{number}{unit}"));
            match number.checked_mul(secs) {
                Some(total) => prop_assert_eq!(read, Ok(total)),
                None => prop_assert!(read.is_err()),
            }
        }

        /// From an hour on, the seconds are not shown.
        #[test]
        fn a_shown_time_reads_back_as_what_it_shows(
            secs in prop_oneof![0..10_000u64, any::<u64>()],
        ) {
            let shown = format_secs(secs).replace(' ', "");
            let left_out = if secs < 3600 { 0 } else { secs % 60 };
            prop_assert_eq!(parse_duration(&shown), Ok(secs - left_out));
        }

        /// Also one that only the number itself is too large for.
        #[test]
        fn a_number_past_the_largest_is_an_error(
            number in u128::from(u64::MAX) + 1..,
            unit in "[smh]?",
        ) {
            let text = format!("{number}{unit}");
            prop_assert!(parse_duration(&text).is_err());
        }
    }
}
