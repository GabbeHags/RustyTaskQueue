//! The queue as a value: its tasks by state, and the one run. `apply` is the
//! only way it changes. It reads no clock and does no input or output, but says
//! what is to be done about a change.

use std::collections::{BTreeMap, BTreeSet};

use crate::estimate;
use crate::events::{Event, Kind};
use crate::model::{
    AnyTask, Asked, Finished, Outcome, OwnEstimates, Queued, Running, Staged, State, Stopping,
    Submission, Task,
};
use crate::sched;
use crate::script::Script;
use crate::store::{Config, History};

/// The task that is added under `id`, with what rtq expects of it. `script` is
/// what it runs, as read now.
fn new_task(
    now: u64,
    id: u64,
    submission: Submission,
    script: Option<Script>,
    history: &History,
    parts: &History,
) -> Task<Queued> {
    let mut new = Task::new_at(now, id, submission);
    if let Some(script) = script {
        let task = new.to_task();
        new.script_estimates = estimate::scripts(&script, &task, parts);
        new.program_estimates = estimate::programs(&script, &task, parts);
    }
    // The first is the task's own script. Nothing at all is no estimate.
    let sum = new.script_estimates.first().filter(|e| e.ms > 0);
    let secs = |complete: bool| {
        sum.filter(|e| e.complete == complete)
            .map(|e| e.ms.div_ceil(1000))
    };
    // What rtq knows is of one run. What the submitter or the estimator says is
    // of the whole task.
    let runs = u64::from(new.spec.runs());
    let all = |one: Option<u64>| one.map(|secs| secs.saturating_mul(runs));
    let (scripts_secs, scripts_at_least_secs) = (all(secs(true)), all(secs(false)));
    new.own_estimates = Some(OwnEstimates {
        estimator_secs: new.spec.estimator_secs.take(),
        history_secs: all(history.estimate(&new.spec.key)),
        scripts_secs,
        scripts_at_least_secs,
    });
    new
}

/// Ends a waiting task for `rtq stop --clear`.
fn remove_by_clear(now: u64, task: Task<Queued>) -> Task<Finished> {
    task.cancel(now, Some("removed by `rtq stop --clear`".into()))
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

/// What has become of the task of the run.
enum Held {
    /// It is the one that runs.
    Here {
        /// Boxed, as it is far larger than the rest.
        task: Box<Task<Running>>,
        /// Asked to end, which also holds for a process that is yet to start.
        cancelled: bool,
        /// Listeners were told that it is late.
        late: bool,
    },
    /// A forced stop put the task back in the queue, and its run is still to be
    /// wound down.
    PutBack(u64),
    /// It was put back and then removed from there, so it will not run again
    /// and what it did is recorded.
    Removed(u64),
}

impl Held {
    fn new(task: Task<Running>) -> Held {
        Held::Here {
            task: Box::new(task),
            cancelled: false,
            late: false,
        }
    }

    fn id(&self) -> u64 {
        match self {
            Held::Here { task, .. } => task.id,
            Held::PutBack(id) | Held::Removed(id) => *id,
        }
    }
}

/// How far the process of the run has come.
enum Process<H> {
    /// Marked as running, with its process not yet started.
    Starting,
    Running(H),
    /// The last process has ended by itself, and only the record of it is left
    /// to make.
    LastEnded(H),
}

impl<H> Process<H> {
    fn handle(&self) -> Option<&H> {
        match self {
            Process::Starting => None,
            Process::Running(handle) | Process::LastEnded(handle) => Some(handle),
        }
    }

    /// The one way a process leaves the run, so that none is dropped without
    /// being released.
    fn release(self, effects: &mut Vec<Effect<H>>) {
        match self {
            Process::Starting => {}
            Process::Running(handle) | Process::LastEnded(handle) => {
                effects.push(Effect::Release(handle));
            }
        }
    }
}

/// The one run. There is a place for one, so two tasks cannot run at once.
struct Run<H> {
    task: Held,
    process: Process<H>,
}

/// Where the run stands with its task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// The task runs, and its other runs are still to come.
    Wanted,
    /// The task is to end as cancelled.
    Cancelled,
    PutBack,
    Removed,
}

/// What happens to the queue.
pub(crate) enum Input<'a, H> {
    /// A task that `draft` made.
    Add(Box<Task<Queued>>),
    Cancel(u64),
    /// Take the task that goes next.
    Start(&'a Config),
    /// A process of the run has started. `H` is what ends and watches it.
    Spawned(H),
    /// The last process of the run has ended by itself.
    LastRunEnded,
    /// The run is over.
    Ended(Outcome, Option<String>),
    Stop {
        then: Stopping,
        force: bool,
        clear: bool,
    },
    Resume,
    /// Someone waits for an answer, and rtq is not to end before they have it.
    Hold,
    Answered,
    /// End the process, if nothing keeps it.
    End,
    /// The update that started this program has confirmed it.
    Confirm,
    /// The files of a finished task were deleted.
    Delete(u64),
    /// Look for what no other input brings: a task that got late, or waiting
    /// tasks that changed places.
    Look(&'a Config),
    /// What the run of a successful task taught about its scripts and programs.
    Learned(Vec<(String, u64)>),
    /// The run times were read again.
    History {
        tasks: History,
        parts: History,
    },
}

/// What is to be done about an input, in the order given.
pub(crate) enum Effect<H> {
    Save(Box<Task>),
    /// To listeners and rtq's log.
    Tell(Event),
    /// A line for rtq's log alone.
    Log(String),
    /// What to say to whoever asked.
    Answer(String),
    /// Run this task.
    Start(u64, Box<Submission>),
    /// End the process of the run.
    Kill,
    /// A process that no run has any more.
    Release(H),
    /// Keep the run time of a successful task.
    RecordRun {
        key: String,
        secs: u64,
    },
    /// Learn from what the processes of a successful task did.
    Learn(Box<Task>),
    /// End rtq.
    Exit(Stopping),
}

/// Why an input was turned down. The queue is then as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// rtq is past taking back its end.
    Ending,
    NoTask(u64),
    /// Nothing of a task may be changed before an update confirms this program.
    Unconfirmed,
    /// It means nothing now.
    NotNow,
}

