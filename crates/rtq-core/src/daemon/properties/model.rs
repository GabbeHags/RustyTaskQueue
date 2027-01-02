//! A model of the queue beside the daemon. Any row of steps is taken on both,
//! and after each the two must agree. The daemon has no scheduler: a step of the
//! test does what it would, so that most rows start no process.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::sample::{Index, select};
use proptest::strategy::Union;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::super::*;
use crate::client::SubmitOptions;
use crate::model::Priority;
use crate::queue::Standing;
use crate::testing::{self, Folder, TimeLimit};

/// A program that is not there, so that the run of its task cannot start.
const NO_PROGRAM: &str = "rtq-test-no-such-program";
/// What the program of a run that fails exits with.
const FAILED: i32 = 3;

type Said = (Kind, Option<u64>, Option<State>);

/// What the queue should hold after any row of steps, worked out apart from the
/// daemon. With `PROCESSES` a task that is taken gets a real process.
#[derive(Clone, Debug, Default)]
struct Model<const PROCESSES: bool> {
    tasks: BTreeMap<u64, Expected>,
    last_id: u64,
    /// The task that the scheduler has taken and not yet let go of.
    busy: Option<Busy>,
    stopping: bool,
    shortest: bool,
    /// The waiting order that listeners were last told of.
    told: Vec<u64>,
    /// What the last step should have said, and whether it should have failed.
    said: Vec<Said>,
    refused: bool,
}

#[derive(Clone, Copy, Debug)]
struct Busy {
    id: u64,
    cancelled: bool,
}

#[derive(Clone, Debug)]
struct Expected {
    state: State,
    priority: Priority,
    estimate: u64,
    after: Option<u64>,
    repeat: Option<u32>,
    resubmit_of: Option<u64>,
    /// Whether its program is there.
    starts: bool,
    /// Killed to stop rtq, so it comes before everything.
    first: bool,
    started: bool,
    /// `None` when it is the system that says how a killed process ended.
    code: Option<Option<i32>>,
}

/// A step names a task by its place among those kept, not by its id: the ids
/// move when shrinking takes an earlier step away.
#[derive(Clone, Debug)]
enum Step {
    Add {
        priority: Priority,
        estimate: u64,
        /// Any task there ever was, so also one that has been deleted.
        after: Option<Index>,
        repeat: Option<u32>,
        starts: bool,
    },
    Cancel(Index),
    /// The task that the scheduler has, which `Cancel` seldom picks.
    CancelBusy,
    Resubmit(Index),
    Take,
    End {
        passed: bool,
    },
    Stop {
        force: bool,
        clear: bool,
    },
    Resume,
    /// rtq ends, however it does, and another takes up the queue.
    Restart,
    Order {
        shortest: bool,
    },
    DeleteOld,
}

impl<const PROCESSES: bool> Model<PROCESSES> {
    /// The id of the task that a step means. There must be one.
    fn id(&self, place: Index) -> u64 {
        *self
            .tasks
            .keys()
            .nth(place.index(self.tasks.len()))
            .unwrap()
    }

    /// Whether the busy task has a process of its own.
    fn live(&self) -> Option<u64> {
        let busy = self.busy.filter(|_| PROCESSES)?;
        self.tasks[&busy.id].starts.then_some(busy.id)
    }

    fn is_empty(&self) -> bool {
        self.tasks.values().all(|t| t.state.is_finished())
    }

    fn say(&mut self, kind: Kind, id: u64) {
        let state = self.tasks[&id].state;
        self.said.push((kind, Some(id), Some(state)));
    }

    fn say_if_empty(&mut self) {
        if self.is_empty() {
            self.said.push((Kind::QueueEmpty, None, None));
        }
    }

