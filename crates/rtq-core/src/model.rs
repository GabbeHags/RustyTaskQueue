//! The data shared by the command line, the background process and the web page.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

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
    /// The variables given with `--env`, `--secret-env` or an env file, as they
    /// may be shown: hidden values are already replaced.
    #[serde(default)]
    pub set_env: BTreeMap<String, String>,
    /// Folders an env file added in front of inherited variables, as name and
    /// folder in the order they were added. Kept apart from `set_env`, so that
    /// no inherited value is saved with them.
    #[serde(default)]
    pub prepended: Vec<(String, String)>,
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

    pub fn title(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.command_line())
    }
}

/// The variables of a task by name, with their values, which may hold secrets.
pub type Env = BTreeMap<String, String>;

/// A task as it is sent to the background process: what was asked for, with the
/// submitter's environment.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Submission {
    #[serde(flatten)]
    pub spec: Spec,
    pub env: Option<Env>,
    /// Only `task.json` has names without values, of a finished task. Here for
    /// the messages of every release, which hold it.
    #[serde(default)]
    pub env_names: Vec<String>,
}

impl From<Spec> for Submission {
    fn from(spec: Spec) -> Submission {
        Submission {
            spec,
            ..Submission::default()
        }
    }
}

/// What was asked for, with as much of the environment as is still there: the
/// values until the task finishes, and then the names.
pub trait Asked {
    fn spec(&self) -> &Spec;

    fn env(&self) -> Option<&Env>;

    /// The names of the variables whose values are gone.
    fn env_names(&self) -> &[String];

    /// Every variable of the task, as it may be shown. There is no value for an
    /// inherited variable of a finished task.
    fn environment(&self) -> Vec<(String, Option<String>)> {
        let shown = |name: &String, value: Option<&String>| match self.spec().set_env.get(name) {
            Some(given) => Some(given.clone()),
            None if value.is_some() && is_secret_name(name) => Some(HIDDEN.into()),
            None => value.cloned(),
        };
        match self.env() {
            Some(env) => env
                .iter()
                .map(|(name, value)| (name.clone(), shown(name, Some(value))))
                .collect(),
            None => self
                .env_names()
                .iter()
                .map(|name| (name.clone(), shown(name, None)))
                .collect(),
        }
    }

    /// The submitter's `PATH`, where programs are looked up.
    fn search_path(&self) -> Option<&str> {
        launch::search_path(self.env()?)
    }
}

impl Asked for Submission {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn env(&self) -> Option<&Env> {
        self.env.as_ref()
    }

    fn env_names(&self) -> &[String] {
        &self.env_names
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

/// A time of a task, with the text that `date_text` wrote for it when it came,
/// so that a later change of time zone does not rewrite what happened. Tasks
/// saved before that was recorded do not have the text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Time {
    ms: u64,
    text: Option<String>,
}

impl Time {
    fn at(ms: u64) -> Time {
        Time {
            ms,
            text: Some(date_text(ms)),
        }
    }

    fn text(&self) -> String {
        self.text.clone().unwrap_or_else(|| date_text(self.ms))
    }
}

/// How a finished task ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    /// No exit code: it could not start, or something else killed it.
    Failed(Option<i32>),
    /// No exit code unless it was cancelled while it ran.
    Cancelled(Option<i32>),
    /// rtq stopped while the task was running.
    Interrupted,
}

impl Outcome {
    pub fn state(self) -> State {
        match self {
            Outcome::Succeeded => State::Succeeded,
            Outcome::Failed(_) => State::Failed,
            Outcome::Cancelled(_) => State::Cancelled,
            Outcome::Interrupted => State::Interrupted,
        }
    }

    pub fn exit_code(self) -> Option<i32> {
        match self {
            Outcome::Succeeded => Some(0),
            Outcome::Failed(code) | Outcome::Cancelled(code) => code,
            Outcome::Interrupted => None,
        }
    }
}

/// What only a waiting task has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued {
    env: Option<Env>,
    /// Waits ahead of every other task: it was killed to stop rtq at once.
    first: bool,
    note: Option<String>,
}

