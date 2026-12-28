//! What the command line prints: where a task stands, its log, and the wait for
//! it to finish.

use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use anyhow::Result;
use rtq_core::client::{position, snapshot};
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
                0 if view.starts_in_at_least => "when the running task ends".into(),
                secs if view.starts_in_at_least => format!("in at least {}", format_secs(secs)),
                secs => format!("in ~{}", format_secs(secs)),
            };
            format!("queued{place}, starts {start}, expected to run {estimate}{priority}")
        }
        State::Running => {
            let late = if view.late {
                format!(", LATE by {}", format_secs(view.overdue_secs))
            } else {
                String::new()
            };
            format!(
                "running for {} of {estimate}{late}{priority}",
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
            let note = view
                .note
                .as_ref()
                .map_or(String::new(), |n| format!(": {n}"));
            format!("{}{code}{ran}{note}", state.label())
        }
    }
}

/// What `rtq status` adds about estimates. rtq's own is as it was when the task
/// was added. The given one is only repeated for a finished task, as the line
/// from `describe` has it until then.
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
    let own = own.history_secs.map_or("unknown".into(), |secs| {
        format!("{} (history)", format_secs(secs))
    });
    lines.push(format!("rtq's estimate: {own}"));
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
}

/// Waits for a task to finish and returns the exit code for this process.
/// Stopping the wait never stops the task. A reader that closes the output ends
/// the wait, with the same exit code as a timeout while the task is not finished.
pub fn wait(store: &Store, id: u64, options: WaitOptions) -> Result<i32> {
    let started = Instant::now();
    let mut offset = 0;
    let mut last_report: Option<(State, Option<usize>, bool)> = None;
    let mut unreachable = 0;
    let interactive = std::io::stderr().is_terminal();
    loop {
        let snapshot = snapshot(store, Some(id), 0)?;
        let Some(view) = snapshot.find(id) else {
            tell!("rtq: there is no task {id}");
            return Ok(exit::NO_SUCH_TASK);
        };
        if options.follow && view.state != State::Queued {
            copy_new(&view.log, &mut offset);
        }
        if view.state.is_finished() {
            tell!("rtq: task {id} {}", describe(view, None));
            if !options.follow && options.tail > 0 {
                let text = tail(&view.log, options.tail);
                if !text.is_empty() {
                    say!("{text}");
                }
            }
            tell!("rtq: full log: {}", view.log);
            return Ok(match view.state {
                State::Succeeded => 0,
                State::Failed => view.exit_code.filter(|c| *c != 0).unwrap_or(1),
                _ => exit::STOPPED,
            });
        }
        let timed_out = options
            .timeout_secs
            .is_some_and(|t| started.elapsed().as_secs() >= t);
        // Report changes only, so an agent's output stays short. A timeout says
        // where the task stands again, as the last report may be from long ago.
        let place = position(&snapshot, id);
        let report = (view.state, place, view.late);
        if timed_out
            || last_report != Some(report)
            || (interactive && started.elapsed().as_secs() % 30 == 0)
        {
            let waited = if timed_out && view.state == State::Queued {
                format!(", waiting for {}", format_secs(view.waited_secs))
            } else {
                String::new()
            };
            tell!("rtq: task {id} {}{waited}", describe(view, place));
            last_report = Some(report);
        }
        unreachable = if snapshot.daemon_running {
            0
        } else {
            unreachable + 1
        };
        if unreachable >= 5 {
            tell!("rtq: rtq is not running, so task {id} cannot progress; `rtq start` starts it");
            return Ok(exit::RTQ);
        }
        if timed_out {
            // With --follow the output is on the screen already.
            if view.state == State::Running && !options.follow {
                let text = latest(&view.log, options.tail);
                if !text.is_empty() {
                    say!("{text}");
                }
            }
            tell!("rtq: still not finished; continue with `rtq wait {id}`");
            return Ok(exit::WAIT_TIMEOUT);
        }
        if out::closed() {
            return Ok(exit::WAIT_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