    /// The queued tasks in the order they are to start: again and again the
    /// first of those that wait for none of the others.
    fn waiting(&self) -> Vec<u64> {
        let mut left: Vec<(bool, Priority, u64, u64)> = self
            .tasks
            .iter()
            .filter(|(_, t)| t.state == State::Queued)
            .map(|(&id, t)| {
                let shortest = if self.shortest { t.estimate } else { 0 };
                (!t.first, t.priority, shortest, id)
            })
            .collect();
        left.sort();
        let mut order = Vec::new();
        while !left.is_empty() {
            let waits = |&(.., id): &(bool, Priority, u64, u64)| {
                let after = self.tasks[&id].after;
                after.is_some_and(|after| left.iter().any(|&(.., other)| other == after))
            };
            let next = left.iter().position(|task| !waits(task)).unwrap();
            order.push(left.remove(next).3);
        }
        order
    }

    /// Cancels what waits for a task that ended without success.
    fn end_blocked(&mut self) {
        // A task only waits for an older one, so one pass in the order of the
        // ids is enough.
        let ids: Vec<u64> = self.tasks.keys().copied().collect();
        for id in ids {
            let lost = self.tasks[&id].after.is_some_and(|after| {
                let state = self.tasks.get(&after).map(|t| t.state);
                matches!(
                    state,
                    Some(State::Failed | State::Cancelled | State::Interrupted)
                )
            });
            if lost && self.tasks[&id].state == State::Queued {
                self.finish(id, State::Cancelled, None);
                self.say(Kind::Cancelled, id);
            }
        }
    }

    fn finish(&mut self, id: u64, state: State, code: Option<i32>) {
        let task = self.tasks.get_mut(&id).unwrap();
        task.state = state;
        task.first = false;
        task.code = Some(code);
    }

    fn add(&mut self, task: Expected) {
        self.last_id += 1;
        self.tasks.insert(self.last_id, task);
        self.say(Kind::Added, self.last_id);
        self.end_blocked();
    }

    fn cancel(&mut self, id: u64) {
        match self.tasks[&id].state {
            State::Queued => {
                self.finish(id, State::Cancelled, None);
                self.say(Kind::Cancelled, id);
                self.end_blocked();
                self.say_if_empty();
            }
            State::Running => {
                self.busy.as_mut().unwrap().cancelled = true;
                if self.live() == Some(id) {
                    self.complete(State::Cancelled, None);
                    self.tasks.get_mut(&id).unwrap().code = None;
                }
            }
            _ => {}
        }
    }

    /// The run of the busy task is over.
    fn complete(&mut self, state: State, code: Option<i32>) {
        let id = self.busy.take().unwrap().id;
        // One that was put back in the queue, or cancelled there, is left so.
        if self.tasks[&id].state != State::Running {
            return;
        }
        self.finish(id, state, code);
        let kind = match state {
            State::Cancelled => Kind::Cancelled,
            _ => Kind::Finished,
        };
        self.say(kind, id);
        self.end_blocked();
        self.say_if_empty();
    }

    /// The ids of the task and of all that are tied to it by what waits for
    /// what, or `None` when one of those has been deleted.
    fn chain(&self, id: u64) -> Option<Vec<u64>> {
        let mut root = id;
        while let Some(after) = self.tasks[&root].after {
            if !self.tasks.contains_key(&after) {
                return None;
            }
            root = after;
        }
        let mut chain = BTreeSet::from([root]);
        for (&id, task) in &self.tasks {
            if task.after.is_some_and(|after| chain.contains(&after)) {
                chain.insert(id);
            }
        }
        Some(chain.into_iter().collect())
    }

    /// Cancels the chain of a task and adds all of it again.
    fn resubmit(&mut self, id: u64) {
        let Some(chain) = self.chain(id) else {
            self.refused = true;
            return;
        };
        for &id in chain.iter().rev() {
            if !self.tasks[&id].state.is_finished() {
                self.cancel(id);
            }
        }
        let mut new = BTreeMap::new();
        for id in chain {
            let old = self.tasks[&id].clone();
            new.insert(id, self.last_id + 1);
            self.add(Expected {
                state: State::Queued,
                after: old.after.map(|after| new[&after]),
                resubmit_of: Some(id),
                first: false,
                started: false,
                code: Some(None),
                ..old
            });
        }
    }

