//! The background process. It owns the queue and runs one task at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::process::ExitStatus;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::chain;
use crate::client;
use crate::compare::{self, Comparison};
use crate::deny::Refusal;
use crate::estimate;
use crate::events::{Event, Events, Kind, Next, Subscription};
use crate::formats;
use crate::found;
use crate::graph::{self, Graph};
use crate::ipc::{self, Request, Response};
use crate::journal::{self, Chunk, Cursor, Journal, Level};
use crate::launch;
use crate::lookup::FileCopy;
use crate::model::{OwnEstimates, Spec, State, Stopping, Task, now_ms};
use crate::processes::{Ask, Tracker, Tree, View};
use crate::repeat;
use crate::sched::{self, Snapshot};
use crate::script::{self, Script};
use crate::search::{self, Query};
use crate::store::{self, Config, DaemonInfo, History, Store, write_replace};
use crate::update;
use crate::usage::{self, Usage};
use crate::variables::{self, Variable};
use rtq_sys::{Change, ProcessTree};

/// A finished task is not deleted sooner than this after it ended.
const KEEP_AT_LEAST_MS: u64 = 10_000;
/// How long to wait between looks at all the processes of a task. It starts
/// short, for tasks that are soon over, and doubles up to the longest, which
/// costs a running benchmark next to nothing.
const FIRST_LOOK: Duration = Duration::from_millis(100);
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often an event listener hears that rtq is still there, which also finds
/// the listeners that are gone.
const STILL_HERE: Duration = Duration::from_secs(10);
/// How long stopping waits for the last events to reach their listeners.
const LAST_EVENTS: Duration = Duration::from_millis(500);
/// How long a new program waits for its first start to be confirmed. An update
/// does that at once, so past this the update is gone.
const UNCONFIRMED_FOR: Duration = Duration::from_secs(120);
/// How long a new rtq waits for the one it takes over from to be gone.
const TAKE_OVER_WAIT: Duration = Duration::from_secs(15);

struct Running {
    tree: Arc<ProcessTree>,
    cancelled: bool,
    /// Its process has ended by itself, and only the record of it is left to
    /// make.
    ended: bool,
    processes: Arc<Mutex<Tracker>>,
    usage: Arc<Mutex<Usage>>,
}

/// Looks once at the processes of a task.
fn look(tree: &ProcessTree, processes: &Mutex<Tracker>) {
    let mut tracker = processes.lock().unwrap_or_else(|e| e.into_inner());
    let found = tree.processes(&tracker.known());
    tracker.update(now_ms(), found, rtq_sys::command_line);
}

/// When to look at the processes of a task: apart from `watch`, so that the
/// times can be checked without waiting for them.
struct Pace {
    pause: Duration,
    due: Instant,
}

impl Pace {
    fn new(now: Instant) -> Pace {
        Pace {
            pause: FIRST_LOOK,
            due: now,
        }
    }

    /// Whether to look now; if so, also sets the time of the look after.
    fn is_due(&mut self, now: Instant) -> bool {
        if now < self.due {
            return false;
        }
        self.due = now + self.pause;
        self.pause = (self.pause * 2).min(LOOK_EVERY);
        true
    }

    fn wait(&self, now: Instant) -> Duration {
        self.due.saturating_duration_since(now)
    }
}

/// Records the processes of a task until the tree is woken: each as it is
/// reported to start, and by a look now and then, which also catches what was
/// not reported.
fn watch(tree: &ProcessTree, processes: &Mutex<Tracker>) {
    let tracker = || processes.lock().unwrap_or_else(|e| e.into_inner());
    let mut pace = Pace::new(Instant::now());
    loop {
        if pace.is_due(Instant::now()) {
            look(tree, processes);
        }
        match tree.next_change(pace.wait(Instant::now())) {
            Some(Change::Started(pid)) => match tree.process(pid) {
                Some(process) => tracker().add(process, rtq_sys::command_line),
                None => tracker().missed(),
            },
            Some(Change::Ended(pid)) => tracker().ended(now_ms(), pid),
            Some(Change::Woken) => break,
            None => {}
        }
    }
}

struct Core {
    tasks: BTreeMap<u64, Task>,
    history: History,
    /// Run times of scripts and programs, in milliseconds.
    parts: History,
    /// The disk use of finished tasks, filled in when there is a limit.
    sizes: BTreeMap<u64, u64>,
    /// What a search read of finished tasks, which no longer changes. Empty
    /// until something is searched for.
    kept: BTreeMap<u64, Arc<search::Kept>>,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    /// Cancelled while their process was being started, so there was nothing
    /// to end yet.
    cancel_early: BTreeSet<u64>,
    /// Marked as running, with its process not yet started.
    starting: Option<u64>,
    /// Set once rtq was asked to stop: no other task starts.
    stopping: Option<Stopping>,
    /// How many requests to stop are not answered yet. rtq stays until then.
    unanswered: u32,
    /// Past taking back.
    ending: bool,
    /// Started by an update that has not said yet that this program works: no
    /// task starts, and no file of the queue is changed.
    unconfirmed: bool,
    /// The tasks that were changed while unconfirmed, to be saved after: the
    /// old program may not read what this one writes.
    unsaved: Vec<u64>,
    seen: Seen,
}

/// What listeners have been told about things that change without any code
/// running at that moment: a task gets late, or a settings file is edited.
#[derive(Default)]
struct Seen {
    late: BTreeSet<u64>,
    waiting: Vec<u64>,
    /// The settings as one text, to compare.
    settings: String,
    /// The settings one by one, to say which changed.
    values: Vec<(&'static str, String)>,
    /// Why the settings could not be read.
    settings_error: Option<String>,
    /// What tidying failed at, which would otherwise be said every time.
    tidy_failed: BTreeSet<String>,
}

impl Core {
    /// Whether no task is to start, however many wait.
    fn holds(&self) -> bool {
        self.stopping.is_some() || self.unconfirmed
    }

    fn waiting(&self, config: &Config) -> Vec<u64> {
        let queued = self
            .tasks
            .values()
            .filter(|t| t.state == State::Queued)
            .collect();
        sched::order(queued, &self.history, config, now_ms())
            .iter()
            .map(|t| t.id)
            .collect()
    }

    fn is_empty(&self) -> bool {
        self.tasks.values().all(|t| t.state.is_finished())
    }

    /// How rtq is to end, once nothing keeps it.
    fn ends_now(&self) -> Option<Stopping> {
        let idle = self.running.is_empty() && self.starting.is_none();
        self.stopping.filter(|_| idle && self.unanswered == 0)
    }
}

/// What a new task brings that is kept in a file of its own.
pub(crate) struct Kept {
    env_file: Option<FileCopy>,
    refusal: Option<Refusal>,
    estimator_script: Option<Script>,
}

impl Kept {
    pub(crate) fn take(spec: &mut Spec) -> Kept {
        Kept {
            env_file: spec.env_file.take(),
            refusal: spec.refusal.take(),
            estimator_script: spec.estimator_script.take(),
        }
    }

    /// Saves what there is. A task is added even if this fails, so that is
    /// only warned of.
    pub(crate) fn save(self, store: &Store, id: u64, warn: impl Fn(String)) {
        if let Some(file) = self.env_file
            && let Err(e) = store.save_env_file(id, &file)
        {
            warn(format!("cannot keep the env file of task {id}: {e:#}"));
        }
        if let Some(script) = self.estimator_script
            && let Err(e) = store.save_estimator_script(id, &script)
        {
            warn(format!(
                "cannot keep the estimator script of task {id}: {e:#}"
            ));
        }
        if let Some(refusal) = self.refusal
            && let Err(e) = store.save_refusal(id, &refusal)
        {
            warn(format!("cannot keep the refusal file of task {id}: {e:#}"));
        }
    }
}

/// The task that is added under `id`, with what rtq expects of it. `script` is
/// what it runs, as read now.
pub(crate) fn new_task(
    id: u64,
    spec: Spec,
    script: Option<Script>,
    history: &History,
    parts: &History,
) -> Task {
    let mut task = Task::new(id, spec);
    if let Some(script) = script {
        task.script_estimates = estimate::scripts(&script, &task.spec, parts);
        task.program_estimates = estimate::programs(&script, &task.spec, parts);
    }
    // The first is the task's own script. Nothing at all is no estimate.
    let sum = task.script_estimates.first().filter(|e| e.ms > 0);
    let secs = |complete: bool| {
        sum.filter(|e| e.complete == complete)
            .map(|e| e.ms.div_ceil(1000))
    };
    // What rtq knows is of one run. What the submitter or the estimator says is
    // of the whole task.
    let runs = u64::from(task.spec.runs());
    let all = |one: Option<u64>| one.map(|secs| secs.saturating_mul(runs));
    task.own_estimates = Some(OwnEstimates {
        estimator_secs: task.spec.estimator_secs.take(),
        history_secs: all(history.estimate(&task.spec.key)),
        scripts_secs: all(secs(true)),
        scripts_at_least_secs: all(secs(false)),
    });
    task
}

/// Keeps rtq from ending until whoever asked it to stop has the answer.
#[must_use = "rtq may end as soon as this is dropped"]
pub struct Answering<'a>(&'a Daemon);

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.0.core().unanswered -= 1;
        self.0.changed.notify_all();
    }
}

fn settings_text(config: &Config) -> String {
    toml::to_string(config).unwrap_or_default()
}

fn setting_values(config: &Config) -> Vec<(&'static str, String)> {
    let settings = config.settings().into_iter();
    settings.map(|s| (s.key, s.value)).collect()
}

/// What an event says in the log; `None` for those that say nothing rtq did.
fn described(event: &Event) -> Option<String> {
    let id = event.id.unwrap_or_default();
    Some(match event.event {
        Kind::Added => format!("task {id} added"),
        Kind::Started => format!("task {id} started"),
        Kind::Finished => {
            let how = event.state.map_or("", State::label);
            format!("task {id} finished: {how}")
        }
        Kind::Cancelled => format!("task {id} cancelled"),
        Kind::Interrupted => format!("task {id} interrupted: rtq ended while it ran"),
        Kind::Late => format!("task {id} is late"),
        _ => return None,
    })
}

/// How a task is tied to others by `resubmit`.
#[derive(Debug, Default, Serialize)]
pub struct Resubmits {
    /// The task it was resubmitted from.
    pub of: Option<u64>,
    /// Whether that one is still kept, and so can be opened.
    pub of_kept: bool,
    /// The kept tasks that were resubmitted from it, oldest first.
    pub later: Vec<u64>,
}

pub struct Daemon {
    pub store: Store,
    /// The settings that are only read at start, as they were then.
    in_use: BTreeMap<String, String>,
    /// The settings as last read, for while the file cannot be.
    last_config: Mutex<Config>,
    core: Mutex<Core>,
    changed: Condvar,
    events: Events,
    journal: Journal,
}

impl Daemon {
    fn core(&self) -> MutexGuard<'_, Core> {
        // A panic elsewhere must not take the whole queue down with it.
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds a line to rtq's own log. Command lines, variables and task output
    /// must not be in `message`.
    pub fn log(&self, level: Level, message: &str) {
        let limits = self
            .last_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .log_limits();
        write_log(&self.journal, level, message, limits);
    }

    fn info(&self, message: &str) {
        self.log(Level::Info, message);
    }

    fn warn(&self, message: &str) {
        self.log(Level::Warning, message);
    }

    /// Where rtq's own log is.
    pub fn log_dir(&self) -> &std::path::Path {
        self.journal.dir()
    }

    /// Lines of rtq's own log; see `Journal::read`.
    pub fn read_log(&self, from: Option<Cursor>, most: u64) -> std::io::Result<Chunk> {
        self.journal.read(from, most)
    }

    /// Older lines of it; see `Journal::read_before`.
    pub fn read_log_before(&self, before: Cursor, most: u64) -> std::io::Result<Chunk> {
        self.journal.read_before(before, most)
    }

    /// Sends an event, and notes in the log what it says rtq did.
    fn tell(&self, event: Event) {
        if let Some(said) = described(&event) {
            self.info(&said);
        }
        self.events.send(event);
    }

    fn save(&self, task: &Task) {
        if let Err(e) = self.store.save_task(task) {
            self.warn(&format!("cannot save task {}: {e:#}", task.id));
        }
    }

    /// The settings, and why the file cannot be read now. Then they are the
    /// last ones that could be: the defaults would change the queue.
    pub fn settings(&self) -> (Config, Option<String>) {
        let mut last = self.last_config.lock().unwrap_or_else(|e| e.into_inner());
        match self.store.config() {
            Ok(config) => {
                last.clone_from(&config);
                (config, None)
            }
            Err(e) => (last.clone(), Some(format!("{e:#}"))),
        }
    }