pub(crate) struct Queue<H> {
    // A task is in one of these three, which its type says.
    queued: BTreeMap<u64, Task<Queued>>,
    run: Option<Run<H>>,
    finished: BTreeMap<u64, Task<Finished>>,
    history: History,
    /// Run times of scripts and programs, in milliseconds.
    parts: History,
    next_id: u64,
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
    /// The waiting order that listeners were last told of.
    told: Vec<u64>,
}

impl<H> Queue<H> {
    pub(crate) fn new(history: History, parts: History, next_id: u64) -> Queue<H> {
        Queue {
            queued: BTreeMap::new(),
            run: None,
            finished: BTreeMap::new(),
            history,
            parts,
            next_id,
            stopping: None,
            unanswered: 0,
            ending: false,
            unconfirmed: false,
            unsaved: Vec::new(),
            told: Vec::new(),
        }
    }

    /// The queue of `tasks`, as their files have them, with what is to be done
    /// and said about taking it up. Tasks that were cut off are ended.
    pub(crate) fn take_up(
        now: u64,
        tasks: Vec<Task>,
        mut queue: Queue<H>,
        config: &Config,
        unconfirmed: bool,
    ) -> (Queue<H>, Vec<Effect<H>>) {
        let mut changed = Vec::new();
        let mut startup = vec![told(now, Event::new(Kind::RtqStarted))];
        for task in tasks {
            queue.queued.remove(&task.id);
            queue.finished.remove(&task.id);
            match task.stage() {
                // Left over from a run that ended without cleaning up.
                Staged::Running(task) => {
                    let note = Some("rtq ended while the task ran".into());
                    let task = task.end(now, Outcome::Interrupted, note);
                    changed.push(task.id);
                    let event = Event::task(Kind::Interrupted, task.id, State::Interrupted);
                    startup.push(told(now, event));
                    queue.finished.insert(task.id, task);
                }
                Staged::Queued(task) => {
                    queue.queued.insert(task.id, task);
                }
                Staged::Finished(task) => {
                    queue.finished.insert(task.id, task);
                }
            }
        }
        for id in queue.cancel_blocked(now) {
            changed.push(id);
            let event = Event::task(Kind::Cancelled, id, State::Cancelled);
            startup.push(told(now, event));
        }
        // Some tasks were cut off and nothing is left to do.
        if startup.len() > 1 && queue.is_empty() {
            startup.push(told(now, Event::new(Kind::QueueEmpty)));
        }
        queue.unconfirmed = unconfirmed;
        let mut effects = Vec::new();
        if unconfirmed {
            queue.unsaved = changed;
        } else {
            effects.extend(changed.iter().filter_map(|&id| queue.save(id)));
        }
        queue.told = queue.waiting(config, now);
        effects.append(&mut startup);
        (queue, effects)
    }

    /// The task that `submission` would be added as.
    pub(crate) fn draft(
        &self,
        now: u64,
        submission: Submission,
        script: Option<Script>,
    ) -> Result<Task<Queued>, Refused> {
        self.takes(submission.spec.after)?;
        Ok(new_task(
            now,
            self.next_id,
            submission,
            script,
            &self.history,
            &self.parts,
        ))
    }

    /// Whether a task that waits for `after` can be added.
    fn takes(&self, after: Option<u64>) -> Result<(), Refused> {
        // Saved now, it would not be run by this process, and whoever sent it
        // would not hear of it.
        if self.ending {
            return Err(Refused::Ending);
        }
        match after {
            Some(after) if self.get(after).is_none() => Err(Refused::NoTask(after)),
            _ => Ok(()),
        }
    }

