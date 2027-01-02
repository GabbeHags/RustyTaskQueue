//! The life of one run as the daemon drives it. Each stage is a type of its own
//! that only has the step to the next one: `Starting`, `Running`, `Ended` and
//! `Recorded`. Each step takes the stage by value, so none can be taken twice.

use std::io;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rtq_sys::ProcessTree;

use super::{Daemon, Running as Handle, look, open_log, start_into, watch};
use crate::model::{Outcome, Submission};
use crate::processes::Tracker;
use crate::queue::{Input, Standing};
use crate::repeat;
use crate::usage::{self, Usage};

/// What is recorded of a task, from its first process to its last.
struct Record {
    id: u64,
    submission: Submission,
    tally: repeat::Tally,
    processes: Arc<Mutex<Tracker>>,
    usage: Arc<Mutex<Usage>>,
    began: Instant,
}

/// A task that was taken, with no process for its next run yet.
pub(super) struct Starting {
    record: Record,
    /// None before the first.
    earlier: Option<Earlier>,
}

/// What the runs before have left for the next.
struct Earlier {
    /// The number of the last one, whether or not it could start.
    run: u32,
    /// How the last process ended.
    status: io::Result<ExitStatus>,
}

/// A run with a process.
pub(super) struct Running {
    record: Record,
    run: u32,
    child: Child,
    tree: Arc<ProcessTree>,
}

/// No other process of the task is to start.
pub(super) struct Ended {
    record: Record,
    status: io::Result<ExitStatus>,
}

/// What the task did is on disk, and only now can it be said to have ended.
pub(super) struct Recorded {
    record: Record,
    status: io::Result<ExitStatus>,
    ran: bool,
}

/// What comes after a run.
pub(super) enum After {
    Next(Starting),
    Over(Ended),
}

/// Why there is no process to wait for.
pub(super) enum Unstarted {
    /// The task never ran, so there is nothing to record. Says why.
    Never(String),
    /// A repeated task goes on without the run.
    Missed(Box<After>),
}

impl Starting {
    pub(super) fn new(daemon: &Daemon, id: u64, submission: Submission) -> Starting {
        daemon.keep_script(id, &submission);
        let record = Record {
            id,
            tally: repeat::Tally::new(submission.spec.runs()),
            processes: Arc::new(Mutex::new(Tracker::new(&submission))),
            usage: Arc::new(Mutex::new(Usage::new())),
            began: Instant::now(),
            submission,
        };
        Starting {
            record,
            earlier: None,
        }
    }

    pub(super) fn spawn(mut self, daemon: &Daemon) -> Result<Running, Unstarted> {
        let id = self.record.id;
        let spec = &self.record.submission.spec;
        let run = self.earlier.as_ref().map_or(1, |earlier| earlier.run + 1);
        let out = open_log(&daemon.store.log_path(id), spec.repeat, run);
        let started = out.and_then(|out| start_into(&self.record.submission, out));
        let (child, tree) = match started {
            Ok((child, tree)) => (child, Arc::new(tree)),
            Err(e) => {
                // Without the reason, which may name the command. The task or
                // its log has it.
                daemon.warn(&format!("task {id} could not start"));
                let message = format!("could not start: {e:#}");
                daemon.add_to_log(id, &message);
                let Some(Earlier { status, .. }) = self.earlier else {
                    return Err(Unstarted::Never(message));
                };
                self.record.tally.add(run, false, None);
                let after = if run == self.record.submission.spec.runs() {
                    After::Over(Ended {
                        record: self.record,
                        status,
                    })
                } else {
                    After::Next(Starting {
                        record: self.record,
                        earlier: Some(Earlier { run, status }),
                    })
                };
                return Err(Unstarted::Missed(Box::new(after)));
            }
        };
        let handle = Handle {
            tree: tree.clone(),
            processes: self.record.processes.clone(),
            usage: self.record.usage.clone(),
        };
        let _ = daemon.apply(&mut daemon.core(), Input::Spawned(handle));
        Ok(Running {
            record: self.record,
            run,
            child,
            tree,
        })
    }
}