    /// The settings of `config` that wait for a restart.
    pub fn restart_pending(&self, config: &Config) -> Vec<&'static str> {
        config.restart_pending(&self.in_use)
    }

    /// What to say of a task that is not in the queue.
    pub fn no_task(&self, id: u64) -> String {
        self.store.no_task(id)
    }

    /// What happens to the queue from now on. See `Events::subscribe` for
    /// `since_ms`.
    pub fn subscribe(&self, since_ms: Option<u64>) -> Subscription {
        self.events.subscribe(since_ms)
    }

    /// Sends the events for what no code runs at: called now and then, and
    /// after a change of the settings so that it is told at once.
    pub fn notice(&self) {
        let (config, error) = self.settings();
        let mut core = self.core();
        if error != core.seen.settings_error {
            match &error {
                Some(e) => self.warn(&format!("cannot read the settings: {e}")),
                None => self.info("the settings can be read again"),
            }
            core.seen.settings_error.clone_from(&error);
        }
        let values = setting_values(&config);
        for (key, value) in &values {
            let old = core.seen.values.iter().find(|(k, _)| k == key);
            if let Some((_, old)) = old
                && old != value
            {
                self.info(&format!("setting {key} changed from '{old}' to '{value}'"));
            }
        }
        core.seen.values = values;
        // With the error, so that listeners hear when it comes and goes.
        let settings = error.unwrap_or_default() + &settings_text(&config);
        if settings != core.seen.settings {
            core.seen.settings = settings;
            self.events.send(Event::new(Kind::SettingsChanged));
        }
        let now = now_ms();
        let late: Vec<u64> = core
            .running
            .keys()
            .filter(|id| !core.seen.late.contains(id))
            .filter_map(|id| core.tasks.get(id))
            .filter(|t| {
                let expected = sched::expected(t, &core.history).0;
                t.run_secs(now)
                    .zip(expected)
                    .is_some_and(|(run, x)| run > x)
            })
            .map(|t| t.id)
            .collect();
        for id in late {
            core.seen.late.insert(id);
            self.tell(Event::task(Kind::Late, id, State::Running));
        }
        let waiting = core.waiting(&config);
        if sched::reordered(&core.seen.waiting, &waiting) {
            self.events.send(Event::new(Kind::Reordered));
        }
        core.seen.waiting = waiting;
    }

    /// Deletes what is over the limits in the settings.
    fn tidy(&self) {
        if self.core().unconfirmed {
            return;
        }
        // With settings that cannot be read, nothing is deleted.
        let Ok(config) = self.store.config() else {
            return;
        };
        self.journal.prune(config.rtq_log_keep);
        let mut core = self.core();
        let core = &mut *core;
        let mut failed = BTreeSet::new();
        if let Some(limit) = store::limit_bytes(config.keep_logs_gb) {
            let now = now_ms();
            // A finished task stops growing, so it is measured only once.
            let settled = |t: &Task| {
                t.state.is_finished()
                    && now.saturating_sub(t.finished_ms.unwrap_or(0)) >= KEEP_AT_LEAST_MS
            };
            for task in core.tasks.values().filter(|t| settled(t)) {
                core.sizes
                    .entry(task.id)
                    .or_insert_with(|| self.store.task_bytes(task.id));
            }
            let kept = sched::waited_for(&core.tasks);
            let sized = core
                .tasks
                .values()
                .filter(|t| t.state.is_finished() && !kept.contains(&t.id))
                .map(|t| {
                    let bytes = core.sizes.get(&t.id).copied();
                    (t, bytes.unwrap_or_else(|| self.store.task_bytes(t.id)))
                });
            for id in sched::over_limit(sized, Some(limit)) {
                // Whoever waits for a task must get to see how it ended.
                if !core.tasks.get(&id).is_some_and(settled) {
                    continue;
                }
                match self.store.remove_task(id) {
                    Ok(()) => {
                        core.tasks.remove(&id);
                        core.sizes.remove(&id);
                        core.kept.remove(&id);
                        self.info(&format!("task {id} deleted to stay within keep_logs_gb"));
                        self.events.send(Event {
                            id: Some(id),
                            ..Event::new(Kind::Deleted)
                        });
                    }
                    Err(e) => {
                        failed.insert(format!("{e:#}"));
                    }
                }
            }
        }
        let keep = usize::try_from(config.keep_history).unwrap_or(usize::MAX);
        if keep > 0 && (core.history.len() > keep || core.parts.kinds() > keep) {
            match self.store.trim_history(keep) {
                Ok(()) => {
                    core.history = self.store.history();
                    core.parts = self.store.parts();
                    self.info("run times deleted to stay within keep_history");
                }
                Err(e) => {
                    failed.insert(format!("cannot trim the history: {e:#}"));
                }
            }
        }
        for message in failed.difference(&core.seen.tidy_failed) {
            self.warn(message);
        }
        core.seen.tidy_failed = failed;
    }

    pub fn snapshot(&self, ids: &[u64], finished: usize) -> Snapshot {
        let (config, _) = self.settings();
        let core = self.core();
        let log_of = |id| self.store.log_path(id).display().to_string();
        let now = now_ms();
        let mut snapshot = sched::snapshot(
            core.tasks.values(),
            &core.history,
            &config,
            log_of,
            now,
            finished,
            ids,
        );
        snapshot.daemon_running = true;
        snapshot.stopping = core.stopping;
        snapshot
    }

    /// The tasks that match `query`, the closest first: at most `limit` of
    /// them, and how many there are in all.
    pub fn search(&self, query: &Query, limit: usize) -> (Vec<sched::View>, usize) {
        let (ids, total) = self.matching_ids(query, limit);
        let snapshot = self.snapshot(&ids, 0);
        let found = ids.iter().filter_map(|&id| snapshot.find(id).cloned());
        (found.collect(), total)
    }

    fn matching_ids(&self, query: &Query, limit: usize) -> (Vec<u64>, usize) {
        let unread: Vec<(u64, bool)> = {
            let core = self.core();
            let unread = core
                .tasks
                .values()
                .filter(|t| !core.kept.contains_key(&t.id));
            unread.map(|t| (t.id, t.state.is_finished())).collect()
        };
        // Read while the queue is not held.
        let read: Vec<(u64, bool, Arc<search::Kept>)> = unread
            .into_iter()
            .map(|(id, finished)| {
                let kept = search::Kept::new(self.store.kept_texts(id));
                (id, finished, Arc::new(kept))
            })
            .collect();
        // Hold the queue only long enough to take a copy. A slow match must
        // not make another command wait to add a task.
        let (tasks, kept, unfinished) = {
            let mut core = self.core();
            let mut unfinished = BTreeMap::new();
            for (id, finished, kept) in read {
                if !finished {
                    unfinished.insert(id, kept);
                } else if core.tasks.contains_key(&id) {
                    core.kept.insert(id, kept);
                }
            }
            let tasks = core.tasks.values().cloned().collect::<Vec<_>>();
            (tasks, core.kept.clone(), unfinished)
        };
        let mut ids = search::matching(query, &tasks, |id| {
            kept.get(&id)
                .or_else(|| unfinished.get(&id))
                .map(Arc::as_ref)
        });
        let total = ids.len();
        ids.truncate(limit);
        (ids, total)
    }

    /// The variables of one task, apart from the snapshot: they are too many to
    /// send with every list.
    pub fn environment(&self, id: u64) -> Option<Vec<(String, Option<String>)>> {
        Some(self.core().tasks.get(&id)?.spec.environment())
    }

    /// Apart from the view of the task: these change after it has ended.
    pub fn resubmits(&self, id: u64) -> Resubmits {
        let core = self.core();
        let of = core.tasks.get(&id).and_then(|t| t.spec.resubmit_of);
        Resubmits {
            of,
            of_kept: of.is_some_and(|of| core.tasks.contains_key(&of)),
            later: core
                .tasks
                .values()
                .filter(|t| t.spec.resubmit_of == Some(id))
                .map(|t| t.id)
                .collect(),
        }
    }

    /// What differs between a task and the one it was resubmitted from. `None`
    /// when it was not resubmitted, or one of the two is no longer kept.
    pub fn compare(&self, id: u64) -> Option<Comparison> {
        // Cloned, so that the queue is not held while files are read.
        let (old, new, same_after) = {
            let core = self.core();
            let new = core.tasks.get(&id)?;
            let old = core.tasks.get(&new.spec.resubmit_of?)?;
            let same_after = new
                .spec
                .after
                .and_then(|after| core.tasks.get(&after))
                .is_some_and(|after| after.spec.resubmit_of == old.spec.after);
            (old.clone(), new.clone(), same_after)
        };
        let now = now_ms();
        let compared = |task| {
            let view = sched::view(task, &History::default(), String::new(), now);
            compare::Compared {
                task,
                waited_secs: view.waited_secs,
                run_secs: view.run_secs,
                script: self.script(task.id),
            }
        };
        Some(compare::compare(
            &compared(&old),
            &compared(&new),
            same_after,
        ))
    }

    /// The variables that `rtq` and the scripts of a task change or use.
    pub fn variables(&self, id: u64) -> Vec<Variable> {
        let Some(spec) = self.core().tasks.get(&id).map(|task| task.spec.clone()) else {
            return Vec::new();
        };
        variables::variables(&spec, self.env_file(id).as_ref(), self.script(id).as_ref())
    }

    /// The env file of a task, if it was given one.
    pub fn env_file(&self, id: u64) -> Option<FileCopy> {
        self.store.load_env_file(id)
    }

    fn submit(&self, mut spec: Spec) -> Result<u64> {
        let kept = Kept::take(&mut spec);
        // Read before the queue is locked, as it may be slow.
        let script = script::read(&spec, false);
        let mut core = self.core();
        // Saved now, it would not be run by this process, and whoever sent it
        // would not hear of it.
        if core.ending {
            bail!(ipc::ENDING);
        }
        if let Some(after) = spec.after
            && !core.tasks.contains_key(&after)
        {
            bail!("{} to wait for", self.store.no_task(after));
        }
        let task = new_task(core.next_id, spec, script, &core.history, &core.parts);
        self.store.save_task(&task)?;
        // Only for reading later, so a task is not turned away over it.
        kept.save(&self.store, task.id, |warning| self.warn(&warning));
        core.next_id += 1;
        let id = task.id;
        core.tasks.insert(id, task);
        self.tell(Event::task(Kind::Added, id, State::Queued));
        // What it waits for may have failed before it was added.
        self.end_blocked(&mut core);
        self.changed.notify_all();
        Ok(id)
    }

    /// Keeps rtq from ending until the value is dropped.
    fn hold(&self) -> Answering<'_> {
        self.core().unanswered += 1;
        Answering(self)
    }

    fn cancel(&self, id: u64) -> Result<String> {
        let mut core = self.core();
        // A change now would be written by a program that may be taken back.
        while core.unconfirmed {
            if core.stopping.is_some() {
                bail!("the update did not confirm this new rtq; try again");
            }
            core = self.changed.wait(core).unwrap_or_else(|e| e.into_inner());
        }
        let core = &mut *core;
        let task = core
            .tasks
            .get_mut(&id)
            .with_context(|| self.store.no_task(id))?;
        match task.state {
            State::Queued => {
                finish(task, State::Cancelled, None);
                self.save(task);
                self.tell(Event::task(Kind::Cancelled, id, State::Cancelled));
                let ended = self.end_blocked(core);
                if core.is_empty() {
                    self.events.send(Event::new(Kind::QueueEmpty));
                }
                self.changed.notify_all();
                Ok(removed(id, &ended))
            }
            State::Running => {
                if let Some(running) = core.running.get_mut(&id) {
                    running.cancelled = true;
                    running.tree.kill();
                } else {
                    core.cancel_early.insert(id);
                }
                self.info(&format!("task {id} asked to stop"));
                Ok(format!("task {id} is being stopped"))
            }
            state => Ok(format!("task {id} had already {}", state.label())),
        }
    }

    /// Ends the waiting tasks that can no longer start, and returns them.
    fn end_blocked(&self, core: &mut Core) -> Vec<u64> {
        let ended = end_blocked(&mut core.tasks);
        for &id in &ended {
            self.save(&core.tasks[&id]);
            self.tell(Event::task(Kind::Cancelled, id, State::Cancelled));
        }
        ended
    }

    /// The refusal file a task was checked against, if there was one.
    pub fn refusal(&self, id: u64) -> Option<Refusal> {
        self.store.load_refusal(id)
    }

    /// The script a task runs, if its command names one.
    pub fn script(&self, id: u64) -> Option<Script> {
        // Cloned, so that the queue is not held while files are read.
        let task = self.core().tasks.get(&id)?.clone();
        script::shown(&task, self.store.load_script(id))
    }

    /// The script of a task as it is shown, with what was found once it had
    /// run.
    pub fn script_run(&self, id: u64) -> Option<Script> {
        let mut script = self.script(id)?;
        found::apply(&mut script, &self.store.load_found(id));
        Some(script)
    }

    /// The script that the line of a task's estimator named when it was asked.
    pub fn estimator_script(&self, id: u64) -> Option<Script> {
        self.store.load_estimator_script(id)
    }

    /// The processes a task has started. `None` if none were recorded, as for
    /// a task that has not started.
    pub fn processes(&self, id: u64) -> Option<Tree> {
        let running = self.core().running.get(&id).map(|r| r.processes.clone());
        match running {
            Some(tracker) => Some(
                tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .tree
                    .clone(),
            ),
            None => self.store.load_processes(id),
        }
    }

    /// Parts of the tree of those processes, without a copy of all of it.
    pub fn process_view(&self, id: u64, asked: &[Ask]) -> Option<View> {
        let running = self.core().running.get(&id).map(|r| r.processes.clone());
        match running {
            Some(tracker) => Some(
                tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .tree
                    .view(asked),
            ),
            None => Some(self.store.load_processes(id)?.view(asked)),
        }
    }

    /// What a task used over time. `None` for a task that has not started or
    /// ran before this was recorded.
    pub fn usage(&self, id: u64) -> Option<Usage> {
        let running = self.core().running.get(&id).map(|r| r.usage.clone());
        match running {
            Some(usage) => Some(usage.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            None => self.store.load_usage(id),
        }
    }

    fn keep_usage(&self, id: u64, usage: &Mutex<Usage>) {
        let usage = usage.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = self.store.save_usage(id, &usage) {
            self.warn(&format!("cannot keep the resource use of task {id}: {e:#}"));
        }
    }

    /// The scripts of a task as a graph, with how far it has got.
    pub fn graph(&self, id: u64) -> Option<Graph> {
        let task = self.core().tasks.get(&id)?.clone();
        let processes = self.processes(id);
        let tree = processes.as_ref();
        let warning = chain::warning(&task.spec).map(str::to_string);
        let note = match chain::of_task(&task.spec) {
            Some((chain::Parsed::Steps(steps), dialect)) => {
                let (script, steps) = self.read_chain(&task, &steps, dialect);
                let mut graph = graph::build_chain(&script, &steps, tree, &task, now_ms());
                graph.note = warning;
                return Some(graph);
            }
            Some((chain::Parsed::Unsupported(why), _)) => Some(why.to_string()),
            None => None,
        };
        let mut graph = match self.script_run(id) {
            Some(script) => graph::build(&script, tree, &task, now_ms()),
            None if note.is_some() => Graph::default(),
            None => chain::one_box(&task, tree, now_ms()),
        };
        graph.note = match (note, warning) {
            (Some(note), Some(warning)) => Some(format!("{note} {warning}")),
            (note, warning) => note.or(warning),
        };
        Some(graph)
    }

    /// The scripts of a line of commands joined with `&&`, or of one command:
    /// the line with one command to each of its lines, and what those call.
    /// `None` for a task whose graph is not of such a line.
    pub fn chain_script(&self, id: u64) -> Option<Script> {
        let task = self.core().tasks.get(&id)?.clone();
        match chain::of_task(&task.spec) {
            Some((chain::Parsed::Steps(steps), dialect)) => {
                Some(self.read_chain(&task, &steps, dialect).0)
            }
            Some((chain::Parsed::Unsupported(_), _)) => None,
            None => self
                .script_run(id)
                .is_none()
                .then(|| chain::one(&task.spec)),
        }
    }

    fn read_chain(
        &self,
        task: &Task,
        commands: &[String],
        dialect: script::Dialect,
    ) -> (Script, Vec<chain::Step>) {
        let kept = self.store.load_chain(task.id);
        let live = matches!(task.state, State::Queued | State::Running);
        let (mut script, steps) = chain::read(&task.spec, commands, dialect, kept, live);
        found::apply(&mut script, &self.store.load_found(task.id));
        (script, steps)
    }

    /// Ends the record of a task's processes and writes it to disk.
    fn keep_processes(&self, id: u64, processes: &Mutex<Tracker>, ended_by_rtq: bool) {
        let mut tracker = processes.lock().unwrap_or_else(|e| e.into_inner());
        tracker.finish(now_ms(), ended_by_rtq);
        if let Err(e) = self.store.save_processes(id, &tracker.tree) {
            self.warn(&format!("cannot keep the processes of task {id}: {e:#}"));
        }
    }

    /// Copies the task's script and those it calls, before they can change or
    /// disappear.
    fn keep_script(&self, id: u64, spec: &Spec) {
        if let Some((chain::Parsed::Steps(steps), dialect)) = chain::of_task(spec) {
            let (script, _) = chain::read(spec, &steps, dialect, None, true);
            if let Err(e) = self.store.save_chain(id, &script) {
                self.warn(&format!("cannot keep the scripts of task {id}: {e:#}"));
            }
        }
        let Some(copy) = script::read(spec, false) else {
            return;
        };
        if let Err(e) = self.store.save_script(id, &copy) {
            self.warn(&format!("cannot keep the script of task {id}: {e:#}"));
        }
    }

    /// Keeps the scripts that the processes of a finished task show, while the
    /// files are as they were when it ran. Takes the spec, as the queue may be
    /// held by the caller.
    fn keep_found(&self, id: u64, spec: &Spec, processes: &Mutex<Tracker>) {
        let tree = &processes.lock().unwrap_or_else(|e| e.into_inner()).tree;
        let ctx = script::context(spec);
        let mut found = found::Found::new();
        let copies = [self.store.load_script(id), self.store.load_chain(id)];
        for copy in copies.into_iter().flatten() {
            found.extend(found::find(&copy, tree, &ctx));
        }
        if !found.is_empty()
            && let Err(e) = self.store.save_found(id, &found)
        {
            self.warn(&format!(
                "cannot keep the found scripts of task {id}: {e:#}"
            ));
        }
    }

    /// Keeps how long the scripts and programs of a successful task took.
    fn learn(&self, parts: &mut History, task: &Task) {
        let Some(tree) = self.store.load_processes(task.id) else {
            return;
        };
        // The scripts of a repeated task ran several times in the time of one
        // task, so only its programs are learned from.
        let script = match task.spec.repeat {
            None => self.store.load_script(task.id),
            Some(_) => None,
        };
        let learned = estimate::learned(script.as_ref(), &tree, task);
        if let Err(e) = self.store.record_parts(&learned, now_ms()) {
            self.warn(&format!("cannot write history: {e:#}"));
        }
        for (key, value) in learned {
            parts.add(key, value);
        }
    }

    /// Stops rtq, or restarts it, once the running task has ended: the queue
    /// stays as it is, and no other task starts. `force` kills the running
    /// task and puts it back at the top of the queue, and `clear` removes the
    /// waiting tasks. It happens once the returned value is dropped.
    pub fn stop(&self, then: Stopping, force: bool, clear: bool) -> Answering<'_> {
        // One that restarted would not be let start, so it only stops.
        let then = if update::recorded(&self.store) {
            Stopping::Stop
        } else {
            then
        };
        let mut core = self.core();
        core.unanswered += 1;
        core.stopping = Some(then);
        let core = &mut *core;
        let was_empty = core.is_empty();
        // In this order, so that `clear` also removes what `force` puts back.
        if force {
            self.kill_running(core);
        }
        if clear {
            self.clear(core);
        }
        if !force && (!core.running.is_empty() || core.starting.is_some()) {
            self.info("rtq stops once the running task has ended");
            self.events.send(Event::new(Kind::StopPending));
        }
        if !was_empty && core.is_empty() {
            self.events.send(Event::new(Kind::QueueEmpty));
        }
        Answering(self)
    }

    /// Takes back a stop that waits for the running task. Removed tasks stay
    /// removed.
    fn resume(&self) -> Result<()> {
        let mut core = self.core();
        if core.ending {
            bail!("rtq is already stopping");
        }
        if core.stopping.take().is_some() {
            self.info("the stop was taken back");
            self.events.send(Event::new(Kind::StopWithdrawn));
            self.changed.notify_all();
        }
        Ok(())
    }

    fn clear(&self, core: &mut Core) {
        for task in core.tasks.values_mut() {
            if task.state == State::Queued {
                remove_by_clear(task);
                // Its process, if it was killed, was ended by rtq.
                if let Some(running) = core.running.get_mut(&task.id) {
                    running.cancelled = true;
                }
                self.save(task);
                self.tell(Event::task(Kind::Cancelled, task.id, State::Cancelled));
            }
        }
    }

    /// Kills the running task and puts it back in the queue, unless it was
    /// cancelled or has ended anyway. It is not finished, so its environment
    /// is kept.
    fn kill_running(&self, core: &mut Core) {
        let mut cut_off: Vec<u64> = core
            .running
            .iter()
            .filter(|(_, running)| !running.ended)
            .map(|(&id, running)| {
                running.tree.kill();
                (id, running.cancelled)
            })
            .filter_map(|(id, cancelled)| (!cancelled).then_some(id))
            .collect();
        cut_off.extend(core.starting.filter(|id| !core.cancel_early.contains(id)));
        for id in cut_off {
            if let Some(task) = core.tasks.get_mut(&id)
                && task.state == State::Running
            {
                task.state = State::Queued;
                task.set_started(None);
                task.first = true;
                task.note = Some("killed to stop rtq; runs again first".into());
                self.save(task);
                core.seen.late.remove(&id);
                self.tell(Event::task(Kind::Interrupted, id, State::Queued));
            }
        }
    }

    /// Ends this process. Nothing is running any more.
    fn end(&self, then: Stopping) -> ! {
        let (said, event) = match then {
            Stopping::Stop => ("rtq is stopping", Kind::RtqStopping),
            Stopping::Restart => ("rtq is restarting", Kind::RtqRestarting),
        };
        self.info(said);
        // An update is given up some time after rtq stopped, however long the
        // running task took.
        if update::recorded(&self.store)
            && let Err(e) = update::record(&self.store, now_ms())
        {
            self.warn(&format!("cannot keep the record of the update: {e:#}"));
        }
        self.events.send(Event::new(event));
        let _ = std::fs::remove_file(self.store.daemon_file());
        self.events.close(LAST_EVENTS);
        match then {
            Stopping::Stop => {}
            // It waits for this process to be gone, so only one runs at a time.
            Stopping::Restart => {
                if let Err(e) = client::spawn_daemon(&self.store, &["--take-over"]) {
                    self.log(Level::Error, &format!("cannot restart: {e:#}"));
                }
            }
        }
        std::process::exit(0);
    }

    fn schedule(&self) {
        loop {
            // Wait for work, or for the end.
            let mut core = self.core();
            loop {
                if let Some(then) = core.ends_now() {
                    core.ending = true;
                    drop(core);
                    self.end(then);
                }
                if !core.holds() && core.tasks.values().any(|t| t.state == State::Queued) {
                    break;
                }
                core = self.changed.wait(core).unwrap_or_else(|e| e.into_inner());
            }
            drop(core);

            if let Some((id, spec)) = self.take_next() {
                self.run(id, spec);
            }
        }
    }

    /// Picks the next queued task and marks it running.
    fn take_next(&self) -> Option<(u64, Spec)> {
        let (config, _) = self.settings();
        let mut core = self.core();
        if core.holds() {
            return None;
        }
        let queued = core
            .tasks
            .values()
            .filter(|t| t.state == State::Queued)
            .collect();
        let id = sched::order(queued, &core.history, &config, now_ms())
            .first()?
            .id;
        let task = core.tasks.get_mut(&id)?;
        task.state = State::Running;
        task.set_started(Some(now_ms()));
        task.first = false;
        task.note = None;
        self.save(task);
        self.tell(Event::task(Kind::Started, id, State::Running));
        let spec = task.spec.clone();
        core.starting = Some(id);
        Some((id, spec))
    }

    fn run(&self, id: u64, spec: Spec) {
        self.keep_script(id, &spec);
        let times = spec.runs();
        let mut tally = repeat::Tally::new(times);
        let processes = Arc::new(Mutex::new(Tracker::new(&spec)));
        let usage = Arc::new(Mutex::new(Usage::new()));
        let began = Instant::now();
        // How the last run that started ended.
        let mut status = None;
        for run in 1..=times {
            let out = open_log(&self.store.log_path(id), spec.repeat, run);
            let (mut child, tree) = match out.and_then(|out| start_into(&spec, out)) {
                Ok((child, tree)) => (child, Arc::new(tree)),
                Err(e) => {
                    // Without the reason, which may name the command. The task
                    // or its log has it.
                    self.warn(&format!("task {id} could not start"));
                    let message = format!("could not start: {e:#}");
                    self.add_to_log(id, &message);
                    if run == 1 {
                        self.complete(id, State::Failed, None, Some(message));
                        return;
                    }
                    tally.add(run, false, None);
                    continue;
                }
            };
            let before = {
                let mut core = self.core();
                // A cancel or a forced stop may have arrived while the process
                // started, or since the run before.
                let cancelled = core.cancel_early.remove(&id)
                    || core.running.get(&id).is_some_and(|r| r.cancelled);
                if cancelled || !is_running(&core, id) {
                    tree.kill();
                }
                core.starting = None;
                core.running.insert(
                    id,
                    Running {
                        tree: tree.clone(),
                        cancelled,
                        ended: false,
                        processes: processes.clone(),
                        usage: usage.clone(),
                    },
                )
            };
            // Lets go of the tree of the run before, which no thread watches.
            if let Some(tree) = before.and_then(|r| Arc::into_inner(r.tree)) {
                tree.release();
            }
            // On a thread of its own, so that the end of the task is seen at
            // once.
            let watcher = {
                let (tree, processes) = (tree.clone(), processes.clone());
                std::thread::spawn(move || watch(&tree, &processes))
            };
            let (task_ended, ended) = std::sync::mpsc::channel();
            let sampler = {
                let (tree, usage) = (tree.clone(), usage.clone());
                let since = Instant::now();
                std::thread::spawn(move || usage::measure(&tree, &usage, &ended, began, since))
            };
            let ended_as = child.wait();
            // Between two runs the task has not ended, so a forced stop puts it
            // back in the queue.
            if run == times
                && let Some(running) = self.core().running.get_mut(&id)
            {
                running.ended = true;
            }
            drop(task_ended);
            tree.wake();
            let _ = watcher.join();
            let _ = sampler.join();
            // Once more, for what the task leaves behind.
            look(&tree, &processes);
            let over = {
                let core = self.core();
                core.running.get(&id).is_some_and(|r| r.cancelled) || !is_running(&core, id)
            };
            // A run that rtq ended says nothing about the command.
            if spec.repeat.is_some() && !over {
                let passed = ended_as.as_ref().is_ok_and(ExitStatus::success);
                let code = ended_as.as_ref().ok().and_then(ExitStatus::code);
                tally.add(run, passed, code);
                if !passed {
                    let how = code.map_or(String::new(), |code| format!(" (exit {code})"));
                    self.add_to_log(id, &format!("run {run} of {times} failed{how}"));
                }
            }
            status = Some(ended_as);
            if over {
                break;
            }
        }
        // What was recorded is saved before the task stops being running, so
        // the page never finds neither.
        let (cancelled, state) = {
            let core = self.core();
            let cancelled = core.running.get(&id).is_some_and(|r| r.cancelled);
            (cancelled, core.tasks.get(&id).map(|t| t.state))
        };
        // A task that was put back in the queue has not run, as far as it is
        // concerned.
        let ran = state != Some(State::Queued);
        if ran {
            self.keep_processes(id, &processes, cancelled);
            self.keep_usage(id, &usage);
            self.keep_found(id, &spec, &processes);
        }
        let running = self.core().running.remove(&id);
        let cancelled = running.as_ref().is_some_and(|r| r.cancelled);
        if let Some(tree) = running.and_then(|r| Arc::into_inner(r.tree)) {
            tree.release();
        }
        let note = spec.repeat.map(|_| tally.summary());
        if ran && spec.repeat.is_some() {
            self.add_to_log(id, &tally.log_line());
        }
        match status {
            Some(Ok(status)) => {
                let (state, code) = if cancelled {
                    (State::Cancelled, status.code())
                } else if spec.repeat.is_some() {
                    let state = match tally.all_passed() {
                        true => State::Succeeded,
                        false => State::Failed,
                    };
                    (state, Some(tally.code()))
                } else if status.success() {
                    (State::Succeeded, status.code())
                } else {
                    (State::Failed, status.code())
                };
                self.complete(id, state, code, note);
            }
            Some(Err(e)) => self.complete(id, State::Failed, None, Some(e.to_string())),
            // Every task runs at least once, or has returned above.
            None => {}
        }
    }

    /// Puts a line of rtq's in the log of a task, among what the task prints.
    fn add_to_log(&self, id: u64, text: &str) {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.store.log_path(id));
        if let Ok(mut log) = log {
            let _ = writeln!(log, "rtq: {text}");
        }
    }

    fn complete(&self, id: u64, state: State, code: Option<i32>, note: Option<String>) {
        let mut core = self.core();
        let core = &mut *core;
        // Left behind when the process never started, or had already ended.
        core.cancel_early.remove(&id);
        core.starting = None;
        core.seen.late.remove(&id);
        let Some(task) = core.tasks.get_mut(&id) else {
            return;
        };
        if task.state != State::Running {
            return;
        }
        finish(task, state, code);
        task.note = note;
        if state == State::Succeeded {
            // Of one run, so that the history is the same with and without
            // `--repeat`.
            let secs = task.run_secs(now_ms()).unwrap_or(0);
            let secs = secs.div_ceil(u64::from(task.spec.runs()));
            core.history.add(task.spec.key.clone(), secs);
            if let Err(e) = self.store.record_run(&task.spec.key, secs, now_ms()) {
                self.warn(&format!("cannot write history: {e:#}"));
            }
            self.learn(&mut core.parts, task);
        }
        self.save(task);
        let kind = match state {
            State::Cancelled => Kind::Cancelled,
            _ => Kind::Finished,
        };
        self.tell(Event::task(kind, id, state));
        self.end_blocked(core);
        if core.is_empty() {
            self.events.send(Event::new(Kind::QueueEmpty));
        }
    }
}

