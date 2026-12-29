//! The background process. It owns the queue and runs one task at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::client;
use crate::compare::{self, Comparison};
use crate::deny::Refusal;
use crate::estimate;
use crate::events::{Event, Events, Kind, Next, Subscription};
use crate::graph::{self, Graph};
use crate::ipc::{self, Request, Response};
use crate::journal::{self, Chunk, Cursor, Journal, Level};
use crate::launch;
use crate::lookup::FileCopy;
use crate::model::{OwnEstimates, Spec, State, Task, now_ms};
use crate::processes::{Tracker, Tree};
use crate::sched::{self, Snapshot};
use crate::script::{self, Script};
use crate::store::{self, Config, DaemonInfo, History, Store, write_replace};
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

struct Running {
    tree: Arc<ProcessTree>,
    cancelled: bool,
    processes: Arc<Mutex<Tracker>>,
    usage: Arc<Mutex<Usage>>,
}

/// Looks once at the processes of a task.
fn look(tree: &ProcessTree, processes: &Mutex<Tracker>) {
    let mut tracker = processes.lock().unwrap_or_else(|e| e.into_inner());
    let found = tree.processes(&tracker.known());
    tracker.update(now_ms(), found, rtq_sys::command_line);
}

/// Records the processes of a task until the tree is woken: each as it is
/// reported to start, and by a look now and then, which also catches what was
/// not reported.
fn watch(tree: &ProcessTree, processes: &Mutex<Tracker>) {
    let tracker = || processes.lock().unwrap_or_else(|e| e.into_inner());
    let mut pause = FIRST_LOOK;
    let mut due = Instant::now();
    loop {
        if Instant::now() >= due {
            look(tree, processes);
            due = Instant::now() + pause;
            pause = (pause * 2).min(LOOK_EVERY);
        }
        match tree.next_change(due.saturating_duration_since(Instant::now())) {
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
    next_id: u64,
    running: BTreeMap<u64, Running>,
    /// Cancelled while their process was being started, so there was nothing
    /// to end yet.
    cancel_early: BTreeSet<u64>,
    /// Marked as running, with its process not yet started.
    starting: Option<u64>,
    stopping: bool,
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
        snapshot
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
        let env_file = spec.env_file.take();
        let refusal = spec.refusal.take();
        let estimator_script = spec.estimator_script.take();
        // Read before the queue is locked, as it may be slow.
        let script = script::read(&spec, false);
        let mut core = self.core();
        if let Some(after) = spec.after
            && !core.tasks.contains_key(&after)
        {
            bail!("there is no task {after} to wait for");
        }
        let mut task = Task::new(core.next_id, spec);
        if let Some(script) = script {
            task.script_estimates = estimate::scripts(&script, &task.spec, &core.parts);
        }
        // The first is the task's own script. Nothing at all is no estimate.
        let sum = task.script_estimates.first().filter(|e| e.ms > 0);
        let secs = |complete: bool| {
            sum.filter(|e| e.complete == complete)
                .map(|e| e.ms.div_ceil(1000))
        };
        task.own_estimates = Some(OwnEstimates {
            estimator_secs: task.spec.estimator_secs.take(),
            history_secs: core.history.estimate(&task.spec.key),
            scripts_secs: secs(true),
            scripts_at_least_secs: secs(false),
        });
        self.store.save_task(&task)?;
        // Only for reading, so the task is added even if this fails.
        if let Some(file) = env_file
            && let Err(e) = self.store.save_env_file(task.id, &file)
        {
            self.warn(&format!(
                "cannot keep the env file of task {}: {e:#}",
                task.id
            ));
        }
        if let Some(script) = estimator_script
            && let Err(e) = self.store.save_estimator_script(task.id, &script)
        {
            self.warn(&format!(
                "cannot keep the estimator script of task {}: {e:#}",
                task.id
            ));
        }
        // Only for reading later, so a task is not turned away over it.
        if let Some(refusal) = refusal
            && let Err(e) = self.store.save_refusal(task.id, &refusal)
        {
            self.warn(&format!(
                "cannot keep the refusal file of task {}: {e:#}",
                task.id
            ));
        }
        core.next_id += 1;
        let id = task.id;
        core.tasks.insert(id, task);
        self.tell(Event::task(Kind::Added, id, State::Queued));
        // What it waits for may have failed before it was added.
        self.end_blocked(&mut core);
        self.changed.notify_all();
        Ok(id)
    }

    fn cancel(&self, id: u64) -> Result<String> {
        let mut core = self.core();
        let core = &mut *core;
        let task = core
            .tasks
            .get_mut(&id)
            .with_context(|| format!("there is no task {id}"))?;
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
        let script = self.script(id)?;
        let processes = self.processes(id);
        Some(graph::build(&script, processes.as_ref(), &task, now_ms()))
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
        let Some(copy) = script::read(spec, false) else {
            return;
        };
        if let Err(e) = self.store.save_script(id, &copy) {
            self.warn(&format!("cannot keep the script of task {id}: {e:#}"));
        }
    }

    /// Keeps how long the scripts and programs of a successful task took.
    fn learn(&self, parts: &mut History, task: &Task) {
        let Some(tree) = self.store.load_processes(task.id) else {
            return;
        };
        let script = self.store.load_script(task.id);
        let learned = estimate::learned(script.as_ref(), &tree, task);
        if let Err(e) = self.store.record_parts(&learned, now_ms()) {
            self.warn(&format!("cannot write history: {e:#}"));
        }
        for (key, value) in learned {
            parts.add(key, value);
        }
    }

    /// Stops the running task and ends this process. Queued tasks stay on disk
    /// and run the next time rtq starts.
    pub fn shutdown(&self) -> ! {
        self.info("rtq is stopping");
        self.events.send(Event::new(Kind::RtqStopping));
        self.stop_tasks();
        self.events.close(LAST_EVENTS);
        std::process::exit(0);
    }

    /// Like `shutdown`, and then another background process takes over. It
    /// waits for this one to be gone, so only one runs at a time.
    pub fn restart(&self) -> ! {
        self.info("rtq is restarting");
        self.events.send(Event::new(Kind::RtqRestarting));
        self.stop_tasks();
        self.events.close(LAST_EVENTS);
        if let Err(e) = client::spawn_daemon(&self.store, &["--take-over"]) {
            self.log(Level::Error, &format!("cannot restart: {e:#}"));
        }
        std::process::exit(0);
    }

    fn stop_tasks(&self) {
        {
            let mut core = self.core();
            core.stopping = true;
            let core = &mut *core;
            for (id, running) in &core.running {
                running.tree.kill();
                self.keep_processes(*id, &running.processes, true);
                self.keep_usage(*id, &running.usage);
            }
            let cut_off: Vec<u64> = core.running.keys().copied().chain(core.starting).collect();
            for id in &cut_off {
                if let Some(task) = core.tasks.get_mut(id) {
                    finish(task, State::Interrupted, None);
                    task.note = Some("rtq was stopped while the task ran".into());
                    self.save(task);
                    self.tell(Event::task(Kind::Interrupted, *id, State::Interrupted));
                }
            }
            self.end_blocked(core);
            if !cut_off.is_empty() && core.is_empty() {
                self.events.send(Event::new(Kind::QueueEmpty));
            }
            let _ = std::fs::remove_file(self.store.daemon_file());
        }
    }

    fn schedule(&self) {
        loop {
            // Wait for work.
            let mut core = self.core();
            while core.stopping || !core.tasks.values().any(|t| t.state == State::Queued) {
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
        if core.stopping {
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
        task.started_ms = Some(now_ms());
        self.save(task);
        self.tell(Event::task(Kind::Started, id, State::Running));
        let spec = task.spec.clone();
        core.starting = Some(id);
        Some((id, spec))
    }

    fn run(&self, id: u64, spec: Spec) {
        self.keep_script(id, &spec);
        let started = start(&spec, self.store.log_path(id).as_path());
        let (mut child, tree) = match started {
            Ok((child, tree)) => (child, Arc::new(tree)),
            Err(e) => {
                // Without the reason, which may name the command. The task has it.
                self.warn(&format!("task {id} could not start"));
                let message = format!("could not start: {e:#}");
                if let Ok(mut log) = File::create(self.store.log_path(id)) {
                    let _ = writeln!(log, "rtq: {message}");
                }
                self.complete(id, State::Failed, None, Some(message));
                return;
            }
        };
        let processes = Arc::new(Mutex::new(Tracker::new(&spec)));
        let usage = Arc::new(Mutex::new(Usage::new()));
        {
            let mut core = self.core();
            // A cancel or shutdown may have arrived while the process started.
            let cancelled = core.cancel_early.remove(&id);
            if cancelled || core.stopping {
                tree.kill();
            }
            core.starting = None;
            core.running.insert(
                id,
                Running {
                    tree: tree.clone(),
                    cancelled,
                    processes: processes.clone(),
                    usage: usage.clone(),
                },
            );
        }
        // On a thread of its own, so that the end of the task is seen at once.
        let watcher = {
            let (tree, processes) = (tree.clone(), processes.clone());
            std::thread::spawn(move || watch(&tree, &processes))
        };
        let (task_ended, ended) = std::sync::mpsc::channel();
        let sampler = {
            let (tree, usage) = (tree.clone(), usage.clone());
            std::thread::spawn(move || usage::measure(&tree, &usage, &ended))
        };
        let status = child.wait();
        drop(task_ended);
        tree.wake();
        let _ = watcher.join();
        let _ = sampler.join();
        // Once more, for what the task leaves behind.
        look(&tree, &processes);
        // What was recorded is saved before the task stops being running, so
        // the page never finds neither.
        let (cancelled, stopping) = {
            let core = self.core();
            let cancelled = core.running.get(&id).is_some_and(|r| r.cancelled);
            (cancelled, core.stopping)
        };
        // When stopping, `stop_tasks` has kept them.
        if !stopping {
            self.keep_processes(id, &processes, cancelled);
            self.keep_usage(id, &usage);
        }
        let running = self.core().running.remove(&id);
        let cancelled = running.is_some_and(|r| r.cancelled);
        if let Ok(tree) = Arc::try_unwrap(tree) {
            tree.release();
        }
        match status {
            Ok(status) => {
                let code = status.code();
                let state = if cancelled {
                    State::Cancelled
                } else if status.success() {
                    State::Succeeded
                } else {
                    State::Failed
                };
                self.complete(id, state, code, None);
            }
            Err(e) => self.complete(id, State::Failed, None, Some(e.to_string())),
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
            let secs = task.run_secs(now_ms()).unwrap_or(0);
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

fn finish(task: &mut Task, state: State, code: Option<i32>) {
    task.state = state;
    task.exit_code = code;
    task.finished_ms = Some(now_ms());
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

pub(crate) fn start(
    spec: &Spec,
    log: &std::path::Path,
) -> Result<(std::process::Child, ProcessTree)> {
    let cwd = std::path::Path::new(&spec.cwd);
    let mut command = launch::command(&spec.command, spec.shell, cwd, spec.env.as_ref())?;
    let out = File::create(log).context("cannot create the log file")?;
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
            let mut shutdown = false;
            let response = match request {
                Request::Events { since_ms } => return stream_events(&daemon, &stream, since_ms),
                Request::Ping => Response::Ok,
                Request::Submit(spec) | Request::SubmitAfter(spec) => daemon
                    .submit(*spec)
                    .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Submitted),
                Request::Cancel(id) => daemon
                    .cancel(id)
                    .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Cancelled),
                Request::Snapshot { id, more, finished } => {
                    let ids: Vec<u64> = id.into_iter().chain(more).collect();
                    Response::Snapshot(Box::new(daemon.snapshot(&ids, finished)))
                }
                Request::Shutdown => {
                    shutdown = true;
                    Response::Ok
                }
            };
            let _ = ipc::reply(&stream, &response);
            if shutdown {
                daemon.shutdown();
            }
        });
    }
}

/// Passes events to one listener until either end goes away.
fn stream_events(daemon: &Daemon, stream: &TcpStream, since_ms: Option<u64>) {
    // Before the answer, so nothing after it is missed.
    let events = daemon.subscribe(since_ms);
    // A listener that stops reading must not keep this thread for good. Each
    // line goes at once: rtq may be about to end.
    if stream.set_write_timeout(Some(STILL_HERE)).is_err()
        || stream.set_nodelay(true).is_err()
        || ipc::reply(stream, &Response::Ok).is_err()
    {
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

/// Runs until stopped. Only one instance per queue runs at a time: returns
/// `false` if another holds the lock, at once, or with `take_over` after giving
/// it some seconds to end.
///
/// `start_web` starts the web page on the wanted port and returns the port it
/// got. `main_thread` gets the main thread, which a tray icon needs; when it
/// returns, the queue carries on without it.
pub fn run(
    store: Store,
    take_over: bool,
    start_web: impl FnOnce(Arc<Daemon>, u16) -> Result<u16>,
    main_thread: impl FnOnce(&Daemon, u16),
) -> Result<bool> {
    let lock = File::create(store.daemon_lock())?;
    let asked = Instant::now();
    while lock.try_lock().is_err() {
        if !take_over || asked.elapsed() > Duration::from_secs(15) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    log_panics(&store);
    // In the background nobody else hears why rtq did not start.
    let logged = Journal::new(store.log_dir());
    let limits = store.config().unwrap_or_default().log_limits();
    let daemon = start_daemon(store, start_web).inspect_err(|e| {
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
    start_web: impl FnOnce(Arc<Daemon>, u16) -> Result<u16>,
) -> Result<(Arc<Daemon>, u16, std::thread::JoinHandle<()>)> {
    let config = store.config()?;
    // Only here, so that a newer command cannot rewrite the file under an older
    // rtq that is running.
    store.migrate_config()?;

    let mut tasks = BTreeMap::new();
    let mut startup = vec![Event::new(Kind::RtqStarted)];
    for mut task in store.load_tasks() {
        // Left over from a run that ended without cleaning up.
        if task.state == State::Running {
            finish(&mut task, State::Interrupted, None);
            task.note = Some("rtq ended while the task ran".into());
            store.save_task(&task)?;
            startup.push(Event::task(Kind::Interrupted, task.id, task.state));
        }
        tasks.insert(task.id, task);
    }
    for id in end_blocked(&mut tasks) {
        store.save_task(&tasks[&id])?;
        startup.push(Event::task(Kind::Cancelled, id, State::Cancelled));
    }
    let mut core = Core {
        history: store.history(),
        parts: store.parts(),
        sizes: BTreeMap::new(),
        next_id: store.last_id() + 1,
        tasks,
        running: BTreeMap::new(),
        cancel_early: BTreeSet::new(),
        starting: None,
        stopping: false,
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
        token: secret.iter().map(|b| format!("{b:02x}")).collect(),
    };
    write_replace(&daemon.store.daemon_file(), &serde_json::to_vec(&info)?)?;
    daemon.info(&format!(
        "rtq started, with its web page on port {web_port}"
    ));

    let server = daemon.clone();
    let token = info.token.clone();
    std::thread::spawn(move || serve(server, listener, token));
    let scheduler = daemon.clone();
    let handle = std::thread::spawn(move || scheduler.schedule());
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
    use super::*;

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
                next_id: 1,
                running: BTreeMap::new(),
                cancel_early: BTreeSet::new(),
                starting: None,
                stopping: false,
                seen: Seen::default(),
            }),
            changed: Condvar::new(),
            events: Events::default(),
        }
    }

    #[test]
    fn the_script_of_an_estimator_is_copied_before_it_runs() {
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
        daemon.run(id, spec);

        let state = daemon.core().tasks[&id].state;
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(state, State::Cancelled);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;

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
}