    /// The one way the queue changes.
    pub(crate) fn apply(&mut self, now: u64, input: Input<H>) -> Result<Vec<Effect<H>>, Refused> {
        let mut effects = Vec::new();
        match input {
            Input::Add(task) => self.add(now, *task, &mut effects)?,
            Input::Cancel(id) => self.cancel(now, id, &mut effects)?,
            Input::Start(config) => self.start(now, config, &mut effects)?,
            Input::Spawned(handle) => {
                let run = self.run.as_mut().ok_or(Refused::NotNow)?;
                // A cancel or a forced stop may have arrived while the process
                // started, or since the run before.
                if !matches!(
                    run.task,
                    Held::Here {
                        cancelled: false,
                        ..
                    }
                ) {
                    effects.push(Effect::Kill);
                }
                std::mem::replace(&mut run.process, Process::Running(handle)).release(&mut effects);
            }
            Input::LastRunEnded => {
                let run = self.run.as_mut().ok_or(Refused::NotNow)?;
                run.process = match std::mem::replace(&mut run.process, Process::Starting) {
                    Process::Starting => return Err(Refused::NotNow),
                    Process::Running(handle) | Process::LastEnded(handle) => {
                        Process::LastEnded(handle)
                    }
                };
            }
            Input::Ended(outcome, note) => self.end_run(now, outcome, note, &mut effects)?,
            Input::Stop { then, force, clear } => {
                self.stop(now, then, force, clear, &mut effects);
            }
            Input::Resume => {
                if self.ending {
                    return Err(Refused::Ending);
                }
                if self.stopping.take().is_some() {
                    effects.push(Effect::Log("the stop was taken back".into()));
                    effects.push(told(now, Event::new(Kind::StopWithdrawn)));
                }
            }
            Input::Hold => self.unanswered += 1,
            Input::Answered => {
                self.unanswered = self.unanswered.checked_sub(1).ok_or(Refused::NotNow)?;
            }
            Input::End => {
                let then = self.ends_now().ok_or(Refused::NotNow)?;
                self.ending = true;
                effects.push(Effect::Exit(then));
            }
            Input::Confirm => {
                if !self.unconfirmed {
                    return Err(Refused::NotNow);
                }
                self.unconfirmed = false;
                let unsaved = std::mem::take(&mut self.unsaved);
                effects.extend(unsaved.into_iter().filter_map(|id| self.save(id)));
            }
            Input::Delete(id) => {
                if self.unconfirmed {
                    return Err(Refused::Unconfirmed);
                }
                if !self.finished.contains_key(&id) || self.waited_for().contains(&id) {
                    return Err(Refused::NotNow);
                }
                self.finished.remove(&id);
                let event = Event {
                    id: Some(id),
                    ..Event::new(Kind::Deleted)
                };
                effects.push(told(now, event));
            }
            Input::Look(config) => self.look(now, config, &mut effects),
            Input::Learned(learned) => {
                for (key, value) in learned {
                    self.parts.add(key, value);
                }
            }
            Input::History { tasks, parts } => {
                self.history = tasks;
                self.parts = parts;
            }
        }
        Ok(effects)
    }

    fn add(
        &mut self,
        now: u64,
        task: Task<Queued>,
        effects: &mut Vec<Effect<H>>,
    ) -> Result<(), Refused> {
        self.takes(task.spec.after)?;
        if task.id != self.next_id {
            return Err(Refused::NotNow);
        }
        self.next_id += 1;
        let id = task.id;
        self.queued.insert(id, task);
        effects.push(told(now, Event::task(Kind::Added, id, State::Queued)));
        // What it waits for may have failed before it was added.
        self.end_blocked(now, effects);
        Ok(())
    }

    fn cancel(&mut self, now: u64, id: u64, effects: &mut Vec<Effect<H>>) -> Result<(), Refused> {
        // A change now would be written by a program that may be taken back.
        if self.unconfirmed {
            return Err(Refused::Unconfirmed);
        }
        if let Some(task) = self.take_waiting(id) {
            self.finished.insert(id, task.cancel(now, None));
            effects.extend(self.save(id));
            effects.push(told(
                now,
                Event::task(Kind::Cancelled, id, State::Cancelled),
            ));
            let ended = self.end_blocked(now, effects);
            if self.is_empty() {
                effects.push(told(now, Event::new(Kind::QueueEmpty)));
            }
            effects.push(Effect::Answer(removed(id, &ended)));
        } else if let Some(Run {
            task: Held::Here {
                task, cancelled, ..
            },
            process,
        }) = &mut self.run
            && task.id == id
        {
            *cancelled = true;
            if process.handle().is_some() {
                effects.push(Effect::Kill);
            }
            effects.push(Effect::Log(format!("task {id} asked to stop")));
            effects.push(Effect::Answer(format!("task {id} is being stopped")));
        } else {
            let task = self.finished.get(&id).ok_or(Refused::NoTask(id))?;
            let how = task.state().label();
            effects.push(Effect::Answer(format!("task {id} had already {how}")));
        }
        Ok(())
    }

    fn start(
        &mut self,
        now: u64,
        config: &Config,
        effects: &mut Vec<Effect<H>>,
    ) -> Result<(), Refused> {
        if !self.ready() {
            return Err(Refused::NotNow);
        }
        let next = self.waiting(config, now);
        let task = next.first().and_then(|id| self.queued.remove(id));
        let task = task.ok_or(Refused::NotNow)?.start(now);
        let id = task.id;
        let submission = Submission {
            spec: task.spec.clone(),
            env: task.env().cloned(),
            env_names: Vec::new(),
        };
        self.run = Some(Run {
            task: Held::new(task),
            process: Process::Starting,
        });
        effects.extend(self.save(id));
        effects.push(told(now, Event::task(Kind::Started, id, State::Running)));
        effects.push(Effect::Start(id, Box::new(submission)));
        Ok(())
    }