fn is_running(core: &Core, id: u64) -> bool {
    core.tasks
        .get(&id)
        .is_some_and(|task| task.state == State::Running)
}

/// Ends a waiting task for `rtq stop --clear`.
pub(crate) fn remove_by_clear(task: &mut Task) {
    finish(task, State::Cancelled, None);
    task.note = Some("removed by `rtq stop --clear`".into());
}

fn finish(task: &mut Task, state: State, code: Option<i32>) {
    task.state = state;
    task.exit_code = code;
    task.set_finished(now_ms());
    task.spec.forget_env();
}

/// Marks the queued tasks that can never start as cancelled, with the reason,
/// and returns them. The caller saves them.
pub(crate) fn end_blocked(tasks: &mut BTreeMap<u64, Task>) -> Vec<u64> {
    let mut ended = Vec::new();
    for (id, why) in sched::never_start(tasks) {
        if let Some(task) = tasks.get_mut(&id) {
            finish(task, State::Cancelled, None);
            task.note = Some(why);
            ended.push(id);
        }
    }
    ended
}

/// What a cancel of a waiting task says, with the tasks it took along.
pub(crate) fn removed(id: u64, ended: &[u64]) -> String {
    let mut message = format!("task {id} removed from the queue");
    if !ended.is_empty() {
        let ids: Vec<String> = ended.iter().map(u64::to_string).collect();
        let (noun, them) = match ids.len() {
            1 => ("task", "it"),
            _ => ("tasks", "them"),
        };
        message += &format!(
            "; {noun} {}, waiting for {them} or for each other, will not run",
            ids.join(", ")
        );
    }
    message
}

/// The log, ready for what one run prints. A repeated task keeps the runs
/// before, each under a line that names it.
fn open_log(log: &std::path::Path, repeat: Option<u32>, run: u32) -> Result<File> {
    let failed = "cannot create the log file";
    let Some(times) = repeat else {
        return File::create(log).context(failed);
    };
    if run == 1 {
        File::create(log).context(failed)?;
    }
    // Appending, as a helper left by an earlier run may still write.
    let mut out = OpenOptions::new().append(true).open(log).context(failed)?;
    writeln!(out, "rtq: run {run} of {times}")?;
    Ok(out)
}

#[cfg(test)]
pub(crate) fn start(
    spec: &Spec,
    log: &std::path::Path,
) -> Result<(std::process::Child, ProcessTree)> {
    let out = File::create(log).context("cannot create the log file")?;
    start_into(spec, out)
}

/// Starts one run of a task, with what it prints going to `out`.
fn start_into(spec: &Spec, out: File) -> Result<(std::process::Child, ProcessTree)> {
    let cwd = std::path::Path::new(&spec.cwd);
    let mut command = launch::command(&spec.command, spec.shell, cwd, spec.env.as_ref())?;
    command.stdout(out.try_clone()?).stderr(out);
    Ok(ProcessTree::spawn(&mut command)?)
}

fn serve(daemon: Arc<Daemon>, listener: TcpListener, token: String) {
    for stream in listener.incoming().flatten() {
        let daemon = daemon.clone();
        let token = token.clone();
        std::thread::spawn(move || {
            let Ok(request) = ipc::receive(&stream, &token) else {
                return;
            };
            // What keeps rtq from ending before the answer is sent.
            let mut stopping = None;
            let response = match request {
                Request::Events { since_ms } => return stream_events(&daemon, &stream, since_ms),
                Request::Ping => Response::Ok,
                Request::Search {
                    typed,
                    regex,
                    limit,
                } => Query::new(&typed, regex).map_or_else(Response::Error, |q| {
                    Response::Matches(daemon.matching_ids(&q, limit).0)
                }),
                Request::Submit(spec)
                | Request::SubmitAfter(spec)
                | Request::SubmitRepeat(spec) => {
                    // So that a task that is saved is also said to be.
                    stopping = Some(daemon.hold());
                    daemon
                        .submit(*spec)
                        .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Submitted)
                }
                Request::Cancel(id) => daemon
                    .cancel(id)
                    .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Cancelled),
                Request::Snapshot { id, more, finished } => {
                    let ids: Vec<u64> = id.into_iter().chain(more).collect();
                    Response::Snapshot(Box::new(daemon.snapshot(&ids, finished)))
                }
                // What an older command means by it: the task ends now.
                Request::Shutdown => {
                    stopping = Some(daemon.stop(Stopping::Stop, true, false));
                    Response::Ok
                }
                Request::Stop { force, clear } => {
                    stopping = Some(daemon.stop(Stopping::Stop, force, clear));
                    Response::Ok
                }
                Request::Resume => daemon
                    .resume()
                    .map_or_else(|e| Response::Error(format!("{e:#}")), |()| Response::Ok),
            };
            let _ = ipc::reply(&stream, &response);
            drop(stopping);
        });
    }
}

/// Passes events to one listener until either end goes away.
fn stream_events(daemon: &Daemon, stream: &TcpStream, since_ms: Option<u64>) {
    // Before the answer, so nothing after it is missed.
    let events = daemon.subscribe(since_ms);
    // A listener that stops reading must not keep this thread for good. Each
    // line goes at once: rtq may be about to end.
    let set = stream
        .set_write_timeout(Some(STILL_HERE))
        .and_then(|()| stream.set_nodelay(true));
    if set.is_err() || ipc::reply(stream, &Response::Ok).is_err() {
        return;
    }
    loop {
        let line = match events.next(STILL_HERE) {
            Next::Event(event) => serde_json::to_string(&event).unwrap_or_default(),
            Next::Idle => String::new(),
            Next::Closed => {
                // Sends the end before the process goes, which would otherwise
                // cut the connection and lose what was on the way.
                let _ = stream.shutdown(Shutdown::Write);
                return;
            }
        };
        if ipc::line(stream, &line).is_err() {
            return;
        }
    }
}

/// To be called first in a process started in the background: it has no
/// console or pipes of its own to print to.
pub fn detached() {
    rtq_sys::close_std_handles();
}

/// Whether to stop waiting for the rtq that holds the lock.
fn gives_up(take_over: bool, waited: Duration) -> bool {
    !take_over || waited > TAKE_OVER_WAIT
}

impl Daemon {
    /// Waits for an update to remove its record, which confirms this program.
    /// Without that for `limit`, ends without having run anything.
    fn await_confirmation(&self, limit: Duration) {
        let waiting = Instant::now();
        while update::recorded(&self.store) {
            if waiting.elapsed() >= limit {
                self.warn("the update did not confirm this new rtq, so it stops");
                drop(self.stop(Stopping::Stop, false, false));
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Only now: the old program may not read the newer files.
        if let Err(e) = self.store.migrate_config() {
            self.warn(&format!("cannot bring the settings up to date: {e:#}"));
        }
        let mut core = self.core();
        for id in std::mem::take(&mut core.unsaved) {
            if let Some(task) = core.tasks.get(&id) {
                self.save(task);
            }
        }
        core.unconfirmed = false;
        drop(core);
        self.changed.notify_all();
    }
}

/// Runs until stopped. Only one instance per queue runs at a time: returns
/// `false` if another holds the lock, at once, or with `take_over` after giving
/// it some seconds to end.
///
/// `unconfirmed` is the first start of a new program by an update, which is on
/// record: it serves the queue but runs nothing until the record is removed.
/// `start_web` starts the web page on the wanted port and returns the port it
/// got. `main_thread` gets the main thread, which a tray icon needs; when it
/// returns, the queue carries on without it.
pub fn run(
    store: Store,
    take_over: bool,
    unconfirmed: bool,
    start_web: impl FnOnce(Arc<Daemon>, u16) -> Result<u16>,
    main_thread: impl FnOnce(&Daemon, u16),
) -> Result<bool> {
    let lock = File::create(store.daemon_lock())?;
    let asked = Instant::now();
    while lock.try_lock().is_err() {
        if gives_up(take_over, asked.elapsed()) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    log_panics(&store);
    // Asked with the lock held, so that what records an update and then finds
    // the lock free knows that none will start.
    if !unconfirmed {
        if update::recent(&store, now_ms()) {
            bail!(update::NOT_STARTED);
        }
        // A forgotten one, which would otherwise count again once rtq stops.
        update::remove(&store)?;
    }
    // In the background nobody else hears why rtq did not start.
    let logged = Journal::new(store.log_dir());
    let limits = store.config().unwrap_or_default().log_limits();
    let daemon = start_daemon(store, unconfirmed, start_web).inspect_err(|e| {
        let message = format!("rtq could not start: {e:#}");
        write_log(&logged, Level::Error, &message, limits);
    });
    let (daemon, web_port, handle) = daemon?;

    main_thread(&daemon, web_port);
    let _ = handle.join();
    drop(lock);
    Ok(true)
}

fn write_log(journal: &Journal, level: Level, message: &str, limits: journal::Limits) {
    // Not `eprintln!`, which panics when nobody reads it.
    if level != Level::Info {
        let _ = writeln!(std::io::stderr(), "rtq: {message}");
    }
    // A log that cannot be written has nowhere else to say so.
    if let Err(e) = journal.write(level, message, limits, now_ms()) {
        let _ = writeln!(std::io::stderr(), "rtq: cannot write the log: {e}");
    }
}

/// Puts panics in the log, which are lost in the background otherwise.
fn log_panics(store: &Store) {
    // Its own, so that a panic while the log is written cannot wait for itself.
    let journal = Journal::new(store.log_dir());
    let limits = store.config().unwrap_or_default().log_limits();
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        // Only where: the message may quote a command line.
        let at = panic
            .location()
            .map_or_else(String::new, |l| format!(" at {l}"));
        let message = format!("rtq panicked{at}");
        let _ = journal.write(Level::Error, &message, limits, now_ms());
        before(panic);
    }));
}