/// What only a running task has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    env: Option<Env>,
    started: Time,
}

/// What only a finished task has. There is no place for the values of its
/// environment, so they cannot be saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    env_names: Vec<String>,
    /// None for one that ended while it waited.
    started: Option<Time>,
    finished: Time,
    outcome: Outcome,
    note: Option<String>,
}

/// The state of a task whose state is only known when rtq runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Queued(Queued),
    Running(Running),
    Finished(Finished),
}

/// What is in the state of a task, whichever type it has.
pub enum StageRef<'a> {
    Queued(&'a Queued),
    Running(&'a Running),
    Finished(&'a Finished),
}

/// A state that a task can be in. Through it tasks of different states are read
/// as one kind, `&AnyTask`.
pub trait AnyState {
    fn stage_ref(&self) -> StageRef<'_>;
}

impl AnyState for Queued {
    fn stage_ref(&self) -> StageRef<'_> {
        StageRef::Queued(self)
    }
}

impl AnyState for Running {
    fn stage_ref(&self) -> StageRef<'_> {
        StageRef::Running(self)
    }
}

impl AnyState for Finished {
    fn stage_ref(&self) -> StageRef<'_> {
        StageRef::Finished(self)
    }
}

impl AnyState for Stage {
    fn stage_ref(&self) -> StageRef<'_> {
        match self {
            Stage::Queued(state) => StageRef::Queued(state),
            Stage::Running(state) => StageRef::Running(state),
            Stage::Finished(state) => StageRef::Finished(state),
        }
    }
}

/// A task in whatever state, to read. Every `&Task<S>` is one.
pub type AnyTask = Task<dyn AnyState>;

/// A task in the state `S`. It changes state only through a method that takes
/// it by value, and `stage` tells which of those it has.
#[derive(Clone, Debug)]
pub struct Task<S: ?Sized = Stage> {
    pub id: u64,
    pub spec: Spec,
    pub submitted_ms: u64,
    /// `submitted_ms` as `date_text` wrote it.
    added_at: Option<String>,
    /// Tasks added before this was recorded do not have it.
    pub own_estimates: Option<OwnEstimates>,
    /// Of each script, the task's own first; none for a task without scripts.
    pub script_estimates: Vec<ScriptEstimate>,
    /// Of each line of those scripts that runs a program.
    pub program_estimates: Vec<ProgramEstimate>,
    /// The last field, so that `&Task<S>` can be read as `&AnyTask`.
    state: S,
}

/// A task by its state.
pub enum Staged {
    Queued(Task<Queued>),
    Running(Task<Running>),
    Finished(Task<Finished>),
}

impl<S> Task<S> {
    /// The same task with `state`, and the state it had.
    fn swap<T>(self, state: T) -> (Task<T>, S) {
        let task = Task {
            id: self.id,
            spec: self.spec,
            submitted_ms: self.submitted_ms,
            added_at: self.added_at,
            own_estimates: self.own_estimates,
            script_estimates: self.script_estimates,
            program_estimates: self.program_estimates,
            state,
        };
        (task, self.state)
    }

    fn with<T>(self, change: impl FnOnce(S) -> T) -> Task<T> {
        let (task, state) = self.swap(());
        task.swap(change(state)).0
    }
}

impl Task<Queued> {
    pub fn new(id: u64, submission: impl Into<Submission>) -> Task<Queued> {
        Task::new_at(now_ms(), id, submission)
    }

    /// The same, added at a time that the caller gives.
    pub fn new_at(now: u64, id: u64, submission: impl Into<Submission>) -> Task<Queued> {
        let Submission { spec, env, .. } = submission.into();
        Task {
            id,
            spec,
            submitted_ms: now,
            added_at: Some(date_text(now)),
            own_estimates: None,
            script_estimates: Vec::new(),
            program_estimates: Vec::new(),
            state: Queued {
                env,
                first: false,
                note: None,
            },
        }
    }