    fn stop(&mut self, force: bool, clear: bool) {
        self.stopping = true;
        let was_empty = self.is_empty();
        let live = self.live();
        if force
            && let Some(busy) = self.busy
            && !busy.cancelled
            && self.tasks[&busy.id].state == State::Running
        {
            let task = self.tasks.get_mut(&busy.id).unwrap();
            task.state = State::Queued;
            task.started = false;
            task.first = true;
            self.say(Kind::Interrupted, busy.id);
        }
        if clear {
            for id in self.waiting_by_id() {
                self.finish(id, State::Cancelled, None);
                self.say(Kind::Cancelled, id);
            }
        }
        // A killed process is gone at once.
        if force && live.is_some() {
            self.busy = None;
        }
        if !force && self.busy.is_some() {
            self.said.push((Kind::StopPending, None, None));
        }
        if !was_empty {
            self.say_if_empty();
        }
    }

    fn waiting_by_id(&self) -> Vec<u64> {
        let queued = self.tasks.iter().filter(|(_, t)| t.state == State::Queued);
        queued.map(|(&id, _)| id).collect()
    }

    fn restart(&mut self) {
        self.busy = None;
        self.stopping = false;
        self.said.push((Kind::RtqStarted, None, None));
        let running: Vec<u64> = self
            .tasks
            .iter()
            .filter(|(_, t)| t.state == State::Running)
            .map(|(&id, _)| id)
            .collect();
        for id in running {
            self.finish(id, State::Interrupted, None);
            self.say(Kind::Interrupted, id);
        }
        self.end_blocked();
        if self.said.len() > 1 {
            self.say_if_empty();
        }
        self.told = self.waiting();
    }

    /// Deletes the finished tasks that no unfinished one waits for.
    fn delete_old(&mut self) {
        let mut waited_for = BTreeSet::new();
        for task in self.tasks.values().filter(|t| !t.state.is_finished()) {
            let mut after = task.after;
            while let Some(id) = after {
                waited_for.insert(id);
                after = self.tasks.get(&id).and_then(|t| t.after);
            }
        }
        let old: Vec<u64> = self
            .tasks
            .iter()
            .filter(|(id, t)| t.state.is_finished() && !waited_for.contains(id))
            .map(|(&id, _)| id)
            .collect();
        for id in old {
            self.tasks.remove(&id);
            self.said.push((Kind::Deleted, Some(id), None));
        }
    }
}

impl<const PROCESSES: bool> ReferenceStateMachine for Model<PROCESSES> {
    type State = Model<PROCESSES>;
    type Transition = Step;

    fn init_state() -> BoxedStrategy<Self> {
        Just(Model::default()).boxed()
    }

    fn transitions(model: &Self) -> BoxedStrategy<Step> {
        let add = (
            select(&[Priority::Normal, Priority::Low][..]),
            select(&[60u64, 120, 180][..]),
            prop::option::of(any::<Index>()),
            prop::option::weighted(0.2, 2..4u32),
            prop::bool::weighted(0.9),
        )
            .prop_map(|(priority, estimate, after, repeat, starts)| Step::Add {
                priority,
                estimate,
                after,
                repeat,
                starts,
            });
        let stop =
            (any::<bool>(), any::<bool>()).prop_map(|(force, clear)| Step::Stop { force, clear });
        let order = any::<bool>().prop_map(|shortest| Step::Order { shortest });
        let mut steps = vec![
            (8, add.boxed()),
            (6, Just(Step::Take).boxed()),
            (1, stop.boxed()),
            (2, Just(Step::Resume).boxed()),
            (1, Just(Step::Restart).boxed()),
            (1, order.boxed()),
            (1, Just(Step::DeleteOld).boxed()),
        ];
        if !model.tasks.is_empty() {
            steps.push((3, any::<Index>().prop_map(Step::Cancel).boxed()));
            steps.push((1, any::<Index>().prop_map(Step::Resubmit).boxed()));
        }
        if model.busy.is_some() {
            let end = any::<bool>().prop_map(|passed| Step::End { passed });
            steps.push((6, end.boxed()));
            steps.push((3, Just(Step::CancelBusy).boxed()));
        }
        Union::new_weighted(steps).boxed()
    }

