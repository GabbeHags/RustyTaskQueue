//! What the command line prints: where a task stands, its log, and the wait for
//! it to finish.

use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use anyhow::Result;
use rtq_core::client::{position, snapshot, updating};
use rtq_core::model::{Priority, State, format_secs};
use rtq_core::sched::{Source, View};
use rtq_core::store::Store;

use crate::out::{self, say, tell};

/// Exit codes of rtq itself. A finished task's own exit code is passed through.
pub mod exit {
    pub const RTQ: i32 = 121;
    pub const WAIT_TIMEOUT: i32 = 124;
    pub const STOPPED: i32 = 125;
    pub const NO_SUCH_TASK: i32 = 127;
}

/// One line that says where a task stands.
pub fn describe(view: &View, position: Option<usize>) -> String {
    let estimate = match view.expected_secs {
        Some(secs) => format!("{} ({:?})", format_secs(secs), view.source).to_lowercase(),
        None => "unknown time".into(),
    };
    // Said while it is not over, as it explains the place in the queue.
    let priority = match view.priority {
        Priority::Low => ", low priority",
        Priority::Normal => "",
    };
    match view.state {
        State::Queued => {
            let place = position.map_or(String::new(), |p| format!(" at position {p}"));
            let start = match view.starts_in_secs.unwrap_or(0) {
                // What it waits for may not be the running task, or have started.
                0 if view.starts_in_at_least => match view.after.filter(|_| view.after_pending) {
                    Some(id) => format!("when task {id} has ended"),
                    None => "when the running task ends".into(),
                },
                secs if view.starts_in_at_least => format!("in at least {}", format_secs(secs)),
                secs => format!("in ~{}", format_secs(secs)),
            };
            let after = view
                .after
                .map_or(String::new(), |id| format!(", after task {id}"));
            format!("queued{place}{after}, starts {start}, expected to run {estimate}{priority}")
        }
        State::Running => {
            let late = if view.late {
                format!(", LATE by {}", format_secs(view.overdue_secs))
            } else {
                String::new()
            };
            let waited_for = waited_for(view);
            format!(
                "running for {} of {estimate}{late}{waited_for}{priority}",
                format_secs(view.run_secs.unwrap_or(0))
            )
        }
        state => {
            let code = view
                .exit_code
                .map_or(String::new(), |c| format!(" (exit {c})"));
            let ran = view
                .run_secs
                .map_or(String::new(), |s| format!(" after {}", format_secs(s)));
            // The note of a task that never ran names it already.
            let waited_for = match &view.note {
                Some(note) if note.starts_with("not run:") => String::new(),
                _ => waited_for(view),
            };
            let note = view
                .note
                .as_ref()
                .map_or(String::new(), |n| format!(": {n}"));
            format!("{}{code}{ran}{waited_for}{note}", state.label())
        }
    }
}

/// Ties a task that has started to the one it came after.
fn waited_for(view: &View) -> String {
    view.after
        .map_or(String::new(), |id| format!(", waited for task {id}"))
}

/// What `rtq status` adds about estimates. rtq's own is as it was when the task
/// was added. Those given by the submitter are only repeated for a finished
/// task, as the line from `describe` has them until then.
pub fn estimate_lines(view: &View) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(own) = view.own_estimates else {
        return lines;
    };
    if view.state.is_finished()
        && view.source == Source::Guess
        && let Some(secs) = view.expected_secs
    {
        lines.push(format!("--estimate:     {}", format_secs(secs)));
    }
    if view.state.is_finished()
        && let Some(secs) = own.estimator_secs
    {
        lines.push(format!("--estimator-shell: {}", format_secs(secs)));
    }
    let own = own.history_secs.map_or("unknown".into(), |secs| {
        format!("{} (history)", format_secs(secs))
    });
    lines.push(format!("rtq's estimate: {own}"));
    let view_own = view.own_estimates.unwrap_or_default();
    if let Some(secs) = view_own.scripts_secs {
        lines.push(format!("sum of scripts: {}", format_secs(secs)));
    } else if let Some(secs) = view_own.scripts_at_least_secs {
        lines.push(format!("sum of scripts: at least {}", format_secs(secs)));
    }
    lines
}

/// One task in `rtq list`. It ends like a shell prompt, since ids are shared by
/// everyone using the queue and the folder tells whose task it is.
pub fn list_line(view: &View, position: Option<usize>) -> String {
    let branch = view
        .branch
        .as_ref()
        .map_or(String::new(), |b| format!(" ({b})"));
    format!(
        "#{:<4} {}  [{}]  {}{branch}",
        view.id,
        describe(view, position),
        view.title,
        view.cwd
    )
}

/// Copies what was added to the log since `offset`.
fn copy_new(path: &str, offset: &mut u64) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    if file.seek(SeekFrom::Start(*offset)).is_ok()
        && let Ok(copied) = out::copy(&mut file)
    {
        *offset += copied;
    }
}

/// The last `lines` lines of a log, reading at most its last 256 KiB.
pub fn tail(path: &str, lines: usize) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map_or(0, |m| m.len());
    let _ = file.seek(SeekFrom::Start(length.saturating_sub(256 * 1024)));
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// At most two of the last lines that say something: a build often ends on blank ones.
fn latest(path: &str, lines: usize) -> String {
    let text = tail(path, usize::MAX);
    let mut latest: Vec<&str> = text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(lines.min(2))
        .collect();
    latest.reverse();
    latest.join("\n")
}