    pub fn start(self, now: u64) -> Task<Running> {
        self.with(|queued| Running {
            env: queued.env,
            started: Time::at(now),
        })
    }

    /// Ends a task that never started.
    pub fn cancel(self, now: u64, note: Option<String>) -> Task<Finished> {
        self.with(|queued| Finished {
            env_names: names(queued.env),
            started: None,
            finished: Time::at(now),
            outcome: Outcome::Cancelled(None),
            note,
        })
    }
}

impl Task<Running> {
    pub fn end(self, now: u64, outcome: Outcome, note: Option<String>) -> Task<Finished> {
        self.with(|running| Finished {
            env_names: names(running.env),
            started: Some(running.started),
            finished: Time::at(now),
            outcome,
            note,
        })
    }

    /// Back to waiting, ahead of every other task, with its environment.
    pub fn requeue(self, note: String) -> Task<Queued> {
        self.with(|running| Queued {
            env: running.env,
            first: true,
            note: Some(note),
        })
    }
}

fn names(env: Option<Env>) -> Vec<String> {
    env.map_or_else(Vec::new, |env| env.into_keys().collect())
}

impl From<Task<Queued>> for Task {
    fn from(task: Task<Queued>) -> Task {
        task.with(Stage::Queued)
    }
}

impl From<Task<Running>> for Task {
    fn from(task: Task<Running>) -> Task {
        task.with(Stage::Running)
    }
}

impl From<Task<Finished>> for Task {
    fn from(task: Task<Finished>) -> Task {
        task.with(Stage::Finished)
    }
}

impl Task {
    pub fn stage(self) -> Staged {
        let (task, stage) = self.swap(());
        match stage {
            Stage::Queued(state) => Staged::Queued(task.swap(state).0),
            Stage::Running(state) => Staged::Running(task.swap(state).0),
            Stage::Finished(state) => Staged::Finished(task.swap(state).0),
        }
    }

    /// Takes the task `id` out of `tasks` if it waits. One in another state
    /// stays.
    pub(crate) fn take_queued(tasks: &mut BTreeMap<u64, Task>, id: u64) -> Option<Task<Queued>> {
        match tasks.remove(&id)?.stage() {
            Staged::Queued(task) => return Some(task),
            Staged::Running(task) => tasks.insert(id, task.into()),
            Staged::Finished(task) => tasks.insert(id, task.into()),
        };
        None
    }
}

impl<S: AnyState + ?Sized> Task<S> {
    /// A copy that says by itself which state it is in.
    pub fn to_task(&self) -> Task {
        Task {
            id: self.id,
            spec: self.spec.clone(),
            submitted_ms: self.submitted_ms,
            added_at: self.added_at.clone(),
            own_estimates: self.own_estimates,
            script_estimates: self.script_estimates.clone(),
            program_estimates: self.program_estimates.clone(),
            state: match self.state.stage_ref() {
                StageRef::Queued(state) => Stage::Queued(state.clone()),
                StageRef::Running(state) => Stage::Running(state.clone()),
                StageRef::Finished(state) => Stage::Finished(state.clone()),
            },
        }
    }

    /// When it was added, as saved, or else made the same way.
    pub fn added_text(&self) -> String {
        (self.added_at.clone()).unwrap_or_else(|| date_text(self.submitted_ms))
    }

    pub fn state(&self) -> State {
        match self.state.stage_ref() {
            StageRef::Queued(_) => State::Queued,
            StageRef::Running(_) => State::Running,
            StageRef::Finished(finished) => finished.outcome.state(),
        }
    }

    pub fn first(&self) -> bool {
        matches!(self.state.stage_ref(), StageRef::Queued(queued) if queued.first)
    }