    /// Also asked while shrinking, which takes steps away from under the later
    /// ones.
    fn preconditions(model: &Self, step: &Step) -> bool {
        match *step {
            // The scheduler takes no task while it has one.
            Step::Take => model.busy.is_none(),
            Step::End { .. } => model.busy.is_some(),
            Step::CancelBusy => model
                .busy
                .is_some_and(|busy| model.tasks.contains_key(&busy.id)),
            Step::Cancel(_) => !model.tasks.is_empty(),
            // A killed process would end while the chain is still being added,
            // so that what is said would come in any order.
            Step::Resubmit(place) => {
                !model.tasks.is_empty()
                    && model.live().is_none_or(|live| {
                        let chain = model.chain(model.id(place));
                        chain.is_none_or(|chain| !chain.contains(&live))
                    })
            }
            // This process cannot end as rtq does, with a task of it running.
            Step::Restart => model.live().is_none(),
            // A run that is left behind would write to the folder of its task.
            Step::DeleteOld => model
                .busy
                .is_none_or(|busy| !model.tasks[&busy.id].state.is_finished()),
            _ => true,
        }
    }

    fn apply(mut model: Self, step: &Step) -> Self {
        model.said.clear();
        model.refused = false;
        match *step {
            Step::Add {
                priority,
                estimate,
                after,
                repeat,
                starts,
            } => {
                let after = after
                    .filter(|_| model.last_id > 0)
                    .map(|place| place.index(model.last_id as usize) as u64 + 1);
                if after.is_some_and(|after| !model.tasks.contains_key(&after)) {
                    model.refused = true;
                } else {
                    model.add(Expected {
                        state: State::Queued,
                        priority,
                        estimate,
                        after,
                        repeat,
                        resubmit_of: None,
                        starts,
                        first: false,
                        started: false,
                        code: Some(None),
                    });
                }
            }
            Step::Cancel(place) => model.cancel(model.id(place)),
            Step::CancelBusy => model.cancel(model.busy.unwrap().id),
            Step::Resubmit(place) => model.resubmit(model.id(place)),
            Step::Take => {
                if !model.stopping
                    && let Some(&id) = model.waiting().first()
                {
                    let task = model.tasks.get_mut(&id).unwrap();
                    task.state = State::Running;
                    task.started = true;
                    task.first = false;
                    model.busy = Some(Busy {
                        id,
                        cancelled: false,
                    });
                    model.say(Kind::Started, id);
                }
            }
            Step::End { passed } => {
                let busy = model.busy.unwrap();
                // Also when it was cancelled while starting and cannot start.
                if busy.cancelled {
                    model.complete(State::Cancelled, None);
                } else if !model.tasks.get(&busy.id).is_some_and(|t| t.starts) {
                    model.complete(State::Failed, None);
                } else if passed {
                    model.complete(State::Succeeded, Some(0));
                } else {
                    model.complete(State::Failed, Some(FAILED));
                }
            }
            Step::Stop { force, clear } => model.stop(force, clear),
            Step::Resume => {
                if model.stopping {
                    model.stopping = false;
                    model.said.push((Kind::StopWithdrawn, None, None));
                }
            }
            Step::Restart => model.restart(),
            Step::Order { shortest } => {
                if model.shortest != shortest {
                    model.shortest = shortest;
                    model.said.push((Kind::SettingsChanged, None, None));
                }
            }
            Step::DeleteOld => model.delete_old(),
        }
        let waiting = model.waiting();
        if sched::reordered(&model.told, &waiting) {
            model.said.push((Kind::Reordered, None, None));
        }
        model.told = waiting;
        model
    }
}

/// The daemon of the queue in a folder, and what it says.
struct Queue<const PROCESSES: bool> {
    daemon: Arc<Daemon>,
    events: Subscription,
    /// The task that was taken and has no process yet, with what it runs.
    taken: Option<(u64, Submission)>,
    /// The thread that runs the task that has one.
    running: Option<JoinHandle<()>>,
    /// The tasks that have ended, which are not to change any more.
    ended: BTreeMap<u64, State>,
    /// Keeps the commands from changing the files as if no rtq ran.
    _lock: File,
    home: Folder,
    _limit: TimeLimit,
}