    fn end_run(
        &mut self,
        now: u64,
        outcome: Outcome,
        note: Option<String>,
        effects: &mut Vec<Effect<H>>,
    ) -> Result<(), Refused> {
        let run = self.run.take().ok_or(Refused::NotNow)?;
        run.process.release(effects);
        // One that was put back has not run, as far as it is concerned.
        let Held::Here {
            task, cancelled, ..
        } = run.task
        else {
            return Ok(());
        };
        // Whatever the run came to, also when it could not start: whoever
        // cancelled it was told that it is being stopped.
        let outcome = match cancelled {
            true => Outcome::Cancelled(outcome.exit_code()),
            false => outcome,
        };
        let task = task.end(now, outcome, note);
        let id = task.id;
        let state = outcome.state();
        if state == State::Succeeded {
            // Of one run, so that the history is the same with and without
            // `--repeat`.
            let secs = task.run_secs(now).unwrap_or(0);
            let secs = secs.div_ceil(u64::from(task.spec.runs()));
            self.history.add(task.spec.key.clone(), secs);
            effects.push(Effect::RecordRun {
                key: task.spec.key.clone(),
                secs,
            });
            effects.push(Effect::Learn(Box::new(task.to_task())));
        }
        self.finished.insert(id, task);
        effects.extend(self.save(id));
        let kind = match state {
            State::Cancelled => Kind::Cancelled,
            _ => Kind::Finished,
        };
        effects.push(told(now, Event::task(kind, id, state)));
        self.end_blocked(now, effects);
        if self.is_empty() {
            effects.push(told(now, Event::new(Kind::QueueEmpty)));
        }
        Ok(())
    }

    fn stop(
        &mut self,
        now: u64,
        then: Stopping,
        force: bool,
        clear: bool,
        effects: &mut Vec<Effect<H>>,
    ) {
        self.unanswered += 1;
        self.stopping = Some(then);
        let was_empty = self.is_empty();
        // In this order, so that `clear` also removes what `force` puts back.
        if force {
            self.kill_run(now, effects);
        }
        if clear {
            self.clear(now, effects);
        }
        if !force && self.run.is_some() {
            effects.push(Effect::Log(
                "rtq stops once the running task has ended".into(),
            ));
            effects.push(told(now, Event::new(Kind::StopPending)));
        }
        if !was_empty && self.is_empty() {
            effects.push(told(now, Event::new(Kind::QueueEmpty)));
        }
    }

    /// Kills the running task and puts it back in the queue, unless it was
    /// cancelled or has ended anyway. It is not finished, so its environment
    /// is kept.
    fn kill_run(&mut self, now: u64, effects: &mut Vec<Effect<H>>) {
        let Some(mut run) = self.run.take() else {
            return;
        };
        match run.process {
            Process::LastEnded(_) => {}
            Process::Starting | Process::Running(_) => {
                if run.process.handle().is_some() {
                    effects.push(Effect::Kill);
                }
                run.task = match run.task {
                    Held::Here {
                        task,
                        cancelled: false,
                        ..
                    } => {
                        let task = task.requeue("killed to stop rtq; runs again first".into());
                        let id = task.id;
                        self.queued.insert(id, task);
                        effects.extend(self.save(id));
                        let event = Event::task(Kind::Interrupted, id, State::Queued);
                        effects.push(told(now, event));
                        Held::PutBack(id)
                    }
                    as_it_was => as_it_was,
                };
            }
        }
        self.run = Some(run);
    }

    fn clear(&mut self, now: u64, effects: &mut Vec<Effect<H>>) {
        let waiting: Vec<u64> = self.queued.keys().copied().collect();
        for id in waiting {
            let Some(task) = self.take_waiting(id) else {
                continue;
            };
            self.finished.insert(id, remove_by_clear(now, task));
            effects.extend(self.save(id));
            effects.push(told(
                now,
                Event::task(Kind::Cancelled, id, State::Cancelled),
            ));
        }
    }

    /// Takes a waiting task out of the queue to end it.
    fn take_waiting(&mut self, id: u64) -> Option<Task<Queued>> {
        let task = self.queued.remove(&id)?;
        if let Some(run) = &mut self.run
            && matches!(run.task, Held::PutBack(put_back) if put_back == id)
        {
            run.task = Held::Removed(id);
        }
        Some(task)
    }

    /// Ends the waiting tasks that can no longer start, and returns them.
    fn cancel_blocked(&mut self, now: u64) -> Vec<u64> {
        sched::never_start(&self.all())
            .into_iter()
            .filter_map(|(id, why)| {
                let task = self.take_waiting(id)?;
                self.finished.insert(id, task.cancel(now, Some(why)));
                Some(id)
            })
            .collect()
    }

    /// The same, saved and told.
    fn end_blocked(&mut self, now: u64, effects: &mut Vec<Effect<H>>) -> Vec<u64> {
        let ended = self.cancel_blocked(now);
        for &id in &ended {
            effects.extend(self.save(id));
            effects.push(told(
                now,
                Event::task(Kind::Cancelled, id, State::Cancelled),
            ));
        }
        ended
    }

    fn look(&mut self, now: u64, config: &Config, effects: &mut Vec<Effect<H>>) {
        if let Some(Run {
            task: Held::Here { task, late, .. },
            process,
        }) = &mut self.run
            && process.handle().is_some()
            && !*late
        {
            let expected = sched::expected(task, &self.history).0;
            let ran = task.run_secs(now);
            if ran.zip(expected).is_some_and(|(run, x)| run > x) {
                *late = true;
                let event = Event::task(Kind::Late, task.id, State::Running);
                effects.push(told(now, event));
            }
        }
        let waiting = self.waiting(config, now);
        if sched::reordered(&self.told, &waiting) {
            effects.push(told(now, Event::new(Kind::Reordered)));
        }
        self.told = waiting;
    }

    fn save(&self, id: u64) -> Option<Effect<H>> {
        Some(Effect::Save(Box::new(self.get(id)?.to_task())))
    }