    pub fn note(&self) -> Option<&str> {
        match self.state.stage_ref() {
            StageRef::Queued(queued) => queued.note.as_deref(),
            StageRef::Running(_) => None,
            StageRef::Finished(finished) => finished.note.as_deref(),
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self.state.stage_ref() {
            StageRef::Finished(finished) => finished.outcome.exit_code(),
            _ => None,
        }
    }

    fn started(&self) -> Option<&Time> {
        match self.state.stage_ref() {
            StageRef::Queued(_) => None,
            StageRef::Running(running) => Some(&running.started),
            StageRef::Finished(finished) => finished.started.as_ref(),
        }
    }

    fn finished(&self) -> Option<&Time> {
        match self.state.stage_ref() {
            StageRef::Finished(finished) => Some(&finished.finished),
            _ => None,
        }
    }

    pub fn started_ms(&self) -> Option<u64> {
        self.started().map(|time| time.ms)
    }

    pub fn finished_ms(&self) -> Option<u64> {
        self.finished().map(|time| time.ms)
    }

    pub fn started_text(&self) -> Option<String> {
        self.started().map(Time::text)
    }

    pub fn finished_text(&self) -> Option<String> {
        self.finished().map(Time::text)
    }

    /// Seconds the task has run, or ran.
    pub fn run_secs(&self, now: u64) -> Option<u64> {
        let start = self.started_ms()?;
        Some(self.finished_ms().unwrap_or(now).saturating_sub(start) / 1000)
    }
}

impl<S: AnyState + ?Sized> Asked for Task<S> {
    fn spec(&self) -> &Spec {
        &self.spec
    }

    fn env(&self) -> Option<&Env> {
        match self.state.stage_ref() {
            StageRef::Queued(queued) => queued.env.as_ref(),
            StageRef::Running(running) => running.env.as_ref(),
            StageRef::Finished(_) => None,
        }
    }