/// Takes up the queue in `home` as rtq does when it starts, and serves it to
/// the commands that ask it.
fn take_up_queue(home: &Folder) -> (Arc<Daemon>, Subscription) {
    let daemon = Arc::new(tests::daemon_in(home.path()));
    let config = daemon.store.config().unwrap();
    let (core, startup) = take_up(&daemon.store, &config, false).unwrap();
    *daemon.core() = core;
    daemon.settings();
    let events = daemon.subscribe(None);
    for event in startup {
        daemon.tell(event);
    }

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
    let bytes = formats::encode(&formats::DAEMON, &info).unwrap();
    write_replace(&daemon.store.daemon_file(), &bytes).unwrap();
    let server = daemon.clone();
    std::thread::spawn(move || serve(server, listener, "token".into()));
    (daemon, events)
}

impl<const PROCESSES: bool> Queue<PROCESSES> {
    fn spec(&self, starts: bool) -> Submission {
        let program = if starts {
            std::env::current_exe().unwrap().display().to_string()
        } else {
            NO_PROGRAM.into()
        };
        let spec = Spec {
            cwd: self.home.path().display().to_string(),
            key: "job".into(),
            ..testing::spec(&[&program, "--exact", HELPER])
        };
        let env = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| !k.starts_with('='))
            .collect();
        testing::with_env(spec, env)
    }

    /// Starts the run of the taken task, and waits until it has its process.
    fn start(&mut self) {
        let (id, spec) = self.taken.take().unwrap();
        let _ = std::fs::remove_file(self.home.path().join(GATE));
        let daemon = self.daemon.clone();
        let running = std::thread::spawn(move || daemon.run(id, spec));
        while !self.daemon.core().queue.process(id).is_some() {
            assert!(!running.is_finished(), "task {id} did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.running = Some(running);
    }

    /// Lets the process of the running task end, if it has not been killed, and
    /// waits until the task is done with.
    fn join(&mut self, code: i32) {
        if let Some(running) = self.running.take() {
            self.home.write(GATE, &code.to_string());
            running.join().unwrap();
        }
    }

    /// Cancels a task, which `model` has done already.
    fn cancel(&mut self, id: u64, model: &Model<PROCESSES>) {
        let live = self.running.is_some() && model.busy.is_none();
        self.daemon.cancel(id).unwrap();
        if live {
            self.join_killed();
        }
    }

    /// Waits for the run of a task that was killed.
    fn join_killed(&mut self) {
        if let Some(running) = self.running.take() {
            running.join().unwrap();
        }
    }
}

impl<const PROCESSES: bool> StateMachineTest for Queue<PROCESSES> {
    type SystemUnderTest = Queue<PROCESSES>;
    type Reference = Model<PROCESSES>;

    fn init_test(_: &Model<PROCESSES>) -> Self {
        let home = Folder::new();
        home.write("config.toml", "order = \"fifo\"\naging = 0.0\n");
        home.write(MARKER, "");
        let lock = File::create(home.store().daemon_lock()).unwrap();
        lock.try_lock().unwrap();
        let (daemon, events) = take_up_queue(&home);
        // What a daemon says of itself as it starts.
        while let Next::Event(_) = events.next(Duration::ZERO) {}
        Queue {
            daemon,
            events,
            taken: None,
            running: None,
            ended: BTreeMap::new(),
            _lock: lock,
            home,
            _limit: testing::time_limit(),
        }
    }

    fn apply(mut queue: Self, model: &Model<PROCESSES>, step: Step) -> Self {
        let daemon = queue.daemon.clone();
        match step {
            Step::Add {
                priority,
                estimate,
                repeat,
                starts,
                ..
            } => {
                // The model has added it already, and knows what it waits for.
                // Refused, it is not there, and it waited for a deleted one.
                let newest = model.tasks.get(&model.last_id);
                let after = if model.refused {
                    (1..=model.last_id).find(|id| !model.tasks.contains_key(id))
                } else {
                    newest.unwrap().after
                };
                let mut new = queue.spec(starts);
                new.spec = Spec {
                    priority,
                    after,
                    repeat,
                    estimate_secs: Some(estimate),
                    ..new.spec
                };
                let added = daemon.submit(new);
                assert_eq!(added.ok(), (!model.refused).then_some(model.last_id));
            }
            Step::Cancel(place) => {
                // The model has cancelled it already, so its id is still there.
                queue.cancel(model.id(place), model);
            }
            Step::CancelBusy => {
                // The model may have let go of it already.
                let busy = daemon.core().queue.run_of().map(|(id, _)| id);
                queue.cancel(busy.unwrap(), model);
            }
            Step::Resubmit(place) => {
                // The place is among the tasks from before the chain was added.
                let kept = daemon.core().queue.ids();
                let old = daemon.core().queue.task(kept[place.index(kept.len())]);
                let done = crate::client::resubmit(&daemon.store, &old, nothing_new());
                assert_eq!(done.is_err(), model.refused, "{:?}", done.err());
            }
            Step::Take => {
                queue.taken = daemon.take_next();
                let starts = |(id, _): &(u64, Submission)| model.tasks[id].starts;
                if PROCESSES && queue.taken.as_ref().is_some_and(starts) {
                    queue.start();
                }
            }
            Step::End { passed } => {
                let code = if passed { 0 } else { FAILED };
                if queue.running.is_some() {
                    queue.join(code);
                } else {
                    let (id, spec) = queue.taken.take().unwrap();
                    if spec.spec.command[0] == NO_PROGRAM {
                        daemon.run(id, spec);
                    } else {
                        // What `run` would make of it, without the process.
                        let cancelled = daemon.core().queue.standing() == Some(Standing::Cancelled);
                        let outcome = match (cancelled, passed) {
                            (true, _) => Outcome::Cancelled(None),
                            (false, true) => Outcome::Succeeded,
                            (false, false) => Outcome::Failed(Some(code)),
                        };
                        daemon.complete(outcome, None);
                    }
                }
            }
            Step::Stop { force, clear } => {
                drop(daemon.stop(Stopping::Stop, force, clear));
                if force {
                    queue.join_killed();
                }
            }
            Step::Resume => daemon.resume().unwrap(),
            Step::Restart => {
                queue.taken = None;
                (queue.daemon, queue.events) = take_up_queue(&queue.home);
            }
            Step::Order { shortest } => {
                let order = if shortest { "shortest" } else { "fifo" };
                crate::client::set_config(&daemon.store, "order", order).unwrap();
            }
            Step::DeleteOld => {
                // Only what ended some time ago is deleted.
                let ids = daemon.core().queue.ids();
                for id in ids {
                    let mut task = daemon.core().queue.task(id);
                    if task.state().is_finished() {
                        task.force_finished(1);
                        daemon.save(&task);
                        daemon.core().queue.put(task);
                    }
                }
                let set = |limit| daemon.store.set_config("keep_logs_gb", limit).unwrap();
                set("0.000000001");
                daemon.tidy();
                set("0");
            }
        }
        queue.daemon.notice();
        let ended: Vec<(u64, State)> = {
            let core = queue.daemon.core();
            let tasks = core.queue.all().into_values();
            let tasks = tasks.filter(|t| t.state().is_finished());
            tasks.map(|t| (t.id, t.state())).collect()
        };
        // Compared before this step's own are added.
        for (id, state) in ended {
            let before = *queue.ended.entry(id).or_insert(state);
            assert_eq!(state, before, "task {id} had ended");
        }
        queue
    }

    fn check_invariants(queue: &Self, model: &Model<PROCESSES>) {
        queue.check(model);
    }

    fn teardown(mut queue: Self, _: Model<PROCESSES>) {
        queue.join(0);
    }
}

impl<const PROCESSES: bool> Queue<PROCESSES> {
    /// What must hold after every step.
    fn check(&self, model: &Model<PROCESSES>) {
        let mut said = Vec::new();
        while let Next::Event(event) = self.events.next(Duration::ZERO) {
            said.push((event.event, event.id, event.state));
        }
        assert_eq!(said, model.said, "what was said");

        let waiting = self.daemon.snapshot(&[], 0).waiting;
        let waiting: Vec<u64> = waiting.iter().map(|view| view.id).collect();
        assert_eq!(waiting, model.waiting(), "the waiting order");

        let core = self.daemon.core();
        assert_eq!(core.queue.stopping().is_some(), model.stopping);
        assert_eq!(core.queue.next_id(), model.last_id + 1);
        let ids = core.queue.ids();
        assert_eq!(ids, model.tasks.keys().copied().collect::<Vec<_>>());

        // The run is the model's.
        let run = core.queue.run_of();
        assert_eq!(run.map(|(id, _)| id), model.busy.map(|busy| busy.id));
        assert_eq!(
            run.is_some_and(|(_, started)| started),
            model.live().is_some()
        );
        let tasks = core.queue.all();
        let running = tasks.values().filter(|t| t.state() == State::Running);
        assert!(running.count() <= 1);

        for (id, &task) in &tasks {
            let expected = &model.tasks[id];
            assert_eq!(task.state(), expected.state, "task {id}");
            assert_eq!(task.spec.priority, expected.priority, "task {id}");
            assert_eq!(task.spec.after, expected.after, "task {id}");
            assert_eq!(task.spec.repeat, expected.repeat, "task {id}");
            assert_eq!(task.spec.resubmit_of, expected.resubmit_of, "task {id}");
            assert_eq!(task.first(), expected.first, "task {id}");
            assert_eq!(task.started_ms().is_some(), expected.started, "task {id}");
            let finished = task.state().is_finished();
            assert_eq!(task.finished_ms().is_some(), finished, "task {id}");
            assert_eq!(task.finished_text().is_some(), finished, "task {id}");
            assert_eq!(task.env().is_none(), finished, "task {id}");
            if let Some(code) = expected.code {
                assert_eq!(task.exit_code(), code, "task {id}");
            }
            if task.state() == State::Queued
                && let Some(after) = task.spec.after
            {
                let after = tasks[&after].state();
                assert!(
                    !after.is_finished() || after == State::Succeeded,
                    "task {id} waits for one that {after:?}"
                );
            }
        }

        // Reading the files again gives the same queue.
        let json = |task: &AnyTask| serde_json::to_value(task).unwrap();
        let read: Vec<_> = self.daemon.store.load_tasks();
        let read: Vec<_> = read.iter().map(|task| json(task)).collect();
        assert_eq!(
            read,
            tasks.values().map(|&task| json(task)).collect::<Vec<_>>()
        );
    }
}

/// A submission that changes nothing of the task it adds again.
fn nothing_new() -> SubmitOptions {
    SubmitOptions {
        command: Vec::new(),
        shell: None,
        cwd: None,
        name: None,
        needs: Vec::new(),
        estimate_secs: None,
        estimator_shell: None,
        priority: None,
        key: None,
        after: None,
        repeat: None,
        env_file: None,
        env: Vec::new(),
        secret_env: Vec::new(),
        deny_file: None,
        force: false,
        rtq_command: None,
        rtq_options: None,
    }
}

/// The process of a task, when the tests give it one: this program again, which
/// ends when the file `GATE` says with what. Only in a folder with `MARKER`, so
/// that it does nothing among the other tests.
const HELPER: &str = "daemon::properties::model::process_of_a_task";
const MARKER: &str = "process-of-a-task";
const GATE: &str = "gate";

#[test]
fn process_of_a_task() {
    if !std::path::Path::new(MARKER).exists() {
        return;
    }
    let started = Instant::now();
    // Not for ever, so that none is left behind by a test that failed.
    while started.elapsed() < Duration::from_secs(60) {
        let said = std::fs::read_to_string(GATE).unwrap_or_default();
        if let Ok(code) = said.parse() {
            std::process::exit(code);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

type Quiet = Queue<false>;
type Busily = Queue<true>;

prop_state_machine! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever is done with the queue, in whatever order, the daemon, what it
    /// says and its files hold what the model does.
    #[test]
    fn the_queue_follows_the_model(sequential 1..60 => Quiet);
}

prop_state_machine! {
    // Each task that is taken starts a process.
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// The same when the tasks have processes, which are run, cancelled and
    /// killed as the scheduler would.
    #[test]
    fn the_queue_follows_the_model_with_processes(sequential 1..30 => Busily);
}