    pub(crate) fn get(&self, id: u64) -> Option<&AnyTask> {
        if let Some(task) = self.queued.get(&id) {
            return Some(task);
        }
        if let Some(Run {
            task: Held::Here { task, .. },
            ..
        }) = &self.run
            && task.id == id
        {
            return Some(&**task);
        }
        self.finished.get(&id).map(|task| task as &AnyTask)
    }

    /// Every task, by its id.
    pub(crate) fn all(&self) -> BTreeMap<u64, &AnyTask> {
        let queued = self.queued.values().map(|task| task as &AnyTask);
        let running = self.run.iter().filter_map(|run| match &run.task {
            Held::Here { task, .. } => Some(&**task as &AnyTask),
            Held::PutBack(_) | Held::Removed(_) => None,
        });
        let finished = self.finished.values().map(|task| task as &AnyTask);
        let all = queued.chain(running).chain(finished);
        all.map(|task| (task.id, task)).collect()
    }

    /// Whether no task runs or waits.
    pub(crate) fn is_empty(&self) -> bool {
        self.queued.is_empty()
            && !matches!(&self.run, Some(run) if matches!(run.task, Held::Here { .. }))
    }

    /// The waiting tasks in the order they are to start.
    pub(crate) fn waiting(&self, config: &Config, now: u64) -> Vec<u64> {
        let queued = self.queued.values().collect();
        let order = sched::order(queued, &self.history, config, now);
        order.iter().map(|task| task.id).collect()
    }

    /// The tasks that are not to be deleted, as an unfinished one waits for
    /// them.
    pub(crate) fn waited_for(&self) -> BTreeSet<u64> {
        sched::waited_for(&self.all())
    }

    /// Whether no task is to start, however many wait.
    pub(crate) fn holds(&self) -> bool {
        self.stopping.is_some() || self.unconfirmed
    }

    /// Whether a task can be taken now.
    pub(crate) fn ready(&self) -> bool {
        !self.holds() && self.run.is_none() && !self.queued.is_empty()
    }

    /// How rtq is to end, once nothing keeps it.
    pub(crate) fn ends_now(&self) -> Option<Stopping> {
        self.stopping
            .filter(|_| self.run.is_none() && self.unanswered == 0)
    }

    /// The process of the run, if it is the one of task `id`.
    pub(crate) fn process(&self, id: u64) -> Option<&H> {
        let run = self.run.as_ref().filter(|run| run.task.id() == id)?;
        run.process.handle()
    }

    /// The process of whichever task runs.
    pub(crate) fn current_process(&self) -> Option<&H> {
        self.run.as_ref()?.process.handle()
    }

    /// Where the run stands, if there is one.
    pub(crate) fn standing(&self) -> Option<Standing> {
        Some(match self.run.as_ref()?.task {
            Held::Here {
                cancelled: false, ..
            } => Standing::Wanted,
            Held::Here {
                cancelled: true, ..
            } => Standing::Cancelled,
            Held::PutBack(_) => Standing::PutBack,
            Held::Removed(_) => Standing::Removed,
        })
    }

    pub(crate) fn history(&self) -> &History {
        &self.history
    }

    pub(crate) fn parts(&self) -> &History {
        &self.parts
    }

    pub(crate) fn stopping(&self) -> Option<Stopping> {
        self.stopping
    }

    pub(crate) fn unconfirmed(&self) -> bool {
        self.unconfirmed
    }
}

/// `event` at the time that the queue was given.
fn told<H>(now: u64, event: Event) -> Effect<H> {
    Effect::Tell(Event {
        at_ms: now,
        ..event
    })
}

/// What tests set up and look at beside the inputs: the queue as some past left
/// it.
#[cfg(test)]
impl<H> Queue<H> {
    /// Puts a task where its state says, as one whose process is yet to start
    /// when it is running.
    pub(crate) fn put(&mut self, task: Task) {
        let id = task.id;
        self.queued.remove(&id);
        self.finished.remove(&id);
        self.next_id = self.next_id.max(id + 1);
        match task.stage() {
            Staged::Queued(task) => {
                self.queued.insert(id, task);
            }
            // The run of the task stays as far as it had come.
            Staged::Running(task) => match &mut self.run {
                Some(run) if run.task.id() == id => match &mut run.task {
                    Held::Here { task: here, .. } => **here = task,
                    gone => *gone = Held::new(task),
                },
                _ => {
                    self.run = Some(Run {
                        task: Held::new(task),
                        process: Process::Starting,
                    });
                }
            },
            Staged::Finished(task) => {
                self.finished.insert(id, task);
            }
        }
    }

    /// A copy of the task `id`, which must be there.
    pub(crate) fn task(&self, id: u64) -> Task {
        self.get(id).unwrap().to_task()
    }

    pub(crate) fn change(&mut self, id: u64, change: impl FnOnce(&mut Task)) {
        let mut task = self.task(id);
        change(&mut task);
        self.put(task);
    }

    pub(crate) fn ids(&self) -> Vec<u64> {
        self.all().into_keys().collect()
    }

    /// The task of the run, and whether its process has started.
    pub(crate) fn run_of(&self) -> Option<(u64, bool)> {
        let run = self.run.as_ref()?;
        Some((run.task.id(), run.process.handle().is_some()))
    }

    pub(crate) fn starting(&self) -> Option<u64> {
        self.run_of()
            .filter(|(_, started)| !started)
            .map(|(id, _)| id)
    }