    fn env_names(&self) -> &[String] {
        match self.state.stage_ref() {
            StageRef::Finished(finished) => &finished.env_names,
            _ => &[],
        }
    }
}

/// A task as `task.json` has it: every field of every state beside the state.
/// Only here are the two turned into each other.
#[derive(Serialize, Deserialize)]
struct Record {
    id: u64,
    spec: Submission,
    state: State,
    submitted_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    added_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    exit_code: Option<i32>,
    note: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    first: bool,
    #[serde(default)]
    own_estimates: Option<OwnEstimates>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    script_estimates: Vec<ScriptEstimate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    program_estimates: Vec<ProgramEstimate>,
}

impl From<Record> for Task {
    /// What a record holds that its state has no place for is left behind. A
    /// time that its state needs and it lacks is the last one before it.
    fn from(record: Record) -> Task {
        let submitted = record.submitted_ms;
        let started = record.started_ms.map(|ms| Time {
            ms,
            text: record.started_at,
        });
        let Submission {
            spec,
            env,
            env_names,
        } = record.spec;
        let finished = |outcome, env: Option<Env>, started: Option<Time>| {
            let last = started.as_ref().map_or(submitted, |time| time.ms);
            Stage::Finished(Finished {
                env_names: env.map_or(env_names, |env| env.into_keys().collect()),
                started,
                finished: record.finished_ms.map_or(Time::at(last), |ms| Time {
                    ms,
                    text: record.finished_at,
                }),
                outcome,
                note: record.note.clone(),
            })
        };
        let state = match record.state {
            State::Queued => Stage::Queued(Queued {
                env,
                first: record.first,
                note: record.note,
            }),
            State::Running => Stage::Running(Running {
                env,
                started: started.unwrap_or_else(|| Time::at(submitted)),
            }),
            State::Succeeded => finished(Outcome::Succeeded, env, started),
            State::Failed => finished(Outcome::Failed(record.exit_code), env, started),
            State::Cancelled => finished(Outcome::Cancelled(record.exit_code), env, started),
            State::Interrupted => finished(Outcome::Interrupted, env, started),
        };
        Task {
            id: record.id,
            spec,
            submitted_ms: submitted,
            added_at: record.added_at,
            own_estimates: record.own_estimates,
            script_estimates: record.script_estimates,
            program_estimates: record.program_estimates,
            state,
        }
    }
}

impl<S: AnyState + ?Sized> From<&Task<S>> for Record {
    fn from(task: &Task<S>) -> Record {
        let started = task.started();
        let finished = task.finished();
        Record {
            id: task.id,
            spec: Submission {
                spec: task.spec.clone(),
                env: task.env().cloned(),
                env_names: task.env_names().to_vec(),
            },
            state: task.state(),
            submitted_ms: task.submitted_ms,
            started_ms: started.map(|time| time.ms),
            finished_ms: finished.map(|time| time.ms),
            added_at: task.added_at.clone(),
            started_at: started.and_then(|time| time.text.clone()),
            finished_at: finished.and_then(|time| time.text.clone()),
            exit_code: task.exit_code(),
            note: task.note().map(str::to_string),
            first: task.first(),
            own_estimates: task.own_estimates,
            script_estimates: task.script_estimates.clone(),
            program_estimates: task.program_estimates.clone(),
        }
    }
}

impl<T: AnyState + ?Sized> Serialize for Task<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Record::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Task {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Task, D::Error> {
        Record::deserialize(deserializer).map(Task::from)
    }
}

/// Changes that no transition makes, for tests that need a task as some past
/// left it.
#[cfg(test)]
impl Task {
    /// Puts the task in `state` and adds what that state needs. A time or exit
    /// code that the task has and may keep is kept.
    pub(crate) fn force_state(&mut self, state: State) {
        let (env, env_names) = (self.env().cloned(), self.env_names().to_vec());
        let (started, code) = (self.started().cloned(), self.exit_code());
        let started = match state {
            State::Queued => None,
            // One that was cancelled while it waited never started.
            State::Cancelled => started,
            _ => started.or_else(|| Some(Time::at(self.submitted_ms))),
        };
        if !state.is_finished() {
            self.state = match started {
                Some(started) => Stage::Running(Running { env, started }),
                None => Stage::Queued(Queued {
                    env,
                    first: self.first(),
                    note: self.note().map(str::to_string),
                }),
            };
            return;
        }
        let last = (started.as_ref()).map_or(self.submitted_ms, |time| time.ms);
        let outcome = match state {
            State::Succeeded => Outcome::Succeeded,
            State::Failed => Outcome::Failed(code.filter(|&code| code != 0).or(Some(1))),
            State::Cancelled => Outcome::Cancelled(code),
            _ => Outcome::Interrupted,
        };
        self.state = Stage::Finished(Finished {
            env_names: env.map_or(env_names, |env| env.into_keys().collect()),
            started,
            finished: self.finished().cloned().unwrap_or_else(|| Time::at(last)),
            outcome,
            note: self.note().map(str::to_string),
        });
    }

    pub(crate) fn force_started(&mut self, ms: Option<u64>) {
        match (&mut self.state, ms) {
            (Stage::Running(running), Some(ms)) => running.started = Time::at(ms),
            (Stage::Finished(finished), ms) => finished.started = ms.map(Time::at),
            (Stage::Queued(_), None) => {}
            (_, ms) => panic!("{:?} cannot have started at {ms:?}", self.state()),
        }
    }

    pub(crate) fn force_finished(&mut self, ms: u64) {
        match &mut self.state {
            Stage::Finished(finished) => finished.finished = Time::at(ms),
            _ => panic!("{:?} has not finished", self.state()),
        }
    }

    pub(crate) fn force_exit_code(&mut self, code: Option<i32>) {
        let Stage::Finished(finished) = &mut self.state else {
            assert_eq!(code, None, "{:?} has no exit code", self.state());
            return;
        };
        finished.outcome = match finished.outcome {
            Outcome::Failed(_) => Outcome::Failed(code),
            Outcome::Cancelled(_) => Outcome::Cancelled(code),
            other => {
                assert_eq!(code, other.exit_code());
                other
            }
        };
    }

    pub(crate) fn force_note(&mut self, text: Option<String>) {
        match &mut self.state {
            Stage::Queued(queued) => queued.note = text,
            Stage::Finished(finished) => finished.note = text,
            Stage::Running(_) => assert_eq!(text, None, "a running task has no note"),
        }
    }

