//! The same steps on a queue with a background process and on one without: the
//! answers, the tasks shown, their files and what rtq's log says of them must
//! be the same. The background process is taken up from its files as at a start,
//! and has no scheduler, as without it no task starts either.

use proptest::prelude::*;
use proptest::sample::{Index, select};
use serde_json::Value;

use super::super::*;
use crate::client;
use crate::testing::{self, Folder};

/// A task that is there before rtq is asked anything.
#[derive(Clone, Debug)]
struct Left {
    state: State,
    after: Option<Index>,
}

#[derive(Clone, Debug)]
enum Step {
    Add {
        after: Option<Index>,
    },
    Cancel(Index),
    /// `rtq stop --clear`.
    Clear,
    /// Only looks, which changes nothing.
    Look,
}

fn left() -> impl Strategy<Value = Left> {
    let states = vec![
        State::Queued,
        State::Running,
        State::Succeeded,
        State::Failed,
    ];
    let after = proptest::option::of(any::<Index>());
    (select(states), after).prop_map(|(state, after)| Left { state, after })
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => proptest::option::of(any::<Index>()).prop_map(|after| Step::Add { after }),
        3 => any::<Index>().prop_map(Step::Cancel),
        1 => Just(Step::Clear),
        1 => Just(Step::Look),
    ]
}

fn spec(cwd: &Folder, after: Option<u64>) -> Submission {
    let spec = Spec {
        cwd: cwd.path().display().to_string(),
        key: "job".into(),
        after,
        ..testing::shell_spec("echo")
    };
    testing::with_env(spec, [("NAME".to_string(), "value".to_string())].into())
}

/// Without the times, which differ, and where the queue is.
fn timeless(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for apart in ["log", "waited_secs", "run_secs"] {
                fields.remove(apart);
            }
            for (name, value) in fields {
                if (name.ends_with("_ms") || name.ends_with("_at")) && !value.is_null() {
                    *value = Value::Null;
                } else {
                    timeless(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(timeless),
        _ => {}
    }
}

fn shown(snapshot: Snapshot) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap();
    timeless(&mut value);
    let fields = value.as_object_mut().unwrap();
    // Only a background process is running or stopping.
    fields.remove("daemon_running");
    fields.remove("stopping");
    // They are listed by when they ended.
    let finished = fields["finished"].as_array_mut().unwrap();
    finished.sort_by_key(|task| task["id"].as_u64());
    value
}

fn files(store: &Store) -> Value {
    let mut value = serde_json::to_value(store.load_tasks()).unwrap();
    timeless(&mut value);
    value
}

/// What rtq's log says was done to tasks.
fn logged(store: &Store) -> Vec<String> {
    let Ok(files) = std::fs::read_dir(store.log_dir()) else {
        return Vec::new();
    };
    let text: String = files
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect();
    text.lines()
        .filter_map(|line| Some(&line[line.find("task ")?..]))
        .map(|said| said.trim_end_matches(" during an update").to_string())
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn the_files_and_the_background_process_change_the_queue_alike(
        left in proptest::collection::vec(left(), 0..6),
        steps in proptest::collection::vec(step(), 1..12),
    ) {
        let (served, alone, cwd) = (Folder::new(), Folder::new(), Folder::new());
        let (served_store, alone_store) = (served.store(), alone.store());
        let mut last = 0;
        let mut running = false;
        for task in left {
            let after = task.after.filter(|_| last > 0).map(|i| i.index(last) as u64 + 1);
            // No more than one task runs at a time.
            let state = match task.state {
                State::Running if running => State::Queued,
                state => state,
            };
            running |= state == State::Running;
            last += 1;
            let task = testing::task(last as u64, state, spec(&cwd, after));
            served_store.save_task(&task).unwrap();
            alone_store.save_task(&task).unwrap();
        }
        // Without rtq, a command adds a task itself only during an update.
        client::begin_update(&alone_store).unwrap();

        let daemon = Arc::new(tests::daemon_in(served.path()));
        let config = daemon.store.config().unwrap();
        let (core, startup) = take_up(&daemon.store, &config, false).unwrap();
        *daemon.core() = core;
        for event in startup {
            daemon.tell(event);
        }

        // Nothing is written until something changes the queue.
        let mut changed = false;
        for step in steps {
            // One past the last, so that some name a task that is not there.
            let id = |i: &Index| i.index(served_store.last_id() as usize + 1) as u64 + 1;
            let (with, without) = match &step {
                Step::Add { after } => {
                    let after = after.as_ref().map(id);
                    (
                        daemon.submit(spec(&cwd, after)).map(|id| id.to_string()),
                        client::add(&alone_store, spec(&cwd, after)).map(|id| id.to_string()),
                    )
                }
                Step::Cancel(which) => {
                    let which = id(which);
                    (daemon.cancel(which), client::cancel(&alone_store, which))
                }
                Step::Clear => {
                    drop(daemon.stop(Stopping::Stop, false, true));
                    let stopped = client::stop(&alone_store, false, true, |_| {});
                    (Ok(String::new()), stopped.map(|_| String::new()))
                }
                Step::Look => (Ok(String::new()), Ok(String::new())),
            };
            prop_assert_eq!(
                with.map_err(|e| e.to_string()),
                without.map_err(|e| e.to_string()),
                "{:?}",
                step
            );
            changed |= !matches!(step, Step::Look);
            prop_assert_eq!(
                shown(daemon.snapshot(&[], usize::MAX)),
                shown(client::snapshot(&alone_store, &[], usize::MAX).unwrap()),
                "{:?}",
                step
            );
            if changed {
                prop_assert_eq!(files(&served_store), files(&alone_store), "{:?}", step);
                prop_assert_eq!(logged(&served_store), logged(&alone_store), "{:?}", step);
            }
        }
    }
}