    /// Whether the run that has a process has ended by itself.
    pub(crate) fn last_run_ended(&self) -> bool {
        matches!(
            &self.run,
            Some(Run {
                process: Process::LastEnded(_),
                ..
            })
        )
    }

    /// Gives the run of `id` a process, which starts the run when there is none.
    pub(crate) fn occupy(&mut self, id: u64, handle: H) {
        if self.run.is_none() {
            let mut task = self.task(id);
            task.force_state(State::Running);
            self.put(task);
        }
        let run = self.run.as_mut().filter(|run| run.task.id() == id).unwrap();
        run.process = Process::Running(handle);
    }

    pub(crate) fn cancel_run(&mut self) {
        match &mut self.run.as_mut().unwrap().task {
            Held::Here { cancelled, .. } => *cancelled = true,
            Held::PutBack(_) | Held::Removed(_) => panic!("the run has no task"),
        }
    }

    pub(crate) fn clear_run(&mut self) {
        self.run = None;
    }

    pub(crate) fn late(&mut self) -> &mut bool {
        match &mut self.run.as_mut().unwrap().task {
            Held::Here { late, .. } => late,
            Held::PutBack(_) | Held::Removed(_) => panic!("the run has no task"),
        }
    }

    pub(crate) fn next_id(&self) -> u64 {
        self.next_id
    }

    pub(crate) fn unanswered(&self) -> u32 {
        self.unanswered
    }

    pub(crate) fn unsaved(&self) -> &[u64] {
        &self.unsaved
    }

    pub(crate) fn hold_back(&mut self, stopping: Option<Stopping>, unconfirmed: bool) {
        self.stopping = stopping;
        self.unconfirmed = unconfirmed;
    }

    pub(crate) fn set_unsaved(&mut self, ids: Vec<u64>) {
        self.unsaved = ids;
    }

    pub(crate) fn set_ending(&mut self) {
        self.ending = true;
    }

    pub(crate) fn set_history(&mut self, tasks: History, parts: History) {
        self.history = tasks;
        self.parts = parts;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Spec;
    use crate::testing;

    fn queue() -> Queue<()> {
        Queue::new(History::default(), History::default(), 1)
    }

    #[test]
    fn only_a_finished_task_that_nothing_waits_for_is_deleted() {
        let mut queue = queue();
        queue.put(testing::task(1, State::Queued, Spec::default()));
        queue.put(testing::task(2, State::Succeeded, Spec::default()));
        let waits = Spec {
            after: Some(2),
            ..Spec::default()
        };
        queue.put(testing::task(3, State::Queued, waits));
        for id in [1, 2, 4] {
            let refused = queue.apply(0, Input::Delete(id)).err();
            assert_eq!(refused, Some(Refused::NotNow), "task {id}");
        }
        assert_eq!(queue.ids(), [1, 2, 3]);
    }

    #[test]
    fn a_forced_stop_kills_no_process_of_a_run_that_has_ended() {
        for ended in [false, true] {
            let mut queue = queue();
            queue.put(testing::task(1, State::Running, Spec::default()));
            queue.occupy(1, ());
            if ended {
                assert!(queue.apply(0, Input::LastRunEnded).is_ok());
            }
            let stop = Input::Stop {
                then: Stopping::Stop,
                force: true,
                clear: false,
            };
            let effects = queue.apply(0, stop).unwrap();
            let kills = effects.iter().any(|e| matches!(e, Effect::Kill));
            assert_eq!(kills, !ended);
        }
    }

    /// A queue whose task 1 runs, with its process yet to start.
    fn taken() -> Queue<()> {
        let mut queue = queue();
        queue.put(testing::task(1, State::Running, Spec::default()));
        queue
    }

    fn forced_stop(clear: bool) -> Input<'static, ()> {
        Input::Stop {
            then: Stopping::Stop,
            force: true,
            clear,
        }
    }

    #[test]
    fn the_run_says_what_has_become_of_its_task() {
        assert_eq!(queue().standing(), None);
        let mut queue = taken();
        assert_eq!(queue.standing(), Some(Standing::Wanted));
        queue.apply(0, Input::Cancel(1)).unwrap();
        assert_eq!(queue.standing(), Some(Standing::Cancelled));

        // Removed with the stop, and later by a cancel of what was put back.
        for clear in [true, false] {
            let mut queue = taken();
            queue.apply(0, forced_stop(clear)).unwrap();
            if !clear {
                assert_eq!(queue.standing(), Some(Standing::PutBack));
                queue.apply(0, Input::Cancel(1)).unwrap();
            }
            assert_eq!(queue.standing(), Some(Standing::Removed));
        }
    }

    #[test]
    fn a_process_that_starts_for_a_task_that_is_not_to_run_is_killed() {
        let stops = [None, Some(Input::Cancel(1)), Some(forced_stop(false))];
        for (stop, wanted) in stops.into_iter().zip([true, false, false]) {
            let mut queue = taken();
            if let Some(stop) = stop {
                queue.apply(0, stop).unwrap();
            }
            let effects = queue.apply(0, Input::Spawned(())).unwrap();
            let kills = effects.iter().any(|e| matches!(e, Effect::Kill));
            assert_eq!(kills, !wanted);
        }
    }