    pub(crate) fn force_env(&mut self, values: Option<Env>) {
        match &mut self.state {
            Stage::Queued(queued) => queued.env = values,
            Stage::Running(running) => running.env = values,
            Stage::Finished(_) => panic!("a finished task has no values"),
        }
    }

    /// Gives the task these variables, without values where its state has none.
    pub(crate) fn force_env_names(&mut self, names: Vec<String>) {
        match &mut self.state {
            Stage::Finished(finished) => finished.env_names = names,
            _ => self.force_env(Some(
                names.into_iter().map(|n| (n, String::new())).collect(),
            )),
        }
    }

    pub(crate) fn force_texts(&mut self, added: &str, started: &str, finished: &str) {
        self.added_at = Some(added.into());
        if let Stage::Finished(state) = &mut self.state {
            state.finished.text = Some(finished.into());
            if let Some(time) = &mut state.started {
                time.text = Some(started.into());
            }
        }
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
        let task = Task::new(1, Spec::default());
        assert_eq!(task.added_at, Some(date_text(task.submitted_ms)));
        let task = task.start(1_000_000);
        assert_eq!(task.state.started.text, Some(date_text(1_000_000)));
        let task: Task = task.end(2_000_000, Outcome::Succeeded, None).into();
        assert_eq!(task.started_text(), Some(date_text(1_000_000)));
        assert_eq!(task.finished_text(), Some(date_text(2_000_000)));
        assert_eq!(task.finished_ms(), Some(2_000_000));
        assert_eq!(task.run_secs(u64::MAX), Some(1000));
    }

    /// What was saved is what is shown, and a task saved without it gets the
    /// same text from its milliseconds.
    #[test]
    fn the_saved_text_is_shown_or_else_made() {
        let mut saved = serde_json::json!({
            "id": 1, "spec": {"command": [], "cwd": "", "key": ""},
            "state": "succeeded", "submitted_ms": 1000,
            "started_ms": 5000, "finished_ms": 9000,
            "added_at": "then", "started_at": "later", "finished_at": "last",
        });
        let task: Task = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(task.added_text(), "then");
        assert_eq!(task.started_text().as_deref(), Some("later"));
        assert_eq!(task.finished_text().as_deref(), Some("last"));
        for text in ["added_at", "started_at", "finished_at"] {
            saved.as_object_mut().unwrap().remove(text);
        }
        let task: Task = serde_json::from_value(saved).unwrap();
        assert_eq!(task.added_text(), date_text(1000));
        assert_eq!(task.started_text(), Some(date_text(5000)));
        assert_eq!(task.finished_text(), Some(date_text(9000)));
    }

