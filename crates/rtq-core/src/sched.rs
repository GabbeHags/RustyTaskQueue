//! Which task goes next, and what the queue looks like from outside. No side effects.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::{AnyState, OwnEstimates, Priority, Resource, State, Stopping, Task, date_text};
use crate::store::{Config, History, Order};

/// Assumed for a task of unknown length when no waiting task has an estimate.
const UNKNOWN_SECS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Guess,
    Estimator,
    Scripts,
    History,
    Unknown,
}

/// How long a task is expected to run, and where that number comes from.
pub fn expected<S: AnyState + ?Sized>(task: &Task<S>, history: &History) -> (Option<u64>, Source) {
    if let Some(secs) = task.spec.estimate_secs {
        (Some(secs), Source::Guess)
    } else if let Some(secs) = task.own_estimates.and_then(|own| own.estimator_secs) {
        (Some(secs), Source::Estimator)
    } else if let Some(secs) = task.own_estimates.and_then(|own| own.scripts_secs) {
        (Some(secs), Source::Scripts)
    } else if let Some(secs) = history.estimate(&task.spec.key) {
        // The history is of one run.
        let secs = secs.saturating_mul(u64::from(task.spec.runs()));
        (Some(secs), Source::History)
    } else {
        (None, Source::Unknown)
    }
}

/// The queued tasks in the order they will start. A low priority task comes
/// after every normal one, whatever the order and however long it has waited.
/// Only a task that was killed to stop rtq comes before everything.
pub fn order<'a, S: AnyState + ?Sized>(
    queued: Vec<&'a Task<S>>,
    history: &History,
    config: &Config,
    now: u64,
) -> Vec<&'a Task<S>> {
    let mut queued = queued;
    match config.order {
        Order::Fifo => queued.sort_by_key(|t| (t.spec.priority, t.id)),
        Order::Shortest => {
            // A task of unknown length ranks in the middle of the known ones of
            // its priority, so that adding low tasks does not move normal ones.
            let middle = |priority: Priority| {
                let mut known: Vec<u64> = queued
                    .iter()
                    .filter(|t| t.spec.priority == priority)
                    .filter_map(|t| expected(t, history).0)
                    .collect();
                known.sort_unstable();
                known.get(known.len() / 2).copied().unwrap_or(UNKNOWN_SECS)
            };
            let (normal, low) = (middle(Priority::Normal), middle(Priority::Low));
            let score = |t: &Task<S>| {
                let waited = now.saturating_sub(t.submitted_ms) as f64 / 1000.0;
                let (middle, aging) = match t.spec.priority {
                    Priority::Normal => (normal, config.aging),
                    // Its estimate alone places it among the other low tasks.
                    Priority::Low => (low, 0.0),
                };
                expected(t, history).0.unwrap_or(middle) as f64 - aging * waited
            };
            queued.sort_by(|a, b| {
                (a.spec.priority.cmp(&b.spec.priority))
                    .then_with(|| score(a).total_cmp(&score(b)))
                    .then(a.id.cmp(&b.id))
            });
        }
    }
    // Stable, so the others keep their places.
    queued.sort_by_key(|t| !t.first());
    behind_what_they_wait_for(queued)
}

/// Moves each task behind the queued one it waits for, which it would otherwise
/// be shown and counted as starting before.
fn behind_what_they_wait_for<S: ?Sized>(mut sorted: Vec<&Task<S>>) -> Vec<&Task<S>> {
    let mut unplaced: BTreeSet<u64> = sorted.iter().map(|t| t.id).collect();
    let mut placed = Vec::with_capacity(sorted.len());
    while !sorted.is_empty() {
        let next = sorted
            .iter()
            .position(|t| t.spec.after.is_none_or(|id| !unplaced.contains(&id)))
            .unwrap_or(0);
        let task = sorted.remove(next);
        unplaced.remove(&task.id);
        placed.push(task);
    }
    placed
}

/// The queued tasks that can never start, as what one waits for did not succeed,
/// and why. One pass in the order of the ids also finds those that wait for the
/// ones found, as a task only waits for an earlier one.
pub fn never_start<T: Borrow<Task<S>>, S: AnyState + ?Sized>(
    tasks: &BTreeMap<u64, T>,
) -> Vec<(u64, String)> {
    let mut found: Vec<(u64, String)> = Vec::new();
    for task in tasks.values().map(Borrow::borrow) {
        let Some(after) = task.spec.after.filter(|_| task.state() == State::Queued) else {
            continue;
        };
        let what = match tasks.get(&after).map(|t| t.borrow().state()) {
            _ if found.iter().any(|(id, _)| *id == after) => "did not run",
            Some(State::Failed) => "failed",
            Some(State::Cancelled) => "was cancelled",
            Some(State::Interrupted) => "was interrupted",
            Some(State::Queued | State::Running | State::Succeeded) => continue,
            None => "is gone",
        };
        found.push((
            task.id,
            format!("not run: task {after}, which it waited for, {what}"),
        ));
    }
    found
}