    #[test]
    fn a_cancelled_run_ends_as_cancelled_whatever_it_came_to() {
        let cases = [
            (Outcome::Failed(None), None),
            (Outcome::Failed(Some(3)), Some(3)),
            (Outcome::Succeeded, Some(0)),
        ];
        for (outcome, code) in cases {
            let mut queue = taken();
            queue.apply(0, Input::Cancel(1)).unwrap();
            queue.apply(0, Input::Ended(outcome, None)).unwrap();
            let task = queue.task(1);
            assert_eq!((task.state(), task.exit_code()), (State::Cancelled, code));
        }
    }

    #[test]
    fn each_process_of_a_run_is_released_once() {
        let mut queue = taken();
        let refused = queue.apply(0, Input::LastRunEnded).err();
        assert_eq!(refused, Some(Refused::NotNow));
        let mut released = Vec::new();
        let inputs = [
            Input::Spawned(()),
            Input::Spawned(()),
            Input::LastRunEnded,
            Input::Ended(Outcome::Succeeded, None),
        ];
        for input in inputs {
            let effects = queue.apply(0, input).unwrap();
            let releases = effects.iter().filter(|e| matches!(e, Effect::Release(())));
            released.push(releases.count());
        }
        assert_eq!(released, [0, 1, 0, 1]);
    }

    #[test]
    fn what_is_told_has_the_time_that_the_queue_was_given() {
        let mut queue = queue();
        let task = queue.draft(5, Spec::default().into(), None).unwrap();
        let effects = queue.apply(5, Input::Add(Box::new(task))).unwrap();
        let times: Vec<u64> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Tell(event) => Some(event.at_ms),
                _ => None,
            })
            .collect();
        assert_eq!(times, [5]);
    }
}