    /// A file written by an older rtq, or by hand, may hold more or less than
    /// its state.
    #[test]
    fn a_record_is_read_as_what_its_state_holds() {
        let read = |state: &str| -> Task {
            serde_json::from_value(serde_json::json!({
                "id": 1, "submitted_ms": 1000, "state": state,
                "spec": {"command": [], "cwd": "", "key": "", "env": {"A": "secret"}},
                "exit_code": 7, "first": true, "note": "why",
            }))
            .unwrap()
        };
        let queued = read("queued");
        assert_eq!((queued.first(), queued.exit_code()), (true, None));
        assert!(queued.env().is_some());
        let running = read("running");
        assert_eq!((running.first(), running.note()), (false, None));
        assert_eq!(running.started_ms(), Some(1000));
        let failed = read("failed");
        assert_eq!((failed.first(), failed.exit_code()), (false, Some(7)));
        assert_eq!(failed.env(), None);
        assert_eq!(failed.env_names(), ["A"]);
        assert_eq!(failed.finished_ms(), Some(1000));
        assert_eq!(read("interrupted").exit_code(), None);
        assert_eq!(read("succeeded").exit_code(), Some(0));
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
        let mut spec = Submission::default();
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
        let submission = Submission {
            spec: Spec {
                set_env: pairs(&[("GIVEN", "a"), ("HUSH", HIDDEN)]),
                ..Spec::default()
            },
            env: Some(pairs(&[
                ("GIVEN", "a"),
                ("HOME", "b"),
                ("HUSH", "c"),
                ("NPM_TOKEN", "d"),
            ])),
            env_names: Vec::new(),
        };
        let shown = |task: &Task| {
            task.environment()
                .into_iter()
                .map(|(n, v)| format!("{n}={}", v.unwrap_or("?".into())))
                .collect::<Vec<_>>()
        };
        let task = Task::new(1, submission);
        assert_eq!(
            shown(&task.clone().into()),
            ["GIVEN=a", "HOME=b", "HUSH=****", "NPM_TOKEN=****"]
        );
        let task: Task = task.cancel(2, None).into();
        assert_eq!(task.env(), None);
        assert_eq!(
            shown(&task),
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

    use super::{
        Asked, Env, Outcome, Spec, Staged, State, Submission, Task, format_secs, parse_duration,
    };

    /// One step that may be asked of a task, whatever its state.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Start,
        Cancel,
        End(Outcome),
        Requeue,
    }

    fn step() -> impl Strategy<Value = Step> {
        let code = proptest::option::of(1..4i32);
        prop_oneof![
            Just(Step::Start),
            Just(Step::Cancel),
            Just(Step::Requeue),
            Just(Step::End(Outcome::Succeeded)),
            Just(Step::End(Outcome::Interrupted)),
            code.clone().prop_map(|c| Step::End(Outcome::Failed(c))),
            code.prop_map(|c| Step::End(Outcome::Cancelled(c))),
        ]
    }

    /// Takes the step if the state has it.
    fn take(task: Task, step: Step, now: u64) -> Task {
        match (task.stage(), step) {
            (Staged::Queued(task), Step::Start) => task.start(now).into(),
            (Staged::Queued(task), Step::Cancel) => task.cancel(now, Some("why".into())).into(),
            (Staged::Running(task), Step::End(outcome)) => task.end(now, outcome, None).into(),
            (Staged::Running(task), Step::Requeue) => task.requeue("again".into()).into(),
            (Staged::Queued(task), _) => task.into(),
            (Staged::Running(task), _) => task.into(),
            (Staged::Finished(task), _) => task.into(),
        }
    }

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
        /// However a task got to its state, it is saved and read back as it
        /// was, and once it has finished no value of its environment is saved.
        #[test]
        fn a_task_is_saved_as_its_state_and_never_with_a_finished_secret(
            steps in proptest::collection::vec(step(), 0..8),
            names in proptest::collection::btree_set("[A-Z]{1,4}", 0..4),
        ) {
            let env: Env = names.iter().map(|n| (n.clone(), format!("secret-{n}"))).collect();
            let submission = Submission {
                env: Some(env.clone()),
                ..Submission::from(Spec::default())
            };
            let mut task: Task = Task::new(1, submission).into();
            for (now, step) in (1..).zip(steps) {
                let before = task.state();
                task = take(task, step, now);
                prop_assert!(!before.is_finished() || task.state() == before);
                let saved = serde_json::to_string(&task).unwrap();
                let read: Task = serde_json::from_str(&saved).unwrap();
                prop_assert_eq!(serde_json::to_string(&read).unwrap(), saved.clone());

                let finished = task.state().is_finished();
                prop_assert_eq!(finished, task.finished_ms().is_some());
                prop_assert_eq!(finished, task.env().is_none());
                prop_assert!(!finished || !saved.contains("secret-"));
                let kept: Vec<&String> = match task.env() {
                    Some(env) => env.keys().collect(),
                    None => task.env_names().iter().collect(),
                };
                prop_assert_eq!(kept, names.iter().collect::<Vec<_>>());
                prop_assert!(task.state() != State::Queued || task.started_ms().is_none());
                prop_assert!(task.state() != State::Running || task.started_ms().is_some());
                prop_assert!(finished || task.exit_code().is_none());
                prop_assert!(!task.first() || task.state() == State::Queued);
            }
        }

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