/// The tasks that one which has not ended waits for, directly or through others.
/// They are not deleted, so the chain can still be followed and added again.
pub fn waited_for<T: Borrow<Task<S>>, S: AnyState + ?Sized>(
    tasks: &BTreeMap<u64, T>,
) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    let all = tasks.values().map(Borrow::borrow);
    for task in all.filter(|t| !t.state().is_finished()) {
        let mut next = task.spec.after;
        while let Some(id) = next {
            if !found.insert(id) {
                break;
            }
            next = tasks.get(&id).and_then(|t| t.borrow().spec.after);
        }
    }
    found
}

/// Every task tied to `id` by what waits for what, itself included, each after
/// the one it waits for. Fails with a task and the one it waited for when that
/// one has been deleted.
pub fn chain(tasks: &BTreeMap<u64, Task>, id: u64) -> Result<Vec<&Task>, (u64, u64)> {
    let mut first = id;
    while let Some(after) = tasks.get(&first).and_then(|t| t.spec.after) {
        if !tasks.contains_key(&after) {
            return Err((first, after));
        }
        first = after;
    }
    let mut found = BTreeSet::from([first]);
    Ok(tasks
        .values()
        .filter(|t| {
            let tied = t.id == first || t.spec.after.is_some_and(|after| found.contains(&after));
            if tied {
                found.insert(t.id);
            }
            tied
        })
        .collect())
}

/// Whether tasks that waited before and still do have changed places. Tasks
/// that came or went are not a change of order.
pub fn reordered(before: &[u64], after: &[u64]) -> bool {
    let kept = |ids: &[u64], other: &[u64]| -> Vec<u64> {
        let other: BTreeSet<u64> = other.iter().copied().collect();
        ids.iter()
            .copied()
            .filter(|id| other.contains(id))
            .collect()
    };
    kept(before, after) != kept(after, before)
}

/// The ids of the finished tasks to delete so that the rest fit in `limit`
/// bytes, those that finished longest ago first. `tasks` pairs each with its
/// size. Waiting and running tasks do not count.
pub fn over_limit<'a, S: AnyState + ?Sized + 'a>(
    tasks: impl IntoIterator<Item = (&'a Task<S>, u64)>,
    limit: Option<u64>,
) -> Vec<u64> {
    let Some(limit) = limit else {
        return Vec::new();
    };
    let mut finished: Vec<(&Task<S>, u64)> = tasks
        .into_iter()
        .filter(|(t, _)| t.state().is_finished())
        .collect();
    finished.sort_by_key(|(t, _)| (t.finished_ms(), t.id));
    let mut total: u64 = finished.iter().map(|(_, bytes)| bytes).sum();
    let mut over = Vec::new();
    for (task, bytes) in finished {
        if total <= limit {
            break;
        }
        total -= bytes;
        over.push(task.id);
    }
    over
}
/// One task as shown by `rtq list`, `rtq status` and the web page.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct View {
    pub id: u64,
    pub state: State,
    pub title: String,
    pub command: String,
    /// The `rtq` command that added the task, if it was recorded.
    #[serde(default)]
    pub rtq_command: Option<String>,
    /// The options given in it, if they were recorded.
    #[serde(default)]
    pub rtq_options: Option<Vec<(String, String)>>,
    /// The task this one was resubmitted from.
    #[serde(default)]
    pub resubmit_of: Option<u64>,
    /// The task that must succeed before this one starts.
    #[serde(default)]
    pub after: Option<u64>,
    /// Whether that one has yet to end.
    #[serde(default)]
    pub after_pending: bool,
    /// How that one is doing. None when it is gone.
    #[serde(default)]
    pub after_state: Option<State>,
    /// The tasks that wait for this one.
    #[serde(default)]
    pub followers: Vec<u64>,
    /// The same for every task tied to this one by what waits for what: the
    /// number of the first of them. None for a task that stands alone.
    #[serde(default)]
    pub chain: Option<u64>,
    /// The variables given with `--env` or `--secret-env`, hidden values
    /// replaced.
    #[serde(default)]
    pub set_env: BTreeMap<String, String>,
    /// The folders an env file added in front of inherited variables.
    #[serde(default)]
    pub prepended: Vec<(String, String)>,
    pub cwd: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub needs: Vec<Resource>,
    #[serde(default)]
    pub priority: Priority,
    pub submitted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// The three times as they are saved and shown, in local time.
    #[serde(default)]
    pub added_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    pub note: Option<String>,
    pub waited_secs: u64,
    pub run_secs: Option<u64>,
    pub expected_secs: Option<u64>,
    pub source: Source,
    /// What was known when the task was added, if it was recorded.
    #[serde(default)]
    pub own_estimates: Option<OwnEstimates>,
    pub late: bool,
    pub overdue_secs: u64,
    /// Seconds until a queued task is expected to start.
    pub starts_in_secs: Option<u64>,
    /// Set when a task ahead has no estimate or is late, so the real wait is longer.
    pub starts_in_at_least: bool,
    pub log: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub generated_ms: u64,
    /// That time as the page shows it.
    #[serde(default)]
    pub generated_at: String,
    pub daemon_running: bool,
    /// Set while rtq waits for the running task to end before it stops.
    #[serde(default)]
    pub stopping: Option<Stopping>,
    pub order: Order,
    pub running: Vec<View>,
    pub waiting: Vec<View>,
    /// Newest first, and at most as many as were asked for.
    pub finished: Vec<View>,
    pub finished_total: usize,
}