/// Any row of inputs, also ones that mean nothing when they come, given to the
/// queue alone. Beside it are kept the files that its effects write.
#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::*;
    use crate::model::Spec;
    use crate::testing;

    /// Ids and the like are small, so that inputs often meet a task.
    const IDS: std::ops::Range<u64> = 1..9;

    #[derive(Clone, Debug)]
    enum Step {
        Add(Option<u64>),
        Cancel(u64),
        Start,
        Spawned,
        LastRunEnded,
        Ended(Outcome),
        Stop {
            force: bool,
            clear: bool,
        },
        Resume,
        Hold,
        Answered,
        End,
        Confirm,
        Delete(u64),
        Look,
        /// rtq ends, however it does, and takes up the queue from its files.
        Restart {
            unconfirmed: bool,
        },
    }

    fn step() -> impl Strategy<Value = Step> {
        const OUTCOMES: [Outcome; 3] = [
            Outcome::Succeeded,
            Outcome::Failed(Some(1)),
            Outcome::Cancelled(None),
        ];
        prop_oneof![
            6 => prop::option::of(IDS).prop_map(Step::Add),
            3 => IDS.prop_map(Step::Cancel),
            5 => Just(Step::Start),
            3 => Just(Step::Spawned),
            1 => Just(Step::LastRunEnded),
            4 => select(&OUTCOMES[..]).prop_map(Step::Ended),
            1 => any::<(bool, bool)>().prop_map(|(force, clear)| Step::Stop { force, clear }),
            2 => Just(Step::Resume),
            1 => Just(Step::Hold),
            1 => Just(Step::Answered),
            1 => Just(Step::End),
            1 => Just(Step::Confirm),
            1 => IDS.prop_map(Step::Delete),
            1 => Just(Step::Look),
            1 => any::<bool>().prop_map(|unconfirmed| Step::Restart { unconfirmed }),
        ]
    }

    fn json(task: &AnyTask) -> String {
        serde_json::to_string(task).unwrap()
    }

    /// Everything that the queue holds, to compare.
    fn held(queue: &Queue<u32>) -> String {
        let tasks: Vec<String> = queue.all().into_values().map(json).collect();
        let run = queue.run.as_ref().map(|run| {
            let process = match run.process {
                Process::Starting => None,
                Process::Running(handle) => Some((handle, false)),
                Process::LastEnded(handle) => Some((handle, true)),
            };
            let late = matches!(run.task, Held::Here { late: true, .. });
            (run.task.id(), queue.standing(), process, late)
        });
        format!(
            "{tasks:?} {run:?} {} {:?} {} {} {} {:?} {:?}",
            queue.next_id,
            queue.stopping,
            queue.unanswered,
            queue.ending,
            queue.unconfirmed,
            queue.unsaved,
            queue.told
        )
    }

    struct World {
        queue: Queue<u32>,
        /// What the files of the tasks say.
        disk: BTreeMap<u64, Task>,
        /// The processes given to the queue that it has not let go of.
        processes: BTreeSet<u32>,
        spawned: u32,
        now: u64,
    }

    impl World {
        fn carry_out(&mut self, effects: Vec<Effect<u32>>) {
            for effect in effects {
                match effect {
                    Effect::Save(task) => {
                        self.disk.insert(task.id, *task);
                    }
                    Effect::Tell(event) if event.event == Kind::Deleted => {
                        self.disk.remove(&event.id.unwrap());
                    }
                    Effect::Tell(event) => assert_eq!(event.at_ms, self.now),
                    Effect::Release(process) => assert!(self.processes.remove(&process)),
                    Effect::Start(id, _) => {
                        assert_eq!(self.queue.get(id).unwrap().state(), State::Running);
                    }
                    Effect::Kill => assert!(self.queue.current_process().is_some()),
                    _ => {}
                }
            }
        }

        fn take(&mut self, step: &Step) {
            let config = Config::default();
            self.now += 1000;
            let input = match *step {
                Step::Add(after) => {
                    let spec = Spec {
                        after,
                        ..testing::spec(&["job"])
                    };
                    let before = held(&self.queue);
                    let drafted = self.queue.draft(self.now, spec.into(), None);
                    assert_eq!(held(&self.queue), before);
                    let Ok(task) = drafted else {
                        return;
                    };
                    // As the daemon does before it gives the queue the task.
                    self.disk.insert(task.id, task.clone().into());
                    Input::Add(Box::new(task))
                }
                Step::Cancel(id) => Input::Cancel(id),
                Step::Start => Input::Start(&config),
                Step::Spawned => {
                    self.spawned += 1;
                    Input::Spawned(self.spawned)
                }
                Step::LastRunEnded => Input::LastRunEnded,
                Step::Ended(outcome) => Input::Ended(outcome, None),
                Step::Stop { force, clear } => Input::Stop {
                    then: Stopping::Stop,
                    force,
                    clear,
                },
                Step::Resume => Input::Resume,
                Step::Hold => Input::Hold,
                Step::Answered => Input::Answered,
                Step::End => Input::End,
                Step::Confirm => Input::Confirm,
                Step::Delete(id) => Input::Delete(id),
                Step::Look => Input::Look(&config),
                Step::Restart { unconfirmed } => {
                    let tasks = self.disk.values().cloned().collect();
                    let (history, parts) = (History::default(), History::default());
                    let empty = Queue::new(history, parts, self.queue.next_id);
                    let (queue, effects) =
                        Queue::take_up(self.now, tasks, empty, &config, unconfirmed);
                    self.queue = queue;
                    self.processes.clear();
                    self.carry_out(effects);
                    return;
                }
            };
            let spawns = matches!(input, Input::Spawned(_));
            let cancelled = (self.queue.run.as_ref())
                .filter(|_| self.queue.standing() == Some(Standing::Cancelled))
                .filter(|_| matches!(input, Input::Ended(..)))
                .map(|run| run.task.id());
            let before = held(&self.queue);
            match self.queue.apply(self.now, input) {
                Ok(effects) => {
                    if spawns {
                        self.processes.insert(self.spawned);
                    }
                    self.carry_out(effects);
                    if let Some(id) = cancelled {
                        assert_eq!(self.queue.get(id).unwrap().state(), State::Cancelled);
                    }
                }
                Err(_) => assert_eq!(held(&self.queue), before, "a refusal changes nothing"),
            }
        }

        fn check(&self) {
            let queue = &self.queue;
            // Each task is in one place.
            let running = queue.run.iter().filter_map(|run| match &run.task {
                Held::Here { task, .. } => Some(task.id),
                Held::PutBack(_) | Held::Removed(_) => None,
            });
            let ids: Vec<u64> = (queue.queued.keys().copied())
                .chain(running)
                .chain(queue.finished.keys().copied())
                .collect();
            assert_eq!(ids.len(), queue.all().len(), "{ids:?}");
            assert!(ids.iter().all(|&id| id < queue.next_id));
            for task in queue.queued.values() {
                let after = task.spec.after.and_then(|id| queue.get(id));
                if let Some(after) = after {
                    let state = after.state();
                    assert!(
                        !state.is_finished() || state == State::Succeeded,
                        "task {} waits for one that {state:?}",
                        task.id
                    );
                }
            }
            // What the run says of a task that it no longer has is so.
            match queue.run.as_ref().map(|run| &run.task) {
                Some(Held::PutBack(id)) => assert!(queue.queued.contains_key(id)),
                // Its files may have been deleted since.
                Some(Held::Removed(id)) => {
                    let state = queue.get(*id).map(AnyTask::state);
                    assert!(matches!(state, None | Some(State::Cancelled)), "{state:?}");
                }
                _ => {}
            }
            // The one process that the queue holds is the only one not let go of.
            let held: BTreeSet<u32> = queue.current_process().copied().into_iter().collect();
            assert_eq!(self.processes, held);
            // The files are the queue, once it may change them.
            if !queue.unconfirmed {
                let disk: Vec<String> = self.disk.values().map(|task| json(task)).collect();
                let kept: Vec<String> = queue.all().into_values().map(json).collect();
                assert_eq!(disk, kept);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Whatever comes in, in whatever order, each task is in one state, a
        /// refused input changes nothing, what has ended stays as it is, no
        /// process is lost, and the effects bring the files to what the queue
        /// holds.
        #[test]
        fn any_row_of_inputs_keeps_the_queue_whole(
            steps in prop::collection::vec(step(), 1..80),
        ) {
            let mut world = World {
                queue: Queue::new(History::default(), History::default(), 1),
                disk: BTreeMap::new(),
                processes: BTreeSet::new(),
                spawned: 0,
                now: 1_000_000,
            };
            let mut ended = BTreeMap::new();
            for step in steps {
                world.take(&step);
                world.check();
                for task in world.queue.finished.values() {
                    let task: &AnyTask = task;
                    let first = ended.entry(task.id).or_insert_with(|| json(task));
                    // A restart brings back what the files have not heard of.
                    if !matches!(step, Step::Restart { .. }) {
                        prop_assert_eq!(&*first, &json(task));
                    }
                }
                if matches!(step, Step::Restart { .. }) {
                    ended.clear();
                }
            }
        }
    }
}