pub struct WaitOptions {
    pub timeout_secs: Option<u64>,
    pub follow: bool,
    pub tail: usize,
    /// Return when one of the tasks has finished, not when all of them have.
    pub any: bool,
}

/// What the wait knows about one of its tasks.
struct Waited {
    id: u64,
    /// How much of the log `--follow` has printed.
    offset: u64,
    last_report: Option<(State, Option<usize>, bool)>,
    /// How it ended, once it has.
    ended: Option<Ended>,
}

struct Ended {
    /// What this process would exit with for it.
    code: i32,
    /// The line that says so, printed again at the very end.
    verdict: String,
}

/// Says how a task ended, with its output.
fn finished(view: &View, options: &WaitOptions) -> Ended {
    let verdict = format!("rtq: task {} {}", view.id, describe(view, None));
    tell!("{verdict}");
    if !options.follow && options.tail > 0 {
        let text = tail(&view.log, options.tail);
        if !text.is_empty() {
            say!("{text}");
        }
    }
    tell!("rtq: full log: {}", view.log);
    let code = match view.state {
        State::Succeeded => 0,
        State::Failed => view.exit_code.filter(|c| *c != 0).unwrap_or(1),
        _ => exit::STOPPED,
    };
    Ended { code, verdict }
}

/// Waits for tasks to finish and returns the exit code for this process.
/// Stopping the wait never stops a task. A reader that closes the output ends
/// the wait, with the same exit code as a timeout while it is not over.
pub fn wait(store: &Store, ids: &[u64], options: WaitOptions) -> Result<i32> {
    let started = Instant::now();
    let mut tasks: Vec<Waited> = Vec::new();
    for &id in ids {
        // Checked before waiting, so a mistyped number is not found only after
        // the tasks ahead of it.
        if store.load_task(id).is_none() {
            tell!("rtq: {}", store.no_task(id));
            return Ok(exit::NO_SUCH_TASK);
        }
        if tasks.iter().all(|t| t.id != id) {
            tasks.push(Waited {
                id,
                offset: 0,
                last_report: None,
                ended: None,
            });
        }
    }
    let numbers: Vec<String> = tasks.iter().map(|t| t.id.to_string()).collect();
    let any = if options.any { " --any" } else { "" };
    let again = format!("rtq wait {}{any}", numbers.join(" "));
    let mut unreachable = 0;
    let interactive = std::io::stderr().is_terminal();
    loop {
        let timed_out = options
            .timeout_secs
            .is_some_and(|t| started.elapsed().as_secs() >= t);
        // One request for all of them: each takes new connections, and a wait on
        // many tasks must not use up the ports of the machine.
        let pending: Vec<u64> = (tasks.iter())
            .filter(|t| t.ended.is_none())
            .map(|t| t.id)
            .collect();
        let snapshot = snapshot(store, &pending, 0)?;
        for task in tasks.iter_mut().filter(|t| t.ended.is_none()) {
            let id = task.id;
            let Some(view) = snapshot.find(id) else {
                tell!("rtq: {}", store.no_task(id));
                return Ok(exit::NO_SUCH_TASK);
            };
            if options.follow && view.state != State::Queued {
                copy_new(&view.log, &mut task.offset);
            }
            if view.state.is_finished() {
                let ended = finished(view, &options);
                if options.any {
                    tell!("{}", ended.verdict);
                    return Ok(ended.code);
                }
                task.ended = Some(ended);
                continue;
            }
            // Report changes only, so an agent's output stays short. A timeout says
            // where the task stands again, as the last report may be from long ago.
            let place = position(&snapshot, id);
            let report = (view.state, place, view.late);
            if timed_out
                || task.last_report != Some(report)
                || (interactive && started.elapsed().as_secs() % 30 == 0)
            {
                let waited = if timed_out && view.state == State::Queued {
                    format!(", waiting for {}", format_secs(view.waited_secs))
                } else {
                    String::new()
                };
                tell!("rtq: task {id} {}{waited}", describe(view, place));
                task.last_report = Some(report);
            }
            // With --follow the output is on the screen already.
            if timed_out && view.state == State::Running && !options.follow {
                let text = latest(&view.log, options.tail);
                if !text.is_empty() {
                    say!("{text}");
                }
            }
        }
        let Some(pending) = tasks.iter().find(|t| t.ended.is_none()) else {
            // Last, so that a reader of only the end still learns how it went.
            let ended = || tasks.iter().filter_map(|t| t.ended.as_ref());
            for task in ended() {
                tell!("{}", task.verdict);
            }
            let failed = ended().map(|t| t.code).find(|code| *code != 0);
            return Ok(failed.unwrap_or(0));
        };
        unreachable = if snapshot.daemon_running {
            0
        } else {
            unreachable + 1
        };
        // At once: this process runs the program file that is being replaced.
        if !snapshot.daemon_running && updating(store) {
            tell!(
                "rtq: rtq is being updated, and task {} runs after the update; continue then \
                 with `{again}`",
                pending.id
            );
            return Ok(exit::WAIT_TIMEOUT);
        }
        if unreachable >= 5 {
            tell!(
                "rtq: rtq is not running, so task {} cannot progress; `rtq start` starts it",
                pending.id
            );
            return Ok(exit::RTQ);
        }
        if timed_out {
            tell!("rtq: still not finished; continue with `{again}`");
            return Ok(exit::WAIT_TIMEOUT);
        }
        if out::closed() {
            return Ok(exit::WAIT_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