impl Snapshot {
    pub fn find(&self, id: u64) -> Option<&View> {
        self.running
            .iter()
            .chain(&self.waiting)
            .chain(&self.finished)
            .find(|v| v.id == id)
    }
}

pub fn view<S: AnyState + ?Sized>(
    task: &Task<S>,
    history: &History,
    log: String,
    now: u64,
) -> View {
    let (expected_secs, source) = expected(task, history);
    let run_secs = task.run_secs(now);
    let overdue_secs = match (run_secs, expected_secs) {
        (Some(run), Some(exp)) if task.state() == State::Running => run.saturating_sub(exp),
        _ => 0,
    };
    let waited_until = task.started_ms().or(task.finished_ms()).unwrap_or(now);
    View {
        id: task.id,
        state: task.state(),
        title: task.spec.title(),
        command: task.spec.command_line(),
        rtq_command: task.spec.rtq_command.clone(),
        rtq_options: task.spec.rtq_options.clone(),
        resubmit_of: task.spec.resubmit_of,
        after: task.spec.after,
        after_pending: false,
        after_state: None,
        followers: Vec::new(),
        chain: None,
        set_env: task.spec.set_env.clone(),
        prepended: task.spec.prepended.clone(),
        cwd: task.spec.cwd.clone(),
        worktree: task.spec.worktree.clone(),
        branch: task.spec.branch.clone(),
        needs: task.spec.needs.clone(),
        priority: task.spec.priority,
        submitted_ms: task.submitted_ms,
        started_ms: task.started_ms(),
        finished_ms: task.finished_ms(),
        added_at: task.added_text(),
        started_at: task.started_text(),
        finished_at: task.finished_text(),
        exit_code: task.exit_code(),
        note: task.note().map(str::to_string),
        waited_secs: waited_until.saturating_sub(task.submitted_ms) / 1000,
        run_secs,
        expected_secs,
        source,
        own_estimates: task.own_estimates,
        late: overdue_secs > 0,
        overdue_secs,
        starts_in_secs: None,
        starts_in_at_least: false,
        log,
    }
}

/// Fills in what a view cannot know from its task alone. It takes every task,
/// as those left out of a snapshot still hold a chain together.
fn tie<'a, S: AnyState + ?Sized>(
    tasks: &[&Task<S>],
    views: impl IntoIterator<Item = &'a mut View>,
) {
    let mut sorted = tasks.to_vec();
    sorted.sort_by_key(|t| t.id);
    let mut first = BTreeMap::new();
    let mut followers: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    // In the order of the ids, as a task only waits for an earlier one.
    for task in sorted {
        if let Some(after) = task.spec.after {
            // A deleted task still names the chain of those that waited for it.
            let root = *first.entry(after).or_insert(after);
            first.insert(task.id, root);
            followers.entry(after).or_default().push(task.id);
        }
    }
    let states: BTreeMap<u64, State> = tasks.iter().map(|t| (t.id, t.state())).collect();
    for view in views {
        view.after_state = view.after.and_then(|id| states.get(&id).copied());
        view.after_pending = view.after_state.is_some_and(|s| !s.is_finished());
        view.followers = followers.get(&view.id).cloned().unwrap_or_default();
        view.chain = first.get(&view.id).copied();
    }
}