/// Takes up the queue and starts serving it.
fn start_daemon(
    store: Store,
    unconfirmed: bool,
    start_web: impl FnOnce(Arc<Daemon>, u16) -> Result<u16>,
) -> Result<(Arc<Daemon>, u16, std::thread::JoinHandle<()>)> {
    let config = store.config()?;
    // Only here, so that a newer command cannot rewrite the file under an older
    // rtq that is running.
    store.migrate_config_unless(unconfirmed)?;

    let mut tasks = BTreeMap::new();
    let mut changed = Vec::new();
    let mut startup = vec![Event::new(Kind::RtqStarted)];
    for mut task in store.load_tasks() {
        // Left over from a run that ended without cleaning up.
        if task.state == State::Running {
            finish(&mut task, State::Interrupted, None);
            task.note = Some("rtq ended while the task ran".into());
            changed.push(task.id);
            startup.push(Event::task(Kind::Interrupted, task.id, task.state));
        }
        tasks.insert(task.id, task);
    }
    for id in end_blocked(&mut tasks) {
        changed.push(id);
        startup.push(Event::task(Kind::Cancelled, id, State::Cancelled));
    }
    if !unconfirmed {
        for id in std::mem::take(&mut changed) {
            store.save_task(&tasks[&id])?;
        }
    }
    let mut core = Core {
        history: store.history(),
        parts: store.parts(),
        sizes: BTreeMap::new(),
        kept: BTreeMap::new(),
        next_id: store.last_id() + 1,
        tasks,
        running: BTreeMap::new(),
        cancel_early: BTreeSet::new(),
        starting: None,
        stopping: None,
        unanswered: 0,
        ending: false,
        unconfirmed,
        unsaved: changed,
        seen: Seen::default(),
    };
    core.seen.settings = settings_text(&config);
    core.seen.values = setting_values(&config);
    core.seen.waiting = core.waiting(&config);
    // Some tasks were cut off and nothing is left to do.
    if startup.len() > 1 && core.is_empty() {
        startup.push(Event::new(Kind::QueueEmpty));
    }
    let daemon = Arc::new(Daemon {
        journal: Journal::new(store.log_dir()),
        store,
        in_use: config.read_at_start(),
        last_config: Mutex::new(config.clone()),
        core: Mutex::new(core),
        changed: Condvar::new(),
        events: Events::default(),
    });
    daemon.info(&format!(
        "rtq {} starting as process {}",
        crate::VERSION,
        std::process::id()
    ));
    for event in startup {
        daemon.tell(event);
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let web_port = start_web(daemon.clone(), config.web_port)?;
    let mut secret = [0u8; 24];
    getrandom::fill(&mut secret).context("cannot make a token")?;
    let info = DaemonInfo {
        pid: std::process::id(),
        port: listener.local_addr()?.port(),
        web_port,
        in_use: daemon.in_use.clone(),
        config_version: store::CONFIG_VERSION,
        version: crate::VERSION.to_string(),
        token: secret.iter().map(|b| format!("{b:02x}")).collect(),
    };
    let bytes = formats::encode(&formats::DAEMON, &info)?;
    write_replace(&daemon.store.daemon_file(), &bytes)?;
    daemon.info(&format!(
        "rtq started, with its web page on port {web_port}"
    ));

    let server = daemon.clone();
    let token = info.token.clone();
    std::thread::spawn(move || serve(server, listener, token));
    let scheduler = daemon.clone();
    let handle = std::thread::spawn(move || scheduler.schedule());
    if unconfirmed {
        let held = daemon.clone();
        std::thread::spawn(move || held.await_confirmation(UNCONFIRMED_FOR));
    }
    let tidier = daemon.clone();
    std::thread::spawn(move || {
        loop {
            tidier.tidy();
            tidier.notice();
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    Ok((daemon, web_port, handle))
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::model::Priority;

    /// A queue in a folder of its own, removed afterwards.
    struct Home(std::path::PathBuf);

    impl Home {
        fn new() -> Home {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let number = NEXT.fetch_add(1, Ordering::SeqCst);
            let name = format!("rtq-daemon-{}-{number}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Home(path)
        }

        fn store(&self) -> Store {
            Store {
                home: self.0.clone(),
            }
        }

        fn daemon(&self) -> Arc<Daemon> {
            Arc::new(Daemon {
                journal: Journal::new(self.0.join("logs")),
                store: self.store(),
                in_use: Config::default().read_at_start(),
                last_config: Mutex::default(),
                core: Mutex::new(Core {
                    tasks: BTreeMap::new(),
                    history: History::default(),
                    parts: History::default(),
                    sizes: BTreeMap::new(),
                    kept: BTreeMap::new(),
                    next_id: 1,
                    running: BTreeMap::new(),
                    cancel_early: BTreeSet::new(),
                    starting: None,
                    stopping: None,
                    unanswered: 0,
                    ending: false,
                    unconfirmed: false,
                    unsaved: Vec::new(),
                    seen: Seen::default(),
                }),
                changed: Condvar::new(),
                events: Events::default(),
            })
        }

        /// A task that runs `line` here.
        fn spec(&self, line: &str) -> Spec {
            Spec {
                command: vec![line.into()],
                shell: true,
                cwd: self.0.display().to_string(),
                key: line.into(),
                ..Spec::default()
            }
        }

        /// Writes a script, and returns the command line that runs it.
        fn script(&self, body: &str) -> String {
            let (name, line) = if cfg!(windows) {
                ("job.cmd", r".\job.cmd")
            } else {
                ("job.sh", "sh job.sh")
            };
            std::fs::write(self.0.join(name), body).unwrap();
            line.into()
        }

        fn config(&self, text: &str) {
            std::fs::write(self.store().config_file(), text).unwrap();
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sleep(secs: u32) -> String {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 >nul", secs + 1)
        } else {
            format!("sleep {secs}")
        }
    }

    /// Puts a task straight into the queue.
    fn add(daemon: &Daemon, id: u64, state: State, spec: Spec) {
        let mut task = Task::new(id, spec);
        task.state = state;
        daemon.save(&task);
        let mut core = daemon.core();
        core.next_id = core.next_id.max(id + 1);
        core.tasks.insert(id, task);
    }

    fn change(daemon: &Daemon, id: u64, change: impl FnOnce(&mut Task)) {
        change(daemon.core().tasks.get_mut(&id).unwrap());
    }

    fn state(daemon: &Daemon, id: u64) -> State {
        daemon.core().tasks[&id].state
    }

    fn after(mut spec: Spec, id: u64) -> Spec {
        spec.after = Some(id);
        spec
    }

    /// Gives a task a process, as if the scheduler had started it.
    fn occupy(home: &Home, daemon: &Daemon, id: u64) -> std::process::Child {
        let log = home.0.join(format!("occupy-{id}.log"));
        let (child, tree) = start(&home.spec(&sleep(30)), &log).unwrap();
        let running = Running {
            tree: Arc::new(tree),
            cancelled: false,
            ended: false,
            processes: Arc::new(Mutex::new(Tracker::new(&Spec::default()))),
            usage: Arc::new(Mutex::new(Usage::new())),
        };
        daemon.core().running.insert(id, running);
        child
    }

    fn end(daemon: &Daemon, id: u64, mut child: std::process::Child) {
        daemon.core().running[&id].tree.kill();
        child.wait().unwrap();
    }

    fn heard(events: &Subscription) -> Vec<(Kind, Option<u64>)> {
        let mut heard = Vec::new();
        while let Next::Event(event) = events.next(Duration::ZERO) {
            heard.push((event.event, event.id));
        }
        heard
    }

    fn log_of(daemon: &Daemon) -> String {
        daemon.read_log(None, 1 << 20).unwrap().text
    }

    fn until(mut done: impl FnMut() -> bool) -> bool {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > Duration::from_secs(20) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn the_graph_of_a_chain_keeps_the_scripts_as_they_were() {
        let home = Home::new();
        std::fs::write(home.0.join("a.sh"), "make").unwrap();
        let daemon = home.daemon();
        let chain = |line: &str| Spec {
            command: vec!["sh".into(), "-c".into(), line.into()],
            cwd: home.0.display().to_string(),
            ..Spec::default()
        };
        let spec = chain("sh a.sh && make");
        add(&daemon, 1, State::Succeeded, spec.clone());
        daemon.keep_script(1, &spec);
        std::fs::remove_file(home.0.join("a.sh")).unwrap();
        let graph = daemon.graph(1).unwrap();
        assert_eq!(graph.programs.last().unwrap().written, "make");
        assert!(graph.programs.iter().any(|p| p.script == 1));
        add(&daemon, 2, State::Queued, chain("a || b"));
        let refused = daemon.graph(2).unwrap();
        assert!(refused.note.is_some() && refused.nodes.is_empty());
        add(&daemon, 3, State::Queued, home.spec("make"));
        let one = daemon.graph(3).unwrap();
        assert!(one.chain && one.note.is_none());
        assert_eq!((one.nodes.len(), one.programs.len()), (1, 1));
        assert_eq!(one.programs[0].written, "make");
        assert_eq!(
            daemon.chain_script(3).unwrap().text.as_deref(),
            Some("make")
        );
        add(&daemon, 4, State::Queued, chain("a | b || c"));
        assert!(daemon.graph(4).unwrap().programs.is_empty());
        // The page reads the scripts of the boxes apart from the graph.
        let shown = daemon.chain_script(1).unwrap();
        assert_eq!(shown.text.as_deref(), Some("sh a.sh\nmake"));
        assert_eq!(shown.calls[0].text.as_deref(), Some("make"));
        assert!(daemon.chain_script(2).is_none() && daemon.chain_script(9).is_none());
    }

    #[test]
    fn looks_are_spaced_further_apart_up_to_the_longest() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        let mut now = start;
        for ms in [100, 200, 400, 800, 1000, 1000] {
            let pause = Duration::from_millis(ms);
            assert!(pace.is_due(now));
            assert_eq!(pace.wait(now), pause);
            assert!(!pace.is_due(now + pause - Duration::from_millis(1)));
            now += pause;
        }
    }

    #[test]
    fn a_look_records_what_runs_and_so_does_watching() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let log = home.0.join("log");
        let (mut child, tree) = start(&home.spec(&sleep(30)), &log).unwrap();
        let looked = Mutex::new(Tracker::new(&Spec::default()));
        look(&tree, &looked);
        assert!(!looked.lock().unwrap().tree.processes.is_empty());

        // What was reported is taken away, so that only a look can find it.
        while tree.next_change(Duration::from_millis(200)).is_some() {}
        let watched = Mutex::new(Tracker::new(&Spec::default()));
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| watch(&tree, &watched));
            std::thread::sleep(Duration::from_millis(300));
            tree.wake();
            watcher.join().unwrap();
        });
        assert!(!watched.lock().unwrap().tree.processes.is_empty());
        tree.kill();
        child.wait().unwrap();
    }

    #[test]
    fn what_waits_is_listed_in_order_and_the_queue_is_empty_when_all_ended() {
        let home = Home::new();
        let daemon = home.daemon();
        assert!(daemon.core().is_empty());
        assert_eq!(daemon.core().waiting(&Config::default()), Vec::<u64>::new());
        add(&daemon, 4, State::Succeeded, home.spec("a"));
        add(&daemon, 5, State::Running, home.spec("b"));
        assert!(!daemon.core().is_empty());
        add(&daemon, 6, State::Queued, home.spec("c"));
        add(&daemon, 7, State::Queued, home.spec("d"));
        assert_eq!(daemon.core().waiting(&Config::default()), [6, 7]);
    }

    #[test]
    fn settings_that_cannot_be_read_stay_as_they_were() {
        let home = Home::new();
        let daemon = home.daemon();
        home.config("web_port = 1234");
        let (config, error) = daemon.settings();
        assert_eq!((config.web_port, error), (1234, None));
        assert_eq!(daemon.restart_pending(&config), ["web_port"]);
        assert!(daemon.restart_pending(&Config::default()).is_empty());
        assert!(settings_text(&config).contains("web_port = 1234"));

        home.config("web_port = nonsense");
        let (config, error) = daemon.settings();
        assert_eq!(config.web_port, 1234);
        assert!(error.unwrap().contains("nonsense"));
    }

    #[test]
    fn a_task_is_saved_and_a_failure_to_is_logged() {
        let home = Home::new();
        let daemon = home.daemon();
        daemon.save(&Task::new(3, home.spec("a")));
        assert_eq!(daemon.store.load_task(3).unwrap().id, 3);
        assert!(!log_of(&daemon).contains("cannot save"));
        // A file where the folder of the task would be.
        std::fs::write(daemon.store.task_dir(4), "").unwrap();
        daemon.save(&Task::new(4, home.spec("a")));
        assert!(log_of(&daemon).contains("cannot save task 4"));
    }

    #[test]
    fn what_rtq_did_to_a_task_is_logged() {
        let home = Home::new();
        let daemon = home.daemon();
        for (kind, said) in [
            (Kind::Added, "task 1 added"),
            (Kind::Started, "task 1 started"),
            (Kind::Finished, "task 1 finished: failed"),
            (Kind::Cancelled, "task 1 cancelled"),
            (Kind::Interrupted, "task 1 interrupted"),
            (Kind::Late, "task 1 is late"),
        ] {
            daemon.tell(Event::task(kind, 1, State::Failed));
            assert!(log_of(&daemon).contains(said), "{said}");
        }
        let lines = log_of(&daemon).lines().count();
        daemon.tell(Event::new(Kind::Reordered));
        assert_eq!(log_of(&daemon).lines().count(), lines);
    }

    #[test]
    fn a_change_of_the_settings_is_told_and_logged_once() {
        let home = Home::new();
        let daemon = home.daemon();
        home.config("keep_history = 5");
        daemon.notice();
        let events = daemon.subscribe(None);
        daemon.notice();
        assert_eq!(heard(&events), []);
        assert!(!log_of(&daemon).contains("changed from"));

        home.config("keep_history = 6");
        daemon.notice();
        assert_eq!(heard(&events), [(Kind::SettingsChanged, None)]);
        let log = log_of(&daemon);
        assert!(log.contains("setting keep_history changed from '5' to '6'"));
        assert_eq!(log.matches("changed from").count(), 1);

        home.config("keep_history = nonsense");
        daemon.notice();
        daemon.notice();
        assert_eq!(heard(&events), [(Kind::SettingsChanged, None)]);
        assert_eq!(
            log_of(&daemon).matches("cannot read the settings").count(),
            1
        );
        assert!(!log_of(&daemon).contains("can be read again"));

        home.config("keep_history = 6");
        daemon.notice();
        daemon.notice();
        assert_eq!(heard(&events), [(Kind::SettingsChanged, None)]);
        assert_eq!(log_of(&daemon).matches("can be read again").count(), 1);
    }

    #[test]
    fn a_task_that_runs_past_its_estimate_is_told_late_once() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 2, State::Running, home.spec("a"));
        let child = occupy(&home, &daemon, 2);
        daemon.notice();
        let events = daemon.subscribe(None);
        // It has run 10 seconds.
        for (estimate, late) in [(None, false), (Some(11), false), (Some(10), false)] {
            change(&daemon, 2, |task| {
                task.started_ms = Some(now_ms() - 10_500);
                task.spec.estimate_secs = estimate;
            });
            daemon.notice();
            assert_eq!(heard(&events) == [(Kind::Late, Some(2))], late);
        }
        change(&daemon, 2, |task| task.spec.estimate_secs = Some(5));
        daemon.notice();
        daemon.notice();
        assert_eq!(heard(&events), [(Kind::Late, Some(2))]);
        assert!(log_of(&daemon).contains("task 2 is late"));
        end(&daemon, 2, child);
    }

    #[test]
    fn waiting_tasks_that_change_places_are_told() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Queued, home.spec("a"));
        add(&daemon, 2, State::Queued, home.spec("b"));
        daemon.notice();
        let events = daemon.subscribe(None);
        daemon.notice();
        assert_eq!(heard(&events), []);
        change(&daemon, 1, |task| task.spec.priority = Priority::Low);
        daemon.notice();
        assert_eq!(heard(&events), [(Kind::Reordered, None)]);
        daemon.notice();
        assert_eq!(heard(&events), []);
    }

    #[test]
    fn a_search_gives_the_closest_tasks_and_counts_them_all() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Succeeded, home.spec("lint"));
        add(&daemon, 2, State::Queued, home.spec("lint"));
        add(&daemon, 3, State::Queued, home.spec("docs"));
        let found = |typed, limit| {
            let (views, total) = daemon.search(&Query::new(typed, false).unwrap(), limit);
            (views.iter().map(|v| v.id).collect::<Vec<_>>(), total)
        };
        assert_eq!(found("lint", 5), (vec![2, 1], 2));
        assert_eq!(found("lint", 1), (vec![2], 2));
        assert_eq!(found("deploy", 5), (vec![], 0));
    }

    /// A finished task with a log that is over a tiny limit.
    #[test]
    fn a_search_reads_what_is_kept_of_an_ended_task_once() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Succeeded, home.spec("a"));
        add(&daemon, 2, State::Queued, home.spec("b"));
        let keep = |id, text: &str| {
            let file = FileCopy {
                path: "x.env".into(),
                text: text.into(),
            };
            daemon.store.save_env_file(id, &file).unwrap();
        };
        let found = |word: &str| -> Vec<u64> {
            let (views, _) = daemon.search(&Query::new(word, false).unwrap(), 9);
            views.iter().map(|v| v.id).collect()
        };
        keep(1, "walrus");
        keep(2, "walrus");
        assert_eq!(found("walrus"), [2, 1]);
        keep(1, "narwhal");
        keep(2, "narwhal");
        // Only what can still change is read again.
        assert_eq!(found("walrus"), [1]);
        assert_eq!(found("narwhal"), [2]);
    }

    fn finished(home: &Home, daemon: &Daemon, id: u64, finished_ms: u64) {
        add(daemon, id, State::Succeeded, home.spec("a"));
        change(daemon, id, |task| task.finished_ms = Some(finished_ms));
        daemon.save(&daemon.core().tasks[&id].clone());
        std::fs::write(daemon.store.log_path(id), [b'x'; 5000]).unwrap();
    }

    pub(super) fn check_cached_search(word: &str, regex: bool, limit: usize) {
        let home = Home::new();
        let daemon = home.daemon();
        let query = Query::new(word, regex).unwrap();
        let check = || {
            let fresh = crate::client::search(&daemon.store, &query, limit)
                .unwrap()
                .1;
            assert_eq!(daemon.matching_ids(&query, limit).0, fresh);
        };
        let keep = |id, text: &str| {
            let file = FileCopy {
                path: "build.env".into(),
                text: text.into(),
            };
            daemon.store.save_env_file(id, &file).unwrap();
        };

        finished(&home, &daemon, 1, 1);
        keep(1, word);
        check();
        add(&daemon, 2, State::Queued, home.spec("build"));
        keep(2, word);
        add(&daemon, 3, State::Queued, home.spec(word));
        check();
        keep(2, "other");
        check();
        home.config("keep_logs_gb = 0.000001");
        daemon.tidy();
        assert!(!daemon.store.task_dir(1).exists());
        check();
    }

    #[test]
    fn only_old_finished_tasks_that_nothing_waits_for_are_deleted() {
        let home = Home::new();
        let daemon = home.daemon();
        finished(&home, &daemon, 2, 1);
        finished(&home, &daemon, 3, now_ms());
        finished(&home, &daemon, 4, 2);
        add(&daemon, 5, State::Queued, after(home.spec("a"), 4));
        let events = daemon.subscribe(None);

        daemon.tidy();
        assert_eq!(heard(&events), [], "without a limit nothing goes");

        home.config("keep_logs_gb = nonsense");
        daemon.tidy();
        assert_eq!(heard(&events), []);

        home.config("keep_logs_gb = 0.000001");
        daemon.tidy();
        assert_eq!(heard(&events), [(Kind::Deleted, Some(2))]);
        let kept: Vec<u64> = daemon.core().tasks.keys().copied().collect();
        assert_eq!(kept, [3, 4, 5]);
        assert!(!daemon.store.task_dir(2).exists());
        assert!(log_of(&daemon).contains("task 2 deleted"));
    }

    #[test]
    fn run_times_are_trimmed_only_when_over_the_limit() {
        for parts in [false, true] {
            let home = Home::new();
            let daemon = home.daemon();
            for (at, key) in ["a", "b", "c"].into_iter().enumerate() {
                if parts {
                    let part = [(key.to_string(), 1)];
                    daemon.store.record_parts(&part, at as u64).unwrap();
                } else {
                    daemon.store.record_run(key, 1, at as u64).unwrap();
                }
            }
            daemon.core().history = daemon.store.history();
            daemon.core().parts = daemon.store.parts();
            let kinds = || {
                let core = daemon.core();
                core.history.len() + core.parts.kinds()
            };
            for keep in [0, 3] {
                home.config(&format!("keep_history = {keep}"));
                daemon.tidy();
                assert_eq!(kinds(), 3);
                assert!(!log_of(&daemon).contains("run times deleted"));
            }
            home.config("keep_history = 2");
            daemon.tidy();
            assert_eq!(kinds(), 2);
            assert!(log_of(&daemon).contains("run times deleted"));
        }
    }

    #[test]
    fn older_logs_of_rtq_over_the_number_to_keep_are_deleted() {
        let home = Home::new();
        let daemon = home.daemon();
        std::fs::create_dir_all(daemon.log_dir()).unwrap();
        for name in ["rtq.1.log", "rtq.2.log"] {
            std::fs::write(daemon.log_dir().join(name), "old\n").unwrap();
        }
        home.config("rtq_log_keep = 1");
        daemon.tidy();
        assert!(!daemon.log_dir().join("rtq.1.log").exists());
        assert!(daemon.log_dir().join("rtq.2.log").exists());
    }

    #[test]
    fn a_submitted_task_is_queued_and_its_files_are_kept() {
        let home = Home::new();
        let daemon = home.daemon();
        let events = daemon.subscribe(None);
        let mut spec = home.spec("a");
        spec.env = Some(BTreeMap::from([("NAME".into(), "value".into())]));
        spec.env_file = Some(FileCopy {
            path: "file.env".into(),
            text: "NAME=value".into(),
        });
        spec.refusal = Some(Refusal {
            path: "deny".into(),
            text: None,
            forced: true,
            matched: Some(3),
        });
        assert_eq!(daemon.submit(spec).unwrap(), 1);
        assert_eq!(daemon.submit(after(home.spec("b"), 1)).unwrap(), 2);
        assert!(daemon.submit(after(home.spec("c"), 9)).is_err());
        assert_eq!(
            heard(&events),
            [(Kind::Added, Some(1)), (Kind::Added, Some(2))]
        );
        assert_eq!(daemon.store.load_task(2).unwrap().state, State::Queued);
        assert_eq!(daemon.env_file(1).unwrap().path, "file.env");
        assert!(daemon.env_file(2).is_none());
        assert_eq!(daemon.refusal(1).unwrap().matched, Some(3));
        assert!(daemon.refusal(2).is_none());
        assert_eq!(
            daemon.environment(1),
            Some(vec![("NAME".into(), Some("value".into()))])
        );
        assert_eq!(daemon.environment(9), None);
        assert!(!log_of(&daemon).contains("cannot keep"));
        let snapshot = daemon.snapshot(&[], 10);
        assert!(snapshot.daemon_running);
        assert_eq!(snapshot.waiting.len(), 2);

        // One that waits for a failed task never starts.
        change(&daemon, 1, |task| task.state = State::Failed);
        let id = daemon.submit(after(home.spec("d"), 1)).unwrap();
        assert_eq!(state(&daemon, id), State::Cancelled);
    }

    #[test]
    fn a_finished_task_shows_the_script_it_ran_after_a_change_of_folder() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let (tool, run) = if cfg!(windows) {
            ("tool.cmd", "cmd /c tool.cmd")
        } else {
            ("tool.sh", "sh tool.sh")
        };
        std::fs::create_dir(home.0.join("sub")).unwrap();
        std::fs::write(home.0.join("sub").join(tool), sleep(1)).unwrap();
        let line = home.script(&format!("cd sub\n{run}\n"));
        daemon.submit(home.spec(&line)).unwrap();
        let (id, spec) = daemon.take_next().unwrap();
        daemon.run(id, spec);

        // The copy from when the task started stays as it was.
        assert_eq!(daemon.script(id).unwrap().calls[0].text, None);
        let call = daemon.script_run(id).unwrap().calls.remove(0);
        assert_eq!(call.text, Some(sleep(1)));
        let graph = daemon.graph(id).unwrap();
        assert_eq!(graph.nodes[1].path, call.path);
        assert_eq!(graph.nodes[1].runs, 1);
    }

    /// A line that succeeds the first `passes` times it is run here, and then
    /// exits with 3.
    fn passing(passes: u32) -> String {
        let mut line: String = (0..passes).map(|n| format!("mkdir run{n} || ")).collect();
        line.push_str("exit 3");
        line
    }

    fn repeated(mut spec: Spec, times: u32) -> Spec {
        spec.repeat = Some(times);
        spec
    }

    /// Runs the next task and returns it as it then is.
    fn run_next(daemon: &Daemon) -> Task {
        let (id, spec) = daemon.take_next().unwrap();
        daemon.run(id, spec);
        daemon.core().tasks[&id].clone()
    }

    fn task_log(daemon: &Daemon, id: u64) -> String {
        std::fs::read_to_string(daemon.store.log_path(id)).unwrap()
    }

    #[test]
    fn a_repeated_task_goes_on_after_a_failed_run_and_counts_those_that_passed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        daemon.submit(repeated(home.spec(&passing(1)), 3)).unwrap();

        let task = run_next(&daemon);
        assert_eq!((task.state, task.exit_code), (State::Failed, Some(3)));
        assert_eq!(task.note.as_deref(), Some("1 of 3 runs passed"));
        let log = task_log(&daemon, task.id);
        let ours: Vec<&str> = log.lines().filter(|l| l.starts_with("rtq: ")).collect();
        assert_eq!(
            ours,
            [
                "rtq: run 1 of 3",
                "rtq: run 2 of 3",
                "rtq: run 2 of 3 failed (exit 3)",
                "rtq: run 3 of 3",
                "rtq: run 3 of 3 failed (exit 3)",
                "rtq: 1 of 3 runs passed; failed: 2, 3",
            ]
        );
        assert!(daemon.core().running.is_empty());
        // A task that failed teaches nothing.
        assert_eq!(daemon.core().history.estimate(&task.spec.key), None);
    }

    #[test]
    fn the_history_and_estimates_of_a_repeated_task_are_of_each_of_its_runs() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let line = home.script(&sleep(1));
        daemon.submit(repeated(home.spec(&line), 3)).unwrap();
        let task = run_next(&daemon);
        assert_eq!((task.state, task.exit_code), (State::Succeeded, Some(0)));
        assert_eq!(task.note.as_deref(), Some("3 of 3 runs passed"));
        let whole = task.run_secs(now_ms()).unwrap();
        let one = daemon.core().history.estimate(&line).unwrap();
        assert_eq!(one, whole.div_ceil(3));
        // The script ran thrice, so its own time is not learned from this.
        daemon.submit(home.spec(&line)).unwrap();
        let next = daemon.core().tasks[&2].clone();
        assert_eq!(next.script_estimates[0].path, task.script_estimates[0].path);
        assert_eq!(next.own_estimates.unwrap().history_secs, Some(one));

        daemon.submit(repeated(home.spec(&line), 10)).unwrap();
        let tenfold = daemon.core().tasks[&3].clone();
        let own = tenfold.own_estimates.unwrap();
        assert_eq!(own.history_secs, Some(10 * one));
        // What its programs took is of one run too.
        let single = next.own_estimates.unwrap().scripts_secs.unwrap();
        assert_eq!(own.scripts_secs, Some(10 * single));
        // And so is the history that is looked up for a task that has no more.
        let bare = Task::new(4, repeated(home.spec(&line), 10));
        let history = daemon.core().history.clone();
        assert_eq!(sched::expected(&bare, &history).0, Some(10 * one));
    }

    #[test]
    fn a_run_that_cannot_start_counts_as_failed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        std::fs::create_dir(home.0.join("sub")).unwrap();
        // The first run removes the folder that the next ones are to run in.
        let mut spec = repeated(home.spec("cd .. && rmdir sub"), 3);
        spec.cwd = home.0.join("sub").display().to_string();
        daemon.submit(spec).unwrap();
        let task = run_next(&daemon);
        assert_eq!((task.state, task.exit_code), (State::Failed, Some(1)));
        assert_eq!(task.note.as_deref(), Some("1 of 3 runs passed"));
        assert!(task_log(&daemon, task.id).contains("rtq: could not start: "));
    }

    #[test]
    fn a_repeated_task_whose_first_run_cannot_start_runs_no_other() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let mut spec = repeated(home.spec("rtq-no-such-program"), 3);
        spec.shell = false;
        daemon.submit(spec).unwrap();
        let task = run_next(&daemon);
        assert_eq!((task.state, task.exit_code), (State::Failed, None));
        assert!(task.note.unwrap().starts_with("could not start: "));
    }

    /// Runs a task of three long runs on a thread, and returns once the first
    /// has begun.
    fn long_runs(home: &Home, daemon: &Arc<Daemon>) -> std::thread::JoinHandle<()> {
        daemon.submit(repeated(home.spec(&sleep(30)), 3)).unwrap();
        let (id, spec) = daemon.take_next().unwrap();
        let runner = daemon.clone();
        let running = std::thread::spawn(move || runner.run(id, spec));
        while !daemon.core().running.contains_key(&id) {
            std::thread::sleep(Duration::from_millis(10));
        }
        running
    }

    #[test]
    fn a_cancel_ends_a_repeated_task_with_the_runs_that_it_had() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let running = long_runs(&home, &daemon);
        daemon.cancel(1).unwrap();
        running.join().unwrap();
        let task = daemon.core().tasks[&1].clone();
        assert_eq!(task.state, State::Cancelled);
        assert_eq!(
            task.note.as_deref(),
            Some("0 of 0 runs passed, stopped before all 3")
        );
        assert!(!task_log(&daemon, 1).contains("rtq: run 2 of 3"));
    }

    #[test]
    fn a_forced_stop_puts_a_repeated_task_back_without_a_count() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let running = long_runs(&home, &daemon);
        drop(daemon.stop(Stopping::Stop, true, false));
        running.join().unwrap();
        let task = daemon.core().tasks[&1].clone();
        assert_eq!(task.state, State::Queued);
        assert_eq!(
            task.note.as_deref(),
            Some("killed to stop rtq; runs again first")
        );
        assert!(!task_log(&daemon, 1).contains("runs passed"));
    }

    #[test]
    fn what_each_run_of_a_task_leaves_behind_keeps_running() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        // A helper that outlives its run, and then takes a folder of its own.
        let line = if cfg!(windows) {
            format!(
                "start /b cmd /d /c \"{} & (mkdir left0 || mkdir left1)\" >nul 2>&1",
                sleep(3)
            )
        } else {
            "(sleep 3; mkdir left0 || mkdir left1) >/dev/null 2>&1 &".to_string()
        };
        daemon.submit(repeated(home.spec(&line), 2)).unwrap();
        assert_eq!(run_next(&daemon).state, State::Succeeded);
        while !home.0.join("left0").exists() || !home.0.join("left1").exists() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn a_forced_stop_leaves_a_task_whose_last_run_has_ended() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        daemon.submit(home.spec(&sleep(1))).unwrap();
        let (id, spec) = daemon.take_next().unwrap();
        let runner = daemon.clone();
        let running = std::thread::spawn(move || runner.run(id, spec));
        let processes = loop {
            if let Some(running) = daemon.core().running.get(&id) {
                break running.processes.clone();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // Held, so that the task cannot be completed once its process has ended.
        let held = processes.lock().unwrap();
        let waited = Instant::now();
        while !daemon.core().running[&id].ended {
            assert!(waited.elapsed() < Duration::from_secs(20), "never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(daemon.stop(Stopping::Stop, true, false));
        assert_eq!(state(&daemon, id), State::Running);
        drop(held);
        running.join().unwrap();
        assert_eq!(state(&daemon, id), State::Succeeded);
    }

    #[test]
    fn what_a_task_did_teaches_how_long_its_script_takes() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let line = home.script(&sleep(1));
        let first = daemon.submit(home.spec(&line)).unwrap();
        let estimates = daemon.core().tasks[&first].own_estimates.unwrap();
        assert_eq!(estimates.scripts_secs, None);
        let (id, spec) = daemon.take_next().unwrap();
        daemon.run(id, spec);

        assert_eq!(state(&daemon, id), State::Succeeded);
        assert!(daemon.core().running.is_empty());
        assert!(!daemon.processes(id).unwrap().processes.is_empty());
        assert!(daemon.usage(id).is_some());
        assert!(daemon.store.load_script(id).is_some());
        assert_eq!(daemon.graph(id).unwrap().nodes.len(), 1);
        assert!(daemon.core().history.estimate(&line).is_some());

        let second = daemon.submit(home.spec(&line)).unwrap();
        let estimates = daemon.core().tasks[&second].own_estimates.unwrap();
        assert!(estimates.scripts_secs.is_some_and(|secs| secs > 0));
        assert_eq!(estimates.scripts_at_least_secs, None);
    }

    #[test]
    fn a_script_with_nothing_in_it_gives_no_estimate() {
        let home = Home::new();
        let daemon = home.daemon();
        let line = home.script("");
        let id = daemon.submit(home.spec(&line)).unwrap();
        let task = daemon.core().tasks[&id].clone();
        assert_eq!(task.script_estimates[0].ms, 0);
        let estimates = task.own_estimates.unwrap();
        assert_eq!(estimates.scripts_secs, None);
        assert_eq!(estimates.scripts_at_least_secs, None);
    }

    #[test]
    fn a_task_without_a_record_has_nothing_to_show() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Queued, home.spec("a"));
        assert!(daemon.processes(1).is_none());
        assert!(daemon.process_view(1, &[]).is_none());
        assert!(daemon.usage(1).is_none());
        assert!(daemon.script(1).is_none());
        assert!(daemon.graph(9).is_none() && daemon.chain_script(9).is_none());
        // Its command is known all the same.
        assert_eq!(daemon.graph(1).unwrap().programs[0].written, "a");
        assert!(daemon.env_file(1).is_none());
        assert!(daemon.variables(9).is_empty());
    }

    #[test]
    fn the_parts_of_a_finished_tasks_tree_are_read_from_disk() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Succeeded, home.spec("a"));
        let tree = Tree {
            unread: 3,
            ..Tree::default()
        };
        daemon.store.save_processes(1, &tree).unwrap();
        assert_eq!(daemon.process_view(1, &[]).unwrap().unread, 3);
    }

    #[test]
    fn what_is_known_of_a_running_task_is_shown_and_kept() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Running, home.spec("a"));
        let child = occupy(&home, &daemon, 1);
        let (tracker, usage) = {
            let core = daemon.core();
            let running = &core.running[&1];
            (running.processes.clone(), running.usage.clone())
        };
        tracker.lock().unwrap().missed();
        usage.lock().unwrap().cores = 77;
        assert_eq!(daemon.processes(1).unwrap().unread, 1);
        assert_eq!(daemon.process_view(1, &[]).unwrap().unread, 1);
        assert_eq!(daemon.usage(1).unwrap().cores, 77);
        daemon.keep_processes(1, &tracker, false);
        daemon.keep_usage(1, &usage);
        assert_eq!(daemon.store.load_processes(1).unwrap().unread, 1);
        assert_eq!(daemon.store.load_usage(1).unwrap().cores, 77);
        end(&daemon, 1, child);
    }

    #[test]
    fn variables_of_a_task_are_listed() {
        let home = Home::new();
        let daemon = home.daemon();
        let mut spec = home.spec("a");
        spec.set_env = BTreeMap::from([("NAME".into(), "value".into())]);
        spec.env_names = vec!["NAME".into()];
        add(&daemon, 1, State::Succeeded, spec);
        let names: Vec<String> = daemon.variables(1).into_iter().map(|v| v.name).collect();
        assert_eq!(names, ["NAME"]);
    }

    #[test]
    fn resubmitted_tasks_are_tied_and_compared() {
        let home = Home::new();
        let daemon = home.daemon();
        let again = |of, line: &str| Spec {
            resubmit_of: Some(of),
            ..home.spec(line)
        };
        add(&daemon, 1, State::Succeeded, home.spec("a"));
        add(&daemon, 2, State::Queued, again(1, "b"));
        add(&daemon, 3, State::Queued, again(1, "c"));
        add(&daemon, 4, State::Queued, again(9, "d"));

        let first = daemon.resubmits(1);
        assert_eq!(
            (first.of, first.of_kept, first.later),
            (None, false, vec![2, 3])
        );
        let second = daemon.resubmits(2);
        assert_eq!(
            (second.of, second.of_kept, second.later),
            (Some(1), true, vec![])
        );
        let lost = daemon.resubmits(4);
        assert_eq!((lost.of, lost.of_kept), (Some(9), false));

        assert!(daemon.compare(2).is_some());
        assert!(daemon.compare(1).is_none());
        assert!(daemon.compare(4).is_none());

        // Waiting for the new run of what the old one waited for is no change.
        add(&daemon, 5, State::Queued, after(again(1, "a"), 2));
        change(&daemon, 1, |task| task.spec.after = Some(3));
        change(&daemon, 2, |task| task.spec.resubmit_of = Some(3));
        let same = daemon.compare(5).unwrap();
        change(&daemon, 2, |task| task.spec.resubmit_of = Some(1));
        let other = daemon.compare(5).unwrap();
        let waits = |of: &Comparison| {
            of.asked
                .iter()
                .find(|r| r.name == "Waits for")
                .map(|r| r.differs)
        };
        assert_eq!(waits(&same), Some(false));
        assert_eq!(waits(&other), Some(true));
    }

    #[test]
    fn cancelling_takes_along_what_waited() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 3, State::Queued, home.spec("a"));
        add(&daemon, 4, State::Queued, after(home.spec("b"), 3));
        add(&daemon, 5, State::Queued, home.spec("c"));
        let events = daemon.subscribe(None);

        assert!(daemon.cancel(9).is_err());
        let message = daemon.cancel(3).unwrap();
        assert_eq!(message, removed(3, &[4]));
        assert_eq!(
            heard(&events),
            [(Kind::Cancelled, Some(3)), (Kind::Cancelled, Some(4))]
        );
        assert_eq!(daemon.store.load_task(4).unwrap().state, State::Cancelled);
        assert_eq!(daemon.cancel(3).unwrap(), "task 3 had already cancelled");

        daemon.cancel(5).unwrap();
        assert_eq!(
            heard(&events),
            [(Kind::Cancelled, Some(5)), (Kind::QueueEmpty, None)]
        );
    }

    #[test]
    fn cancelling_a_running_task_stops_its_processes() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Running, home.spec("a"));
        let mut child = occupy(&home, &daemon, 1);
        assert_eq!(daemon.cancel(1).unwrap(), "task 1 is being stopped");
        assert!(daemon.core().running[&1].cancelled);
        assert!(daemon.core().cancel_early.is_empty());
        assert!(until(|| child.try_wait().unwrap().is_some()));
    }

    #[test]
    fn what_a_cancel_takes_along_is_said() {
        assert_eq!(removed(2, &[]), "task 2 removed from the queue");
        assert_eq!(
            removed(2, &[3]),
            "task 2 removed from the queue; task 3, waiting for it or for each other, will not run"
        );
        assert_eq!(
            removed(2, &[3, 4]),
            "task 2 removed from the queue; tasks 3, 4, waiting for them or for each other, \
             will not run"
        );
    }

    #[test]
    fn what_can_never_start_is_ended_and_returned() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 2, State::Failed, home.spec("a"));
        add(&daemon, 3, State::Queued, after(home.spec("b"), 2));
        add(&daemon, 4, State::Queued, after(home.spec("c"), 3));
        assert_eq!(end_blocked(&mut daemon.core().tasks), [3, 4]);
        assert!(daemon.core().tasks[&3].note.is_some());
    }

    #[test]
    fn the_next_task_is_marked_running_unless_rtq_is_stopping() {
        let home = Home::new();
        let daemon = home.daemon();
        assert!(daemon.take_next().is_none());
        add(&daemon, 3, State::Queued, home.spec("a"));
        daemon.core().stopping = Some(Stopping::Stop);
        assert!(daemon.take_next().is_none());
        daemon.core().stopping = None;
        assert_eq!(daemon.take_next().unwrap().0, 3);
        assert_eq!(state(&daemon, 3), State::Running);
        assert_eq!(daemon.core().starting, Some(3));
    }

    #[test]
    fn how_a_task_ended_is_kept_and_told() {
        let home = Home::new();
        let daemon = home.daemon();
        for id in 1..=3 {
            add(&daemon, id, State::Running, home.spec("key"));
            change(&daemon, id, |task| task.started_ms = Some(now_ms()));
        }
        daemon.core().seen.late.insert(1);
        daemon.core().cancel_early.insert(1);
        daemon.core().starting = Some(1);
        let events = daemon.subscribe(None);

        daemon.complete(1, State::Failed, Some(2), Some("note".into()));
        assert_eq!(heard(&events), [(Kind::Finished, Some(1))]);
        assert_eq!(daemon.store.history().len(), 0);
        let core = daemon.core();
        assert!(core.seen.late.is_empty() && core.cancel_early.is_empty());
        assert_eq!(core.starting, None);
        assert_eq!(core.tasks[&1].exit_code, Some(2));
        drop(core);

        daemon.complete(2, State::Cancelled, None, None);
        assert_eq!(heard(&events), [(Kind::Cancelled, Some(2))]);
        // An ended task does not end again, and an unknown one not at all.
        daemon.complete(2, State::Succeeded, None, None);
        daemon.complete(9, State::Succeeded, None, None);
        assert_eq!(heard(&events), []);
        assert_eq!(state(&daemon, 2), State::Cancelled);

        daemon.complete(3, State::Succeeded, Some(0), None);
        assert_eq!(
            heard(&events),
            [(Kind::Finished, Some(3)), (Kind::QueueEmpty, None)]
        );
        assert_eq!(daemon.store.history().len(), 1);
    }

    #[test]
    fn a_task_that_cannot_start_fails_and_says_why_in_its_log() {
        let home = Home::new();
        let daemon = home.daemon();
        let spec = Spec {
            shell: false,
            ..home.spec("no-such-program-for-rtq")
        };
        let id = daemon.submit(spec).unwrap();
        let (_, spec) = daemon.take_next().unwrap();
        daemon.run(id, spec);
        assert_eq!(state(&daemon, id), State::Failed);
        let log = std::fs::read_to_string(daemon.store.log_path(id)).unwrap();
        assert!(log.starts_with("rtq: could not start"));
    }

    /// A running task, one that waits for it and one of its own.
    fn busy(home: &Home, daemon: &Daemon) -> std::process::Child {
        add(daemon, 1, State::Running, home.spec("a"));
        add(daemon, 2, State::Queued, after(home.spec("b"), 1));
        add(daemon, 3, State::Queued, home.spec("c"));
        occupy(home, daemon, 1)
    }

    #[test]
    fn a_cancel_is_saved_only_once_the_update_confirms_the_new_rtq() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        update::record(&daemon.store, now_ms()).unwrap();
        add(&daemon, 1, State::Queued, Spec::default());
        daemon.core().unconfirmed = true;
        let asked = daemon.clone();
        let cancels = std::thread::spawn(move || asked.cancel(1));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!cancels.is_finished());
        assert_eq!(daemon.core().tasks[&1].state, State::Queued);
        update::remove(&daemon.store).unwrap();
        daemon.await_confirmation(UNCONFIRMED_FOR);
        cancels.join().unwrap().unwrap();
        assert_eq!(daemon.store.load_task(1).unwrap().state, State::Cancelled);
    }

    #[test]
    fn a_cancel_fails_when_the_new_rtq_is_not_confirmed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        update::record(&daemon.store, now_ms()).unwrap();
        add(&daemon, 1, State::Queued, Spec::default());
        daemon.core().unconfirmed = true;
        let asked = daemon.clone();
        let cancels = std::thread::spawn(move || asked.cancel(1));
        std::thread::sleep(Duration::from_millis(200));
        daemon.await_confirmation(Duration::from_millis(100));
        let said = cancels.join().unwrap().unwrap_err().to_string();
        assert!(said.contains("did not confirm"), "{said}");
    }

    #[test]
    fn what_was_changed_while_unconfirmed_is_saved_once_confirmed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Queued, Spec::default());
        finish(
            daemon.core().tasks.get_mut(&1).unwrap(),
            State::Interrupted,
            None,
        );
        daemon.core().unconfirmed = true;
        daemon.core().unsaved = vec![1];
        assert_eq!(daemon.store.load_task(1).unwrap().state, State::Queued);
        daemon.await_confirmation(UNCONFIRMED_FOR);
        assert_eq!(daemon.store.load_task(1).unwrap().state, State::Interrupted);
        assert!(daemon.core().unsaved.is_empty());
    }

    #[test]
    fn nothing_runs_until_the_update_confirms_the_new_rtq() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        update::record(&daemon.store, now_ms()).unwrap();
        add(&daemon, 1, State::Queued, Spec::default());
        daemon.core().unconfirmed = true;
        assert!(daemon.take_next().is_none());

        let held = daemon.clone();
        let waits = std::thread::spawn(move || held.await_confirmation(UNCONFIRMED_FOR));
        std::thread::sleep(Duration::from_millis(200));
        assert!(daemon.core().unconfirmed);
        update::remove(&daemon.store).unwrap();
        waits.join().unwrap();
        assert!(!daemon.core().unconfirmed);
        assert_eq!(daemon.take_next().unwrap().0, 1);
    }

    #[test]
    fn a_stop_or_a_missing_confirmation_holds_the_tasks() {
        let daemon_home = Home::new();
        let daemon = daemon_home.daemon();
        for (stopping, unconfirmed) in [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut core = daemon.core();
            core.stopping = stopping.then_some(Stopping::Stop);
            core.unconfirmed = unconfirmed;
            assert_eq!(core.holds(), stopping || unconfirmed);
        }
    }

    #[test]
    fn a_new_rtq_that_is_not_confirmed_stops_without_running_anything() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        update::record(&daemon.store, now_ms()).unwrap();
        add(&daemon, 1, State::Queued, Spec::default());
        daemon.core().unconfirmed = true;
        daemon.await_confirmation(Duration::from_millis(100));
        assert_eq!(daemon.core().ends_now(), Some(Stopping::Stop));
        assert!(daemon.take_next().is_none());
        assert_eq!(state(&daemon, 1), State::Queued);
    }

    #[test]
    fn a_stop_waits_for_the_running_task_and_can_be_taken_back() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let mut child = busy(&home, &daemon);
        let events = daemon.subscribe(None);

        let answering = daemon.stop(Stopping::Stop, false, false);
        drop(answering);
        assert_eq!(heard(&events), [(Kind::StopPending, None)]);
        assert_eq!(daemon.snapshot(&[], 0).stopping, Some(Stopping::Stop));
        assert_eq!(daemon.core().ends_now(), None);
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!([1, 2, 3].map(|id| state(&daemon, id))[0], State::Running);
        assert!(daemon.take_next().is_none());

        daemon.resume().unwrap();
        daemon.resume().unwrap();
        assert_eq!(heard(&events), [(Kind::StopWithdrawn, None)]);
        assert_eq!(daemon.snapshot(&[], 0).stopping, None);
        end(&daemon, 1, child);
    }

    #[test]
    fn rtq_ends_once_nothing_runs_and_the_answer_is_out() {
        let home = Home::new();
        let daemon = home.daemon();
        assert_eq!(daemon.core().ends_now(), None);
        let answering = daemon.stop(Stopping::Restart, false, false);
        assert_eq!(daemon.core().ends_now(), None);
        drop(answering);
        assert_eq!(daemon.core().ends_now(), Some(Stopping::Restart));
        daemon.core().starting = Some(1);
        assert_eq!(daemon.core().ends_now(), None);
        daemon.core().ending = true;
        assert!(daemon.resume().is_err());
    }

    #[test]
    fn a_forced_stop_puts_the_running_task_back_first() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let mut child = busy(&home, &daemon);
        change(&daemon, 1, |task| {
            task.spec.env = Some(BTreeMap::from([("NAME".into(), "value".into())]));
            task.spec.priority = Priority::Low;
            task.started_ms = Some(now_ms());
        });
        daemon.core().seen.late.insert(1);
        let events = daemon.subscribe(None);

        drop(daemon.stop(Stopping::Stop, true, false));
        assert!(until(|| child.try_wait().unwrap().is_some()));
        assert_eq!(heard(&events), [(Kind::Interrupted, Some(1))]);
        let saved = daemon.store.load_task(1).unwrap();
        assert_eq!((saved.state, saved.first), (State::Queued, true));
        assert_eq!(saved.started_ms, None);
        assert!(saved.spec.env.is_some() && saved.note.is_some());
        assert!(daemon.core().seen.late.is_empty());
        assert_eq!([state(&daemon, 2), state(&daemon, 3)], [State::Queued; 2]);
        assert_eq!(daemon.core().waiting(&Config::default()), [1, 2, 3]);

        daemon.core().running.clear();
        daemon.core().stopping = None;
        assert_eq!(daemon.take_next().unwrap().0, 1);
        let again = daemon.store.load_task(1).unwrap();
        assert_eq!((again.first, again.note), (false, None));
    }

    #[test]
    fn a_forced_stop_leaves_a_task_that_is_ending_anyway() {
        let _limit = crate::testing::time_limit();
        for ended in [false, true] {
            let home = Home::new();
            let daemon = home.daemon();
            add(&daemon, 1, State::Running, home.spec("a"));
            let child = occupy(&home, &daemon, 1);
            {
                let mut core = daemon.core();
                let running = core.running.get_mut(&1).unwrap();
                running.ended = ended;
                running.cancelled = !ended;
            }
            drop(daemon.stop(Stopping::Stop, true, false));
            assert_eq!(state(&daemon, 1), State::Running);
            end(&daemon, 1, child);
        }
    }

    #[test]
    fn a_forced_stop_puts_back_a_task_that_is_starting() {
        let home = Home::new();
        let daemon = home.daemon();
        add(&daemon, 1, State::Queued, home.spec("a"));
        daemon.take_next().unwrap();
        drop(daemon.stop(Stopping::Stop, true, false));
        assert_eq!(state(&daemon, 1), State::Queued);

        add(&daemon, 2, State::Running, home.spec("b"));
        daemon.core().starting = Some(2);
        daemon.core().cancel_early.insert(2);
        drop(daemon.stop(Stopping::Stop, true, false));
        assert_eq!(state(&daemon, 2), State::Running);
    }

    /// Runs a task to its end, with `meanwhile` done once its process is there.
    fn run_while(daemon: &Arc<Daemon>, meanwhile: impl FnOnce(&Daemon)) -> u64 {
        let (id, spec) = daemon.take_next().unwrap();
        let running = daemon.clone();
        let run = std::thread::spawn(move || running.run(id, spec));
        assert!(until(|| daemon.core().running.contains_key(&id)));
        meanwhile(daemon);
        run.join().unwrap();
        id
    }

    #[test]
    fn only_a_task_that_was_put_back_leaves_no_record() {
        let _limit = crate::testing::time_limit();
        // Whether it is killed, and whether it is removed with that.
        for (force, clear) in [(false, false), (true, false), (true, true)] {
            let home = Home::new();
            let daemon = home.daemon();
            daemon
                .submit(home.spec(&sleep(if force { 30 } else { 1 })))
                .unwrap();
            let id = run_while(&daemon, |daemon| {
                if force {
                    drop(daemon.stop(Stopping::Stop, force, clear));
                }
            });
            let kept = daemon.store.load_processes(id);
            assert_eq!(kept.is_some(), !force || clear);
            assert_eq!(daemon.store.load_usage(id).is_some(), !force || clear);
            // What rtq killed is not said to be left running. A task that ends
            // by itself may leave something behind.
            let kept = kept.filter(|_| force);
            assert!(kept.is_none_or(|tree| tree.processes.iter().all(|p| !p.left_running)));
        }
    }

    #[test]
    fn a_task_that_a_forced_stop_meets_while_it_starts_is_killed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        daemon.submit(home.spec(&sleep(30))).unwrap();
        let (id, spec) = daemon.take_next().unwrap();
        drop(daemon.stop(Stopping::Stop, true, false));
        let started = Instant::now();
        daemon.run(id, spec);
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(state(&daemon, id), State::Queued);
    }

    #[test]
    fn a_clearing_stop_removes_what_waits_and_no_more() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let daemon = home.daemon();
        let mut child = busy(&home, &daemon);
        let events = daemon.subscribe(None);

        drop(daemon.stop(Stopping::Stop, false, true));
        assert_eq!(
            heard(&events),
            [
                (Kind::Cancelled, Some(2)),
                (Kind::Cancelled, Some(3)),
                (Kind::StopPending, None)
            ]
        );
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(state(&daemon, 1), State::Running);
        let removed = daemon.store.load_task(2).unwrap();
        assert_eq!(removed.state, State::Cancelled);
        assert!(removed.note.unwrap().contains("--clear"));

        // With `force` as well nothing is left.
        drop(daemon.stop(Stopping::Stop, true, true));
        assert_eq!(state(&daemon, 1), State::Cancelled);
        assert_eq!(
            heard(&events),
            [
                (Kind::Interrupted, Some(1)),
                (Kind::Cancelled, Some(1)),
                (Kind::QueueEmpty, None)
            ]
        );
        end(&daemon, 1, child);
    }

    #[test]
    fn the_scheduler_runs_what_is_added_and_rests_when_there_is_nothing() {
        let home = Home::new();
        let daemon = home.daemon();
        let scheduler = daemon.clone();
        std::thread::spawn(move || scheduler.schedule());
        std::thread::sleep(Duration::from_millis(200));
        // Looking for work reads the settings, so at rest they are not read.
        home.config("web_port = 1234");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(daemon.last_config.lock().unwrap().web_port, 7878);

        let id = daemon.submit(home.spec("exit 0")).unwrap();
        assert!(until(|| state(&daemon, id) == State::Succeeded));
    }

    #[test]
    fn requests_are_answered_and_events_passed_on() {
        let home = Home::new();
        let daemon = home.daemon();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let info = DaemonInfo {
            pid: std::process::id(),
            port: listener.local_addr().unwrap().port(),
            web_port: 0,
            in_use: BTreeMap::new(),
            config_version: store::CONFIG_VERSION,
            token: "token".into(),
            version: String::new(),
        };
        let server = daemon.clone();
        std::thread::spawn(move || serve(server, listener, "token".into()));
        assert!(matches!(ipc::call(&info, Request::Ping), Ok(Response::Ok)));

        // These tasks are only in memory. The files cannot answer either search.
        for (id, line) in [(1, "lint"), (2, "build"), (3, "lint")] {
            let task = Task::new(id, home.spec(line));
            daemon.core().tasks.insert(id, task);
        }
        for (typed, regex, limit, expected) in
            [("lint", false, 1, vec![3]), ("^bu.ld$", true, 5, vec![2])]
        {
            let request = Request::Search {
                typed: typed.into(),
                regex,
                limit,
            };
            let answer = ipc::call(&info, request).unwrap();
            assert!(matches!(answer, Response::Matches(ids) if ids == expected));
        }

        let mut lines = ipc::listen(&info, None).unwrap();
        daemon.events.send(Event::new(Kind::Reordered));
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        assert!(line.contains("reordered"), "{line}");
        // Returns once the listener has been told the end.
        let closed = Instant::now();
        daemon.events.close(Duration::from_secs(5));
        assert!(closed.elapsed() < Duration::from_secs(4));
        line.clear();
        assert_eq!(lines.read_line(&mut line).unwrap(), 0);
    }

    #[test]
    fn a_listener_that_cannot_be_answered_is_let_go_at_once() {
        let home = Home::new();
        let daemon = home.daemon();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _caller = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let (returned, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            stream_events(&daemon, &stream, None);
            returned.send(())
        });
        assert!(wait.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn a_panic_is_written_to_the_log() {
        let home = Home::new();
        log_panics(&home.store());
        let panicked = std::thread::spawn(|| panic!("on purpose")).join();
        assert!(panicked.is_err());
        let log = log_of(&home.daemon());
        assert!(log.contains("rtq panicked at "), "{log}");
        assert!(!log.contains("on purpose"), "{log}");
    }

    /// Runs in a process of its own, so that what it prints can be read.
    #[test]
    fn printing_helper() {
        if let Some(dir) = std::env::var_os("RTQ_TEST_LOG") {
            let journal = Journal::new(dir.into());
            let limits = Config::default().log_limits();
            write_log(&journal, Level::Info, "kept quiet", limits);
            write_log(&journal, Level::Warning, "said aloud", limits);
        }
    }

    #[test]
    fn only_what_went_wrong_is_printed() {
        let home = Home::new();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon::tests::printing_helper", "--nocapture"])
            .env("RTQ_TEST_LOG", &home.0)
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stderr);
        assert!(printed.contains("rtq: said aloud"), "{printed}");
        assert!(!printed.contains("kept quiet"), "{printed}");
    }

    /// Runs in a process of its own, as it closes the handles of the process.
    #[test]
    fn detached_helper() {
        if std::env::var_os("RTQ_TEST_DETACHED").is_some() {
            detached();
            let _ = writeln!(std::io::stdout(), "still heard");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_detached_process_prints_nothing() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon::tests::detached_helper", "--nocapture"])
            .env("RTQ_TEST_DETACHED", "1")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(printed.contains("running 1 test"), "{printed}");
        assert!(!printed.contains("still heard"), "{printed}");
    }

    fn no_web(_: Arc<Daemon>, port: u16) -> Result<u16> {
        Ok(port)
    }

    #[test]
    fn starting_takes_up_what_was_left() {
        let home = Home::new();
        let store = home.store();
        let mut cut_off = Task::new(1, home.spec("a"));
        cut_off.state = State::Running;
        store.save_task(&cut_off).unwrap();
        store
            .save_task(&Task::new(2, after(home.spec("b"), 1)))
            .unwrap();

        let (daemon, _, _) = start_daemon(store, false, no_web).unwrap();
        assert_eq!(state(&daemon, 1), State::Interrupted);
        assert_eq!(state(&daemon, 2), State::Cancelled);
        assert_eq!(daemon.core().next_id, 3);
        let kinds: Vec<Kind> = heard(&daemon.subscribe(Some(0)))
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();
        for kind in [Kind::RtqStarted, Kind::Interrupted, Kind::QueueEmpty] {
            assert!(kinds.contains(&kind), "{kinds:?}");
        }
        assert!(daemon.store.daemon_file().exists());
    }

    #[test]
    fn a_new_rtq_changes_no_task_file_until_it_is_confirmed() {
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        let store = home.store();
        let mut cut_off = Task::new(1, home.spec("a"));
        cut_off.state = State::Running;
        store.save_task(&cut_off).unwrap();
        update::record(&store, now_ms()).unwrap();

        let (daemon, _, _) = start_daemon(store, true, no_web).unwrap();
        assert_eq!(state(&daemon, 1), State::Interrupted);
        let saved = || daemon.store.load_task(1).unwrap().state;
        assert_eq!(saved(), State::Running);
        update::remove(&daemon.store).unwrap();
        assert!(until(|| saved() == State::Interrupted));
    }

    #[test]
    fn why_a_task_is_not_there_is_passed_on() {
        let daemon = Home::new();
        let daemon = daemon.daemon();
        assert_eq!(daemon.no_task(7), "there is no task 7");
    }

    #[test]
    fn starting_says_the_queue_is_empty_only_after_cutting_tasks_off() {
        for waiting in [false, true] {
            let home = Home::new();
            let store = home.store();
            if waiting {
                let mut cut_off = Task::new(1, home.spec("a"));
                cut_off.state = State::Running;
                store.save_task(&cut_off).unwrap();
                store
                    .save_task(&Task::new(2, home.spec(&sleep(1))))
                    .unwrap();
            }
            let (daemon, _, _) = start_daemon(store, false, no_web).unwrap();
            let heard = heard(&daemon.subscribe(Some(0)));
            assert!(!heard.contains(&(Kind::QueueEmpty, None)), "{heard:?}");
            if waiting {
                assert!(until(|| state(&daemon, 2) == State::Succeeded));
            }
        }
    }

    #[test]
    fn a_new_rtq_waits_only_when_it_takes_over_and_not_for_ever() {
        let most = TAKE_OVER_WAIT;
        assert!(gives_up(false, Duration::ZERO));
        assert!(!gives_up(true, Duration::ZERO));
        assert!(!gives_up(true, most));
        assert!(gives_up(true, most + Duration::from_millis(1)));
    }

    #[test]
    fn only_one_rtq_runs_a_queue() {
        let home = Home::new();
        let lock = File::create(home.store().daemon_lock()).unwrap();
        lock.try_lock().unwrap();
        // On a thread of its own, so that one that waits for ever fails the test.
        let (answer, answered) = std::sync::mpsc::channel();
        let store = home.store();
        std::thread::spawn(move || {
            answer.send(run(store, false, false, no_web, |_, _| {}).unwrap())
        });
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(false));
    }

    #[test]
    fn rtq_does_not_start_during_an_update() {
        // One that starts all the same serves for ever.
        let _limit = crate::testing::time_limit();
        let home = Home::new();
        update::record(&home.store(), now_ms()).unwrap();
        let error = run(home.store(), false, false, no_web, |_, _| {}).unwrap_err();
        assert_eq!(error.to_string(), update::NOT_STARTED);
        assert!(!home.store().daemon_file().exists());
    }

    #[test]
    fn a_restart_during_an_update_only_stops() {
        let home = Home::new();
        let daemon = home.daemon();
        update::record(&home.store(), now_ms()).unwrap();
        let answering = daemon.stop(Stopping::Restart, false, false);
        assert_eq!(daemon.core().stopping, Some(Stopping::Stop));
        drop(answering);
    }

    #[test]
    fn rtq_is_kept_from_ending_while_an_answer_is_held() {
        let home = Home::new();
        let daemon = home.daemon();
        let (first, second) = (daemon.hold(), daemon.hold());
        assert_eq!(daemon.core().unanswered, 2);
        drop((first, second));
        assert_eq!(daemon.core().unanswered, 0);
    }

    #[test]
    fn an_ending_rtq_takes_no_task() {
        let home = Home::new();
        let daemon = home.daemon();
        daemon.core().ending = true;
        let error = daemon.submit(Spec::default()).unwrap_err();
        assert_eq!(error.to_string(), ipc::ENDING);
        assert!(home.store().load_tasks().is_empty());
    }

    #[test]
    fn rtq_takes_over_once_the_other_is_gone() {
        let home = Home::new();
        let lock = File::create(home.store().daemon_lock()).unwrap();
        lock.try_lock().unwrap();
        let (serving, served) = std::sync::mpsc::channel();
        let store = home.store();
        // It serves until the tests end.
        std::thread::spawn(move || {
            run(store, true, false, no_web, move |_, _| {
                let _ = serving.send(());
            })
        });
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
        assert!(served.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    /// The waiting tasks, as an rtq that reads the folder anew orders them.
    pub(super) fn restarted(old: Daemon) -> Vec<u64> {
        let config = old.settings().0;
        let fresh = daemon_in(&old.store.home);
        {
            let mut core = fresh.core();
            for task in old.store.load_tasks() {
                core.tasks.insert(task.id, task);
            }
            assert_eq!(end_blocked(&mut core.tasks), Vec::<u64>::new());
        }
        fresh.core().waiting(&config)
    }

    /// A daemon on the folder `home`, without its threads and its port.
    pub(super) fn daemon_in(home: &std::path::Path) -> Daemon {
        Daemon {
            journal: Journal::new(home.join("logs")),
            store: Store {
                home: home.to_path_buf(),
            },
            in_use: BTreeMap::new(),
            last_config: Mutex::default(),
            core: Mutex::new(Core {
                tasks: BTreeMap::new(),
                history: History::default(),
                parts: History::default(),
                sizes: BTreeMap::new(),
                kept: BTreeMap::new(),
                next_id: 1,
                running: BTreeMap::new(),
                cancel_early: BTreeSet::new(),
                starting: None,
                stopping: None,
                unanswered: 0,
                ending: false,
                unconfirmed: false,
                unsaved: Vec::new(),
                seen: Seen::default(),
            }),
            changed: Condvar::new(),
            events: Events::default(),
        }
    }

    #[test]
    fn the_script_of_an_estimator_is_copied_before_it_runs() {
        let _limit = crate::testing::time_limit();
        let home = std::env::temp_dir().join(format!("rtq-estimator-copy-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        // It removes what it calls, so only an earlier copy can have it. The
        // folder is named, as a shell may be set not to look there.
        let (name, inner, text, line) = if cfg!(windows) {
            (
                "estimate.cmd",
                "inner.cmd",
                "@call .\\inner.cmd\n@del inner.cmd\n@echo 90\n",
                "call .\\estimate.cmd",
            )
        } else {
            (
                "estimate.sh",
                "inner.sh",
                "sh ./inner.sh\nrm inner.sh\necho 90\n",
                "sh estimate.sh",
            )
        };
        std::fs::write(home.join(name), text).unwrap();
        // Prints nothing, so that the answer stays a number.
        std::fs::write(home.join(inner), "\n").unwrap();
        let daemon = daemon_in(&home);
        let mut spec = Spec {
            command: vec!["true".into()],
            cwd: home.display().to_string(),
            estimator_shell: Some(line.into()),
            env: Some(std::env::vars().collect()),
            ..Spec::default()
        };
        crate::client::ask_estimator(&mut spec);
        assert_eq!(spec.estimator_secs, Some(90));
        assert!(!home.join(inner).exists());

        let id = daemon.submit(spec).unwrap();
        std::fs::remove_file(home.join(name)).unwrap();
        let kept = daemon.estimator_script(id).unwrap();
        let in_task = daemon.core().tasks[&id].spec.estimator_script.is_some();
        let of_command = daemon.script(id);
        let _ = std::fs::remove_dir_all(&home);

        assert_eq!(kept.text.as_deref(), Some(text));
        assert!(!kept.as_now);
        assert_eq!(kept.calls[0].text.as_deref(), Some("\n"));
        assert!(!kept.calls[0].as_now);
        // Kept apart: not in the queue, and not taken for the task's script.
        assert!(!in_task);
        assert_eq!(of_command, None);
    }

    #[test]
    fn a_cancel_while_the_task_starts_is_not_lost() {
        let _limit = crate::testing::time_limit();
        let home = std::env::temp_dir().join(format!("rtq-early-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let daemon = daemon_in(&home);
        let sleep = if cfg!(windows) {
            "ping -n 31 127.0.0.1 >nul"
        } else {
            "sleep 30"
        };
        let id = daemon
            .submit(Spec {
                command: vec![sleep.into()],
                shell: true,
                cwd: home.display().to_string(),
                ..Spec::default()
            })
            .unwrap();

        // Marked as running, but no process is there to end yet.
        let (_, spec) = daemon.take_next().unwrap();
        daemon.cancel(id).unwrap();
        let started = Instant::now();
        daemon.run(id, spec);
        assert!(started.elapsed() < Duration::from_secs(15));

        let state = daemon.core().tasks[&id].state;
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(state, State::Cancelled);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::{Index, select};
    use proptest::strategy::Union;
    use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

    use super::*;
    use crate::model::Priority;
    use crate::testing::Folder;

    /// What the queue should hold after any row of steps, worked out apart
    /// from the daemon.
    #[derive(Clone, Debug)]
    struct Model(BTreeMap<u64, Expected>);

    #[derive(Clone, Debug)]
    struct Expected {
        state: State,
        priority: Priority,
        after: Option<u64>,
    }

    /// A step names a task by its place among those added, not by its id: the
    /// ids move when shrinking takes an earlier step away.
    #[derive(Clone, Debug)]
    enum Step {
        Add {
            priority: Priority,
            after: Option<Index>,
        },
        Cancel(Index),
        Take,
        End {
            passed: bool,
        },
    }

    impl Model {
        /// The id of the task that a step means. There must be one.
        fn id(&self, place: Index) -> u64 {
            place.index(self.0.len()) as u64 + 1
        }

        fn running(&self) -> Option<u64> {
            let mut tasks = self.0.iter();
            tasks.find_map(|(&id, t)| (t.state == State::Running).then_some(id))
        }

        /// The queued task that is to start next. One that waits for a queued
        /// task goes behind it.
        fn next(&self) -> Option<u64> {
            let queued = |id| self.0[&id].state == State::Queued;
            let free = self
                .0
                .iter()
                .filter(|(_, t)| t.state == State::Queued && !t.after.is_some_and(queued));
            free.min_by_key(|&(&id, t)| (t.priority, id))
                .map(|(&id, _)| id)
        }

        /// Cancels what waits for a task that ended without success.
        fn end_blocked(&mut self) {
            // A task only waits for an older one, so one pass in the order of
            // the ids is enough.
            let ids: Vec<u64> = self.0.keys().copied().collect();
            for id in ids {
                let lost = self.0[&id].after.is_some_and(|after| {
                    matches!(self.0[&after].state, State::Failed | State::Cancelled)
                });
                if lost && self.0[&id].state == State::Queued {
                    self.0.get_mut(&id).unwrap().state = State::Cancelled;
                }
            }
        }
    }

    impl ReferenceStateMachine for Model {
        type State = Model;
        type Transition = Step;

        fn init_state() -> BoxedStrategy<Model> {
            Just(Model(BTreeMap::new())).boxed()
        }

        fn transitions(model: &Model) -> BoxedStrategy<Step> {
            let priority = select(&[Priority::Normal, Priority::Low][..]);
            let after = prop::option::of(any::<Index>());
            let add = (priority, after).prop_map(|(priority, after)| Step::Add { priority, after });
            let mut steps = vec![add.boxed(), Just(Step::Take).boxed()];
            if !model.0.is_empty() {
                steps.push(any::<Index>().prop_map(Step::Cancel).boxed());
            }
            if model.running().is_some() {
                steps.push(
                    any::<bool>()
                        .prop_map(|passed| Step::End { passed })
                        .boxed(),
                );
            }
            Union::new(steps).boxed()
        }

        /// Also asked while shrinking, which takes steps away from under the
        /// later ones.
        fn preconditions(model: &Model, step: &Step) -> bool {
            match *step {
                Step::Add { .. } => true,
                // Stopping a running task takes its process.
                Step::Cancel(place) => {
                    !model.0.is_empty() && model.running() != Some(model.id(place))
                }
                // The scheduler takes no task while one runs.
                Step::Take => model.running().is_none(),
                Step::End { .. } => model.running().is_some(),
            }
        }

        fn apply(mut model: Model, step: &Step) -> Model {
            match *step {
                Step::Add { priority, after } => {
                    let id = model.0.len() as u64 + 1;
                    let task = Expected {
                        state: State::Queued,
                        priority,
                        after: after
                            .filter(|_| !model.0.is_empty())
                            .map(|place| model.id(place)),
                    };
                    model.0.insert(id, task);
                }
                Step::Cancel(place) => {
                    let id = model.id(place);
                    let task = model.0.get_mut(&id).unwrap();
                    if task.state == State::Queued {
                        task.state = State::Cancelled;
                    }
                }
                Step::Take => {
                    if let Some(id) = model.next() {
                        model.0.get_mut(&id).unwrap().state = State::Running;
                    }
                }
                Step::End { passed } => {
                    let id = model.running().unwrap();
                    let state = if passed {
                        State::Succeeded
                    } else {
                        State::Failed
                    };
                    model.0.get_mut(&id).unwrap().state = state;
                }
            }
            model.end_blocked();
            model
        }
    }

    /// The daemon without its scheduler, so that no step starts a process.
    struct Queue;

    impl StateMachineTest for Queue {
        type SystemUnderTest = (Daemon, Folder);
        type Reference = Model;

        fn init_test(_: &Model) -> (Daemon, Folder) {
            let home = Folder::new();
            home.write("config.toml", "order = \"fifo\"\n");
            (tests::daemon_in(home.path()), home)
        }

        fn apply((daemon, home): (Daemon, Folder), model: &Model, step: Step) -> (Daemon, Folder) {
            match step {
                Step::Add { priority, .. } => {
                    // The model has added it already, and knows what it
                    // waits for.
                    let after = model.0.values().next_back().unwrap().after;
                    let spec = Spec {
                        command: vec!["true".into()],
                        cwd: home.path().display().to_string(),
                        priority,
                        after,
                        ..Spec::default()
                    };
                    daemon.submit(spec).unwrap();
                }
                Step::Cancel(place) => {
                    daemon.cancel(model.id(place)).unwrap();
                }
                Step::Take => {
                    let taken = daemon.take_next().map(|(id, _)| id);
                    assert_eq!(taken, model.running());
                }
                Step::End { passed } => {
                    let id = daemon.core().starting.unwrap();
                    let (state, code) = if passed {
                        (State::Succeeded, 0)
                    } else {
                        (State::Failed, 1)
                    };
                    daemon.complete(id, state, Some(code), None);
                }
            }
            (daemon, home)
        }

        fn check_invariants((daemon, _): &(Daemon, Folder), model: &Model) {
            let states: Vec<(u64, State)> = {
                let core = daemon.core();
                core.tasks.values().map(|t| (t.id, t.state)).collect()
            };
            let expected: Vec<(u64, State)> =
                model.0.iter().map(|(&id, t)| (id, t.state)).collect();
            assert_eq!(states, expected);
            for (id, state) in expected {
                assert_eq!(daemon.store.load_task(id).unwrap().state, state);
            }
        }
    }

    prop_state_machine! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever is added, cancelled, started and ended, and in whatever
        /// order, the queue and its files hold what the model does.
        #[test]
        fn the_queue_follows_the_model(sequential 1..30 => Queue);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn cached_search_matches_a_fresh_read_as_the_queue_changes(
            word in "[a-z]{5,10}",
            regex in any::<bool>(),
            limit in 0usize..5,
        ) {
            tests::check_cached_search(&word, regex, limit);
        }
    }

    proptest! {
        // Each case starts a process.
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Whatever way a line names a script, the task keeps what was in it
        /// when it was added.
        #[test]
        fn the_script_that_a_line_names_is_kept_with_its_task(
            (before, after) in select(if cfg!(windows) {
                // The folder is named, as a shell may be set not to look there.
                &[("", ""), ("call ", ""), ("cmd /c ", " --fast"), ("", " a b")][..]
            } else {
                &[("sh ", ""), ("sh ", " a b"), (". ", ""), ("sh -e ", " --fast")][..]
            }),
            stem in "[a-z]{1,8}( [a-z]{1,8})?",
            secs in 0..100_000u64,
            there in any::<bool>(),
        ) {
            let home = std::env::temp_dir()
                .join(format!("rtq-test-estimator-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let extension = if cfg!(windows) { "cmd" } else { "sh" };
            let name = format!("{stem}.{extension}");
            let text = if cfg!(windows) {
                format!("@echo {secs}\n")
            } else {
                format!("echo {secs}\n")
            };
            if there {
                std::fs::write(home.join(&name), &text).unwrap();
            }
            // Quoted, as the name may hold a space.
            let folder = if cfg!(windows) { ".\\" } else { "./" };
            let line = format!("{before}\"{folder}{name}\"{after}");

            let daemon = tests::daemon_in(&home);
            let mut spec = Spec {
                command: vec!["true".into()],
                cwd: home.display().to_string(),
                estimator_shell: Some(line),
                env: Some(std::env::vars().collect()),
                ..Spec::default()
            };
            crate::client::ask_estimator(&mut spec);
            let answer = spec.estimator_secs;
            let id = daemon.submit(spec).unwrap();
            let _ = std::fs::remove_file(home.join(&name));
            let kept = daemon.estimator_script(id);
            let _ = std::fs::remove_dir_all(&home);

            let kept = kept.expect("the line names a script");
            prop_assert!(kept.path.ends_with(&name), "{}", kept.path);
            prop_assert!(!kept.as_now);
            prop_assert_eq!(answer, there.then_some(secs));
            prop_assert_eq!(kept.text, there.then_some(text));
            prop_assert_eq!(kept.note.is_some(), !there);
        }
    }

    proptest! {
        // Each case starts up to five processes.
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// Whatever the number of runs and however many of them pass, the task
        /// has run that often, counts them, and fails if one of them did.
        #[test]
        fn a_repeated_task_counts_its_runs(
            (times, passes) in (1..=5u32).prop_flat_map(|times| (Just(times), 0..=times)),
        ) {
            let _limit = crate::testing::time_limit();
            let home = std::env::temp_dir()
                .join(format!("rtq-test-repeat-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            // Each run that passes takes the next folder that is not there yet.
            let mut line: String = (0..passes).map(|n| format!("mkdir run{n} || ")).collect();
            line.push_str("exit 3");

            let daemon = tests::daemon_in(&home);
            let spec = Spec {
                command: vec![line],
                shell: true,
                cwd: home.display().to_string(),
                repeat: Some(times),
                ..Spec::default()
            };
            let id = daemon.submit(spec).unwrap();
            let (_, spec) = daemon.take_next().unwrap();
            daemon.run(id, spec);
            let task = daemon.core().tasks[&id].clone();
            let log = std::fs::read_to_string(daemon.store.log_path(id)).unwrap();
            let _ = std::fs::remove_dir_all(&home);

            let all = passes == times;
            prop_assert_eq!(task.state, if all { State::Succeeded } else { State::Failed });
            prop_assert_eq!(task.exit_code, Some(if all { 0 } else { 3 }));
            prop_assert_eq!(task.note, Some(format!("{passes} of {times} runs passed")));
            for run in 1..=times {
                prop_assert!(log.contains(&format!("rtq: run {run} of {times}")), "{}", log);
                let failed = format!("rtq: run {run} of {times} failed (exit 3)");
                prop_assert_eq!(log.contains(&failed), run > passes, "{}", log);
            }
        }
    }

    /// A task of the queue that a stop meets: the task it waits for, as a
    /// place in the list, and whether it is a low one.
    fn queue() -> impl Strategy<Value = Vec<(Option<prop::sample::Index>, bool)>> {
        let waits = prop::option::of(any::<prop::sample::Index>());
        prop::collection::vec((waits, any::<bool>()), 1..7)
    }

    proptest! {
        // Each case writes a queue and starts a process.
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Whatever waits, a stop interrupts nothing by itself and starts
        /// nothing. Without `clear` every task is still there afterwards, in
        /// the same order, and with `force` the killed one comes first.
        #[test]
        fn a_stop_keeps_the_queue_unless_told_to_clear_it(
            queue in queue(),
            force in any::<bool>(),
            clear in any::<bool>(),
        ) {
            let _limit = crate::testing::time_limit();
            let home = std::env::temp_dir()
                .join(format!("rtq-test-stop-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("config.toml"), "order = \"fifo\"\nweb_port = 0\n").unwrap();
            let daemon = tests::daemon_in(&home);
            let line = if cfg!(windows) { "ping -n 31 127.0.0.1 >nul" } else { "sleep 30" };
            let spec = |after, low| Spec {
                command: vec![line.into()],
                shell: true,
                cwd: home.display().to_string(),
                env: Some(std::env::vars().collect()),
                priority: if low { Priority::Low } else { Priority::Normal },
                after,
                ..Spec::default()
            };
            let running = daemon.submit(spec(None, false)).unwrap();
            daemon.take_next().unwrap();
            for (after, low) in &queue {
                // Any of the earlier tasks, the running one among them.
                let next = daemon.core().next_id;
                let after = after.map(|i| 1 + i.index(next as usize - 1) as u64);
                daemon.submit(spec(after, *low)).unwrap();
            }
            let config = daemon.settings().0;
            let waiting = daemon.core().waiting(&config);
            let log = home.join("running.log");
            let (mut child, tree) = start(&spec(None, false), &log).unwrap();
            daemon.core().starting = None;
            daemon.core().running.insert(running, Running {
                tree: Arc::new(tree),
                cancelled: false,
                ended: false,
                processes: Arc::new(Mutex::new(Tracker::new(&Spec::default()))),
                usage: Arc::new(Mutex::new(Usage::new())),
            });

            drop(daemon.stop(Stopping::Stop, force, clear));

            let started = daemon.take_next();
            let killed = if force {
                child.wait().unwrap();
                true
            } else {
                let ran_on = child.try_wait().unwrap().is_none();
                daemon.core().running[&running].tree.kill();
                child.wait().unwrap();
                !ran_on
            };
            daemon.core().running.clear();
            // As the next rtq reads it.
            let next = tests::restarted(daemon);
            let _ = std::fs::remove_dir_all(&home);

            prop_assert!(started.is_none());
            prop_assert_eq!(killed, force);
            let mut expected = if clear { Vec::new() } else { waiting };
            if force && !clear {
                expected.insert(0, running);
            }
            prop_assert_eq!(next, expected);
        }
    }

    /// Every script of a tree.
    fn all(script: &Script) -> Vec<&Script> {
        let mut scripts = vec![script];
        scripts.extend(script.calls.iter().flat_map(all));
        scripts
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// The graph is where the scripts of a task are read, so it has a box
        /// for each, also for one that stands alone, and each box leads to the
        /// text of its script or to why there is none.
        #[test]
        fn every_script_of_a_task_is_read_from_its_graph(
            lines in proptest::collection::vec(
                select(&["echo text", "rem note", "# note", "tool --flag", ""][..]),
                0..4,
            ),
            // What the script calls, if anything, and what is in that file.
            called in prop_oneof![
                Just(None),
                Just(Some(None)),
                Just(Some(Some("echo called"))),
                Just(Some(Some("\0"))),
            ],
            there in any::<bool>(),
            state in select(&[State::Queued, State::Succeeded][..]),
        ) {
            let folder = std::env::temp_dir()
                .join(format!("rtq-test-boxes-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            let home = folder.join("home");
            std::fs::create_dir_all(&home).unwrap();
            let (name, line, call) = if cfg!(windows) {
                ("job.cmd", r".\job.cmd", r"call .\other.cmd")
            } else {
                ("job.sh", "sh job.sh", "sh other.sh")
            };
            let other = if cfg!(windows) { "other.cmd" } else { "other.sh" };
            let mut text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            if let Some(content) = called {
                text.push_str(call);
                if let Some(content) = content {
                    std::fs::write(folder.join(other), content).unwrap();
                }
            }
            if there {
                std::fs::write(folder.join(name), text).unwrap();
            }
            let spec = |line: &str| Spec {
                command: vec![line.into()],
                shell: true,
                cwd: folder.display().to_string(),
                ..Spec::default()
            };
            let daemon = tests::daemon_in(&home);
            for (id, line) in [(1, line), (2, "echo no script")] {
                let mut task = Task::new(id, spec(line));
                task.state = state;
                daemon.core().tasks.insert(id, task);
            }
            let graph = daemon.graph(1);
            let script = daemon.script_run(1);
            let none = daemon.graph(2);
            let _ = std::fs::remove_dir_all(&folder);

            // With no script, the command is the one box.
            prop_assert!(none.is_some_and(|g| g.chain && g.programs.len() == 1));
            // A script that is gone when the task has ended still has its box.
            prop_assert!(graph.is_some() && script.is_some());
            let (graph, script) = (graph.unwrap(), script.unwrap());
            let scripts = all(&script);
            for one in &scripts {
                prop_assert!(one.text.is_some() || one.note.is_some(), "{}", one.path);
                prop_assert!(graph.nodes.iter().any(|n| n.path == one.path), "no box for {}", one.path);
            }
            for node in &graph.nodes {
                prop_assert!(scripts.iter().any(|s| s.path == node.path), "no script of {}", node.path);
            }
        }
    }
}