impl Running {
    /// Records the run while it goes on, and returns once its process has
    /// ended.
    pub(super) fn wait(self, daemon: &Daemon) -> After {
        let Running {
            mut record,
            run,
            mut child,
            tree,
        } = self;
        let times = record.submission.spec.runs();
        // On a thread of its own, so that the end of the task is seen at once.
        let watcher = {
            let (tree, processes) = (tree.clone(), record.processes.clone());
            std::thread::spawn(move || watch(&tree, &processes))
        };
        let (task_ended, ended) = std::sync::mpsc::channel();
        let sampler = {
            let (tree, usage) = (tree.clone(), record.usage.clone());
            let (began, since) = (record.began, Instant::now());
            std::thread::spawn(move || usage::measure(&tree, &usage, &ended, began, since))
        };
        let status = child.wait();
        // Between two runs the task has not ended, so a forced stop puts it back
        // in the queue.
        if run == times {
            let _ = daemon.apply(&mut daemon.core(), Input::LastRunEnded);
        }
        drop(task_ended);
        tree.wake();
        let _ = watcher.join();
        let _ = sampler.join();
        // Once more, for what the task leaves behind.
        look(&tree, &record.processes);
        let wanted = daemon.core().queue.standing() == Some(Standing::Wanted);
        // A run that rtq ended says nothing about the command.
        if record.submission.spec.repeat.is_some() && wanted {
            let passed = status.as_ref().is_ok_and(ExitStatus::success);
            let code = status.as_ref().ok().and_then(ExitStatus::code);
            record.tally.add(run, passed, code);
            if !passed {
                let how = code.map_or(String::new(), |code| format!(" (exit {code})"));
                daemon.add_to_log(record.id, &format!("run {run} of {times} failed{how}"));
            }
        }
        if wanted && run < times {
            After::Next(Starting {
                record,
                earlier: Some(Earlier { run, status }),
            })
        } else {
            After::Over(Ended { record, status })
        }
    }
}

impl Ended {
    /// Saved before the task stops being running, so the page never finds
    /// neither.
    pub(super) fn record(self, daemon: &Daemon) -> Recorded {
        let Ended { record, status } = self;
        let standing = daemon.core().queue.standing();
        // A task that was put back in the queue has not run, as far as it is
        // concerned.
        let ran = standing != Some(Standing::PutBack);
        if ran {
            let ended_by_rtq = matches!(standing, Some(Standing::Cancelled | Standing::Removed));
            daemon.keep_processes(record.id, &record.processes, ended_by_rtq);
            daemon.keep_usage(record.id, &record.usage);
            daemon.keep_found(record.id, &record.submission, &record.processes);
        }
        Recorded {
            record,
            status,
            ran,
        }
    }
}

impl Recorded {
    /// Ends the run, and the task if it still has it.
    pub(super) fn complete(self, daemon: &Daemon) {
        let Recorded {
            record,
            status,
            ran,
        } = self;
        let repeated = record.submission.spec.repeat.is_some();
        let tally = &record.tally;
        if ran && repeated {
            daemon.add_to_log(record.id, &tally.log_line());
        }
        let note = repeated.then(|| tally.summary());
        // Asked again: a cancel may have come while the record was written.
        let cancelled = daemon.core().queue.standing() == Some(Standing::Cancelled);
        match status {
            Ok(status) => {
                let outcome = if cancelled {
                    Outcome::Cancelled(status.code())
                } else if repeated {
                    match tally.all_passed() {
                        true => Outcome::Succeeded,
                        false => Outcome::Failed(Some(tally.code())),
                    }
                } else if status.success() {
                    Outcome::Succeeded
                } else {
                    Outcome::Failed(status.code())
                };
                daemon.complete(outcome, note);
            }
            Err(e) => daemon.complete(Outcome::Failed(None), Some(e.to_string())),
        }
    }
}