/// The queue as shown. The tasks `asked` for are among the finished ones even
/// when the limit would leave them out.
pub fn snapshot<'a, S: AnyState + ?Sized + 'a>(
    tasks: impl IntoIterator<Item = &'a Task<S>>,
    history: &History,
    config: &Config,
    log_of: impl Fn(u64) -> String,
    now: u64,
    finished_limit: usize,
    asked: &[u64],
) -> Snapshot {
    let tasks: Vec<&Task<S>> = tasks.into_iter().collect();
    let (mut running, mut queued, mut finished) = (Vec::new(), Vec::new(), Vec::new());
    for &task in &tasks {
        match task.state() {
            State::Running => running.push(task),
            State::Queued => queued.push(task),
            _ => finished.push(task),
        }
    }
    finished.sort_by_key(|t| std::cmp::Reverse((t.finished_ms(), t.id)));
    let finished_total = finished.len();
    let left_out = finished.split_off(finished_limit.min(finished.len()));
    let asked: BTreeSet<u64> = asked.iter().copied().collect();
    finished.extend(left_out.into_iter().filter(|t| asked.contains(&t.id)));

    let make = |t: &Task<S>| view(t, history, log_of(t.id), now);
    let running: Vec<View> = running.into_iter().map(make).collect();

    let mut ahead = 0;
    let mut at_least = false;
    for v in &running {
        match v.expected_secs {
            Some(exp) if !v.late => ahead += exp.saturating_sub(v.run_secs.unwrap_or(0)),
            _ => at_least = true,
        }
    }
    let waiting = order(queued, history, config, now)
        .into_iter()
        .map(|t| {
            let mut v = make(t);
            v.starts_in_secs = Some(ahead);
            v.starts_in_at_least = at_least;
            match v.expected_secs {
                Some(exp) => ahead += exp,
                None => at_least = true,
            }
            v
        })
        .collect();

    let mut snapshot = Snapshot {
        generated_ms: now,
        generated_at: date_text(now),
        daemon_running: false,
        stopping: None,
        order: config.order,
        running,
        waiting,
        finished: finished.into_iter().map(make).collect(),
        finished_total,
    };
    tie(
        &tasks,
        (snapshot.running.iter_mut())
            .chain(&mut snapshot.waiting)
            .chain(&mut snapshot.finished),
    );
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Spec;

    #[test]
    fn a_view_and_a_snapshot_carry_their_times_as_text() {
        let mut task = crate::testing::task(1, State::Succeeded, Spec::default());
        task.force_started(Some(1000));
        task.force_finished(2000);
        let view = view(&task, &History::default(), String::new(), 3000);
        assert_eq!(view.added_at, task.added_text());
        assert_eq!(view.started_at, task.started_text());
        assert_eq!(view.finished_at, task.finished_text());
        let log = |_| String::new();
        let shot = snapshot(
            [&task],
            &History::default(),
            &Config::default(),
            log,
            3000,
            0,
            &[],
        );
        assert_eq!(shot.generated_at, date_text(3000));
    }

    #[test]
    fn only_tasks_that_change_places_are_a_new_order() {
        assert!(reordered(&[1, 2, 3], &[2, 1, 3]));
        assert!(!reordered(&[1, 2, 3], &[4, 1, 3, 5]));
        assert!(!reordered(&[], &[1]));
    }

    fn task(id: u64, estimate: Option<u64>, submitted_secs: u64) -> Task {
        let mut t = crate::testing::queued(
            id,
            Spec {
                estimate_secs: estimate,
                key: format!("key{id}"),
                ..Spec::default()
            },
        );
        t.submitted_ms = submitted_secs * 1000;
        t
    }

    fn ids(tasks: &[&Task]) -> Vec<u64> {
        tasks.iter().map(|t| t.id).collect()
    }

    fn sorted(tasks: &[Task], config: &Config, now_secs: u64) -> Vec<u64> {
        ids(&order(
            tasks.iter().collect(),
            &History::default(),
            config,
            now_secs * 1000,
        ))
    }

    #[test]
    fn fifo_keeps_arrival_order() {
        let config = Config {
            order: Order::Fifo,
            ..Config::default()
        };
        let tasks = [task(2, Some(1), 0), task(1, Some(900), 0)];
        assert_eq!(sorted(&tasks, &config, 10), [1, 2]);
    }

    #[test]
    fn shortest_first_with_unknown_in_the_middle() {
        let tasks = [
            task(1, Some(600), 0),
            task(2, None, 0),
            task(3, Some(30), 0),
            task(4, Some(900), 0),
        ];
        // The middle of 30, 600, 900 is 600, so task 2 ties with task 1.
        assert_eq!(sorted(&tasks, &Config::default(), 0), [3, 1, 2, 4]);
    }

    fn map(tasks: impl IntoIterator<Item = Task>) -> BTreeMap<u64, Task> {
        tasks.into_iter().map(|t| (t.id, t)).collect()
    }

    /// A task that waits for another.
    fn then(id: u64, estimate: u64, after: u64) -> Task {
        let mut t = task(id, Some(estimate), 0);
        t.spec.after = Some(after);
        t
    }

    #[test]
    fn a_task_is_ordered_behind_the_one_it_waits_for() {
        let tasks = [
            task(1, Some(600), 0),
            then(2, 1, 1),
            then(3, 1, 2),
            task(4, Some(900), 0),
            then(5, 1, 9),
        ];
        // 9 is not waiting, so 5 is ordered by its estimate alone.
        assert_eq!(sorted(&tasks, &Config::default(), 0), [5, 1, 2, 3, 4]);
    }

    #[test]
    fn whoever_waits_for_a_task_that_did_not_succeed_never_starts() {
        let mut failed = task(1, None, 0);
        failed.force_state(State::Failed);
        let mut succeeded = task(2, None, 0);
        succeeded.force_state(State::Succeeded);
        let tasks = map([
            failed,
            succeeded,
            then(3, 1, 1),
            then(4, 1, 3),
            then(5, 1, 2),
            then(6, 1, 5),
        ]);
        let found = never_start(&tasks);
        assert_eq!(
            found,
            [
                (3, "not run: task 1, which it waited for, failed".into()),
                (
                    4,
                    "not run: task 3, which it waited for, did not run".into()
                ),
            ]
        );
    }

    #[test]
    fn what_an_unfinished_task_waits_for_is_followed_to_the_start() {
        let mut first = task(1, None, 0);
        first.force_state(State::Succeeded);
        let mut second = then(2, 1, 1);
        second.force_state(State::Succeeded);
        let mut aside = task(4, None, 0);
        aside.force_state(State::Succeeded);
        let tasks = map([first, second, then(3, 1, 2), aside]);
        assert_eq!(waited_for(&tasks), BTreeSet::from([1, 2]));
    }

    #[test]
    fn a_chain_is_found_from_any_of_its_tasks() {
        let tasks = map([
            task(1, None, 0),
            task(2, None, 0),
            then(3, 1, 1),
            then(4, 1, 1),
            then(5, 1, 3),
            then(7, 1, 6),
        ]);
        for id in [1, 3, 4, 5] {
            assert_eq!(ids(&chain(&tasks, id).unwrap()), [1, 3, 4, 5], "{id}");
        }
        assert_eq!(ids(&chain(&tasks, 2).unwrap()), [2]);
        assert_eq!(chain(&tasks, 7).unwrap_err(), (7, 6));
    }

    #[test]
    fn a_long_task_that_has_waited_goes_first() {
        let tasks = [task(1, Some(600), 0), task(2, Some(30), 900)];
        assert_eq!(sorted(&tasks, &Config::default(), 900), [1, 2]);
        let no_aging = Config {
            aging: 0.0,
            ..Config::default()
        };
        assert_eq!(sorted(&tasks, &no_aging, 900), [2, 1]);
    }

    fn low(mut task: Task) -> Task {
        task.spec.priority = Priority::Low;
        task
    }

    #[test]
    fn low_tasks_wait_for_normal_ones_however_long_they_have_waited() {
        let tasks = [
            low(task(1, Some(600), 0)),
            low(task(2, Some(30), 90_000)),
            task(3, Some(900), 90_000),
        ];
        // Task 1 has waited a day, which counts for nothing: the low tasks go
        // by their estimates.
        assert_eq!(sorted(&tasks, &Config::default(), 90_000), [3, 2, 1]);
        let fifo = Config {
            order: Order::Fifo,
            ..Config::default()
        };
        assert_eq!(sorted(&tasks, &fifo, 90_000), [3, 1, 2]);
    }

    #[test]
    fn an_unknown_length_ranks_among_tasks_of_its_priority() {
        let tasks = [
            task(1, Some(100), 0),
            task(2, None, 0),
            low(task(3, Some(10), 0)),
            low(task(4, None, 0)),
            low(task(5, Some(20), 0)),
            low(task(6, Some(30), 0)),
        ];
        // The low estimates do not move the middle of the normal ones, or task 2
        // would be taken for 30 seconds and go first.
        assert_eq!(sorted(&tasks, &Config::default(), 0), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn waiting_time_counts_up_until_the_task_starts() {
        let waited = |t: &Task, now_secs: u64| {
            view(t, &History::default(), String::new(), now_secs * 1000).waited_secs
        };
        let mut t = task(1, None, 10);
        assert_eq!(waited(&t, 70), 60);
        assert_eq!(waited(&t, 130), 120);
        t.force_state(State::Running);
        t.force_started(Some(100_000));
        assert_eq!(waited(&t, 130), 90);
    }

    #[test]
    fn no_task_is_expected_to_start_before_the_one_it_waits_for_has_ended() {
        // The short task 3 would go first if it did not wait for the long one.
        let tasks = [
            task(1, Some(600), 0),
            task(2, Some(100), 0),
            then(3, 1, 1),
            then(4, 1, 3),
        ];
        for order in [Order::Fifo, Order::Shortest] {
            let config = Config {
                order,
                ..Config::default()
            };
            let snap = snapshot(
                &tasks,
                &History::default(),
                &config,
                |_| String::new(),
                0,
                10,
                &[],
            );
            let start = |id| snap.find(id).unwrap().starts_in_secs.unwrap();
            assert!(start(3) >= start(1) + 600, "{order:?}");
            assert!(start(4) > start(3), "{order:?}");
            assert!(snap.find(4).unwrap().after_pending);
        }
    }

    #[test]
    fn a_view_says_how_the_task_it_waits_for_is_doing() {
        let mut failed = task(1, None, 0);
        failed.force_state(State::Failed);
        // Task 9 has been deleted.
        let tasks = [failed, then(2, 1, 1), then(3, 1, 2), then(4, 1, 9)];
        let snap = snapshot(
            &tasks,
            &History::default(),
            &Config::default(),
            |_| String::new(),
            0,
            0,
            &[],
        );
        // Also when the task it names is left out of the finished ones.
        assert!(snap.find(1).is_none());
        let after = |id| snap.find(id).unwrap().after_state;
        assert_eq!(after(2), Some(State::Failed));
        assert_eq!(after(3), Some(State::Queued));
        assert_eq!(after(4), None);
    }

    #[test]
    fn a_chain_is_named_by_its_first_task_even_when_tasks_are_left_out() {
        let finished = |mut t: Task, at: u64| {
            t.force_state(State::Succeeded);
            t.force_finished(at);
            t
        };
        // Task 3 waited for task 2, which has been deleted.
        let tasks = [
            finished(task(1, None, 0), 1),
            finished(then(4, 1, 1), 2),
            finished(then(3, 1, 2), 3),
            then(5, 1, 4),
            task(6, None, 0),
        ];
        let snap = snapshot(
            &tasks,
            &History::default(),
            &Config::default(),
            |_| String::new(),
            0,
            1,
            &[1],
        );
        let tied = |id| {
            let view = snap.find(id).unwrap();
            (view.chain, view.followers.clone())
        };
        // Only task 5 waits for one that has yet to end, and task 4 had.
        assert!(!snap.find(5).unwrap().after_pending);
        // Task 4 is over the limit, and still ties task 5 to task 1.
        assert!(snap.find(4).is_none());
        assert_eq!(tied(1), (Some(1), vec![4]));
        assert_eq!(tied(5), (Some(1), vec![]));
        assert_eq!(tied(3), (Some(2), vec![]));
        assert_eq!(tied(6), (None, vec![]));
    }

    #[test]
    fn expected_start_adds_up_and_marks_unknowns() {
        let mut running = task(1, Some(100), 0);
        running.force_state(State::Running);
        running.force_started(Some(0));
        let tasks = [
            running,
            task(2, Some(10), 0),
            task(3, None, 0),
            task(4, Some(50), 0),
        ];
        let config = Config {
            order: Order::Fifo,
            ..Config::default()
        };
        let snap = snapshot(
            &tasks,
            &History::default(),
            &config,
            |_| String::new(),
            40_000,
            10,
            &[],
        );
        let starts: Vec<_> = snap
            .waiting
            .iter()
            .map(|v| (v.starts_in_secs.unwrap(), v.starts_in_at_least))
            .collect();
        assert_eq!(starts, [(60, false), (70, false), (70, true)]);
        assert!(!snap.running[0].late);
        let later = snapshot(
            &tasks,
            &History::default(),
            &config,
            |_| String::new(),
            130_000,
            10,
            &[],
        );
        assert!(later.running[0].late);
        assert_eq!(later.running[0].overdue_secs, 30);
        // How much longer a late task takes is not known.
        assert!(later.waiting.iter().all(|v| v.starts_in_at_least));
    }

    #[test]
    fn an_unknown_length_is_taken_for_the_middle_of_five_known_ones() {
        let tasks = [
            task(1, Some(50), 0),
            task(2, Some(40), 0),
            task(3, None, 0),
            task(4, Some(30), 0),
            task(5, Some(20), 0),
            task(6, Some(10), 0),
        ];
        // Task 3 ties with task 4 and was added first.
        assert_eq!(sorted(&tasks, &Config::default(), 0), [6, 5, 3, 4, 2, 1]);
    }

    #[test]
    fn a_short_wait_does_not_outweigh_a_long_estimate() {
        let tasks = [task(1, Some(600), 0), task(2, Some(30), 10)];
        assert_eq!(sorted(&tasks, &Config::default(), 10), [2, 1]);
    }

    #[test]
    fn the_oldest_finished_tasks_go_until_the_rest_fit() {
        let finished = |id, at| {
            let mut t = task(id, None, 0);
            t.force_state(State::Succeeded);
            t.force_finished(at);
            t
        };
        let tasks = [
            (finished(5, 4), 40),
            (finished(6, 1), 10),
            (task(7, None, 0), 500),
            (finished(8, 3), 30),
            (finished(9, 2), 20),
        ];
        let over = |limit| over_limit(tasks.iter().map(|(t, bytes)| (t, *bytes)), limit);
        // Removing the two oldest leaves exactly the limit.
        assert_eq!(over(Some(70)), [6, 9]);
        assert_eq!(over(Some(100)), [0u64; 0]);
        assert_eq!(over(None), [0u64; 0]);
    }

    #[test]
    fn only_a_running_task_is_overdue() {
        let mut t = task(1, Some(10), 0);
        t.force_state(State::Succeeded);
        t.force_started(Some(0));
        t.force_finished(100_000);
        let view = view(&t, &History::default(), String::new(), 100_000);
        assert_eq!((view.late, view.overdue_secs), (false, 0));
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;
    use crate::model::Spec;

    const STATES: [State; 6] = [
        State::Queued,
        State::Running,
        State::Succeeded,
        State::Failed,
        State::Cancelled,
        State::Interrupted,
    ];

    /// Queued tasks with numbers of their own, in any order. One may wait for
    /// any number, also one that is not there or that waits for it in turn.
    fn queued(waits: bool) -> impl Strategy<Value = Vec<Task>> {
        let rest = (
            proptest::option::of(prop_oneof![0..1000u64, any::<u64>()]),
            prop_oneof![Just(Priority::Normal), Just(Priority::Low)],
            any::<u64>(),
            proptest::option::of(0..20u64),
            "[a-c]",
        );
        proptest::collection::btree_map(0..20u64, rest, 0..12)
            .prop_map(move |tasks| {
                tasks
                    .into_iter()
                    .map(
                        |(id, (estimate_secs, priority, submitted_ms, after, key))| {
                            let spec = Spec {
                                estimate_secs,
                                priority,
                                key,
                                after: after.filter(|_| waits),
                                ..Spec::default()
                            };
                            let mut task = crate::testing::queued(id, spec);
                            task.submitted_ms = submitted_ms;
                            task
                        },
                    )
                    .collect::<Vec<_>>()
            })
            .prop_shuffle()
    }

    fn history() -> impl Strategy<Value = History> {
        proptest::collection::vec(("[a-c]", any::<u64>()), 0..12).prop_map(History::from_runs)
    }

    fn sorted(tasks: &[Task], history: &History, config: &Config, now: u64) -> Vec<u64> {
        order(tasks.iter().collect(), history, config, now)
            .iter()
            .map(|task| task.id)
            .collect()
    }

    /// Either order, with any weight on the time waited.
    fn config() -> impl Strategy<Value = Config> {
        (any::<bool>(), any::<f64>()).prop_map(|(shortest, aging)| Config {
            order: if shortest {
                Order::Shortest
            } else {
                Order::Fifo
            },
            aging,
            ..Config::default()
        })
    }

    /// Tasks as the queue holds them, by number. One may wait for an earlier
    /// number, which may be of a task that has been deleted. Half are queued or
    /// more, as only those can make up a chain that will never start.
    fn waiting() -> impl Strategy<Value = BTreeMap<u64, Task>> {
        let state = prop_oneof![Just(State::Queued), proptest::sample::select(&STATES[..])];
        let after = proptest::option::of(any::<proptest::sample::Index>());
        // No task is numbered 0, so waiting for it is waiting for a deleted one.
        proptest::collection::btree_map(1..16u64, (state, after), 0..12).prop_map(|tasks| {
            tasks
                .into_iter()
                .map(|(id, (state, after))| {
                    let spec = Spec {
                        after: after.map(|at| at.index(id as usize) as u64),
                        ..Spec::default()
                    };
                    let mut task = crate::testing::queued(id, spec);
                    task.force_state(state);
                    (id, task)
                })
                .collect()
        })
    }

    /// Any state, ended at one of few times so that some end together, and with
    /// its size.
    fn sized() -> impl Strategy<Value = Vec<(Task, u64)>> {
        let state = proptest::sample::select(&STATES[..]);
        let rest = (state, proptest::option::of(0..5u64), 0..1000u64);
        proptest::collection::btree_map(any::<u64>(), rest, 0..12)
            .prop_map(|tasks| {
                tasks
                    .into_iter()
                    .map(|(id, (state, finished_ms, bytes))| {
                        let mut task = crate::testing::queued(id, Spec::default());
                        task.force_state(state);
                        if let (true, Some(ms)) = (state.is_finished(), finished_ms) {
                            task.force_finished(ms);
                        }
                        (task, bytes)
                    })
                    .collect::<Vec<_>>()
            })
            .prop_shuffle()
    }

    /// The numbers of tasks before and after some left and others came.
    fn came_and_went() -> impl Strategy<Value = (Vec<u64>, Vec<u64>)> {
        let before = proptest::collection::btree_set(0..100u64, 0..12)
            .prop_map(|ids| ids.into_iter().collect::<Vec<_>>())
            .prop_shuffle();
        let came = proptest::collection::btree_set(100..200u64, 0..6);
        let stays = proptest::collection::vec(any::<bool>(), 12);
        let places = proptest::collection::vec(any::<proptest::sample::Index>(), 6);
        (before, came, stays, places).prop_map(|(before, came, stays, places)| {
            let mut after: Vec<u64> = before
                .iter()
                .zip(&stays)
                .filter(|(_, stays)| **stays)
                .map(|(id, _)| *id)
                .collect();
            for (id, place) in came.into_iter().zip(places) {
                after.insert(place.index(after.len() + 1), id);
            }
            (before, after)
        })
    }

    proptest! {
        #[test]
        fn each_waiting_task_is_ordered_once(
            tasks in queued(true),
            history in history(),
            config in config(),
            now in any::<u64>(),
        ) {
            let mut got = sorted(&tasks, &history, &config, now);
            got.sort_unstable();
            let mut given: Vec<u64> = tasks.iter().map(|task| task.id).collect();
            given.sort_unstable();
            prop_assert_eq!(got, given);
        }

        /// Numbers are given out as tasks arrive. Low priority ones still come
        /// last.
        #[test]
        fn fifo_keeps_arrival_order(
            tasks in queued(false),
            history in history(),
            now in any::<u64>(),
        ) {
            let config = Config {
                order: Order::Fifo,
                ..Config::default()
            };
            let mut arrived: Vec<&Task> = tasks.iter().collect();
            arrived.sort_by_key(|task| (task.spec.priority, task.id));
            let arrived: Vec<u64> = arrived.iter().map(|task| task.id).collect();
            prop_assert_eq!(sorted(&tasks, &history, &config, now), arrived);
        }

        #[test]
        fn a_task_is_ordered_after_the_queued_one_it_waits_for(
            mut tasks in queued(true),
            history in history(),
            config in config(),
            now in any::<u64>(),
        ) {
            // Only an earlier task can be waited for.
            for task in &mut tasks {
                task.spec.after = task.spec.after.filter(|&after| after < task.id);
            }
            let got = sorted(&tasks, &history, &config, now);
            let place = |id| got.iter().position(|&other| other == id);
            for task in &tasks {
                if let Some(before) = task.spec.after.and_then(place) {
                    prop_assert!(place(task.id) > Some(before), "task {} in {:?}", task.id, got);
                }
            }
        }

        /// As no task waits in a circle, only one set of tasks fits this.
        #[test]
        fn only_queued_tasks_that_wait_in_vain_never_start(tasks in waiting()) {
            let found = never_start(&tasks);
            let never: BTreeSet<u64> = found.iter().map(|(id, _)| *id).collect();
            prop_assert_eq!(never.len(), found.len());
            let in_vain: BTreeSet<u64> = tasks
                .values()
                .filter(|task| task.state() == State::Queued)
                .filter(|task| {
                    task.spec.after.is_some_and(|after| {
                        never.contains(&after)
                            || tasks.get(&after).is_none_or(|one| {
                                matches!(
                                    one.state(),
                                    State::Failed | State::Cancelled | State::Interrupted
                                )
                            })
                    })
                })
                .map(|task| task.id)
                .collect();
            prop_assert_eq!(never, in_vain);
        }

        /// What an unfinished task waits for, what that waited for and so on,
        /// and nothing else.
        #[test]
        fn what_unfinished_tasks_wait_for_is_kept(tasks in waiting()) {
            let kept = waited_for(&tasks);
            let wanted: BTreeSet<u64> = tasks
                .values()
                .filter(|task| !task.state().is_finished() || kept.contains(&task.id))
                .filter_map(|task| task.spec.after)
                .collect();
            prop_assert_eq!(kept, wanted);
        }

        #[test]
        fn a_chain_puts_each_task_after_the_one_it_waits_for(tasks in waiting()) {
            let after = |id: u64| tasks.get(&id).and_then(|task| task.spec.after);
            for &id in tasks.keys() {
                match chain(&tasks, id) {
                    Ok(found) => {
                        let ids: Vec<u64> = found.iter().map(|task| task.id).collect();
                        prop_assert!(ids.contains(&id), "{} not in {:?}", id, ids);
                        prop_assert_eq!(found[0].spec.after, None);
                        for (at, task) in found.iter().enumerate().skip(1) {
                            let earlier = &ids[..at];
                            prop_assert!(
                                task.spec.after.is_some_and(|one| earlier.contains(&one)),
                                "{} in {:?}", task.id, ids
                            );
                        }
                        // None that waits for one of them is left out.
                        for task in tasks.values() {
                            if task.spec.after.is_some_and(|one| ids.contains(&one)) {
                                prop_assert!(ids.contains(&task.id), "{} left out", task.id);
                            }
                        }
                    }
                    Err((task, gone)) => {
                        prop_assert_eq!(after(task), Some(gone));
                        prop_assert!(!tasks.contains_key(&gone));
                        // The one named is `id` or one that it waits for.
                        let mut at = Some(id);
                        while at.is_some_and(|at| at != task) {
                            at = at.and_then(after);
                        }
                        prop_assert_eq!(at, Some(task));
                    }
                }
            }
        }

        #[test]
        fn each_view_says_how_the_task_it_waits_for_is_doing(
            (tasks, states, limit) in (
                queued(true),
                proptest::collection::vec(proptest::sample::select(&STATES[..]), 12),
                0..12usize,
            )
        ) {
            let mut tasks = tasks;
            for (task, state) in tasks.iter_mut().zip(states) {
                task.force_state(state);
                // They play no part here, and the largest do not add up.
                task.spec.estimate_secs = None;
            }
            let snap = snapshot(
                &tasks,
                &History::default(),
                &Config::default(),
                |_| String::new(),
                0,
                limit,
                &[],
            );
            let shown = snap.running.iter().chain(&snap.waiting).chain(&snap.finished);
            for view in shown {
                // Also of a task that is over the limit and so not shown.
                let after = view.after.and_then(|id| tasks.iter().find(|t| t.id == id));
                prop_assert_eq!(view.after_state, after.map(|t| t.state()));
                prop_assert_eq!(view.after_pending, after.is_some_and(|t| !t.state().is_finished()));
            }
        }

        #[test]
        fn tasks_that_come_or_go_are_not_a_new_order((before, after) in came_and_went()) {
            prop_assert!(!reordered(&before, &after));
        }

        #[test]
        fn only_the_oldest_finished_tasks_are_over_a_limit(
            tasks in sized(),
            limit in proptest::option::of(0..5000u64),
        ) {
            let over = over_limit(tasks.iter().map(|(task, bytes)| (task, *bytes)), limit);
            let Some(limit) = limit else {
                prop_assert!(over.is_empty());
                return Ok(());
            };
            let mut finished: Vec<&(Task, u64)> = tasks
                .iter()
                .filter(|(task, _)| task.state().is_finished())
                .collect();
            finished.sort_by_key(|(task, _)| (task.finished_ms(), task.id));
            let oldest: Vec<u64> = finished.iter().map(|(task, _)| task.id).collect();
            prop_assert!(oldest.starts_with(&over), "{:?} of {:?}", over, oldest);
            let kept: u64 = finished[over.len()..].iter().map(|(_, bytes)| bytes).sum();
            prop_assert!(kept <= limit, "{} kept", kept);
            // With one task fewer the rest would not have fitted.
            if let Some(last) = over.len().checked_sub(1) {
                prop_assert!(kept + finished[last].1 > limit, "{} too many", over.len());
            }
        }
    }
}
