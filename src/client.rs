//! What the command line does: talk to the background process, or read the
//! files when it is not running.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::ipc::{self, Request, Response};
use crate::model::{Resource, Spec, State, format_secs, now_ms};
use crate::sched::{self, Snapshot, View};
use crate::store::{DaemonInfo, Store};
use crate::{platform, project};

/// Exit codes of rtq itself. A finished task's own exit code is passed through.
pub mod exit {
    pub const RTQ: i32 = 121;
    pub const WAIT_TIMEOUT: i32 = 124;
    pub const STOPPED: i32 = 125;
    pub const NO_SUCH_TASK: i32 = 127;
}

fn running_daemon(store: &Store) -> Option<DaemonInfo> {
    let bytes = std::fs::read(store.daemon_file()).ok()?;
    let info: DaemonInfo = serde_json::from_slice(&bytes).ok()?;
    ipc::call(&info, Request::Ping).ok()?;
    Some(info)
}

/// Returns the background process, starting it if needed.
pub fn ensure_daemon(store: &Store) -> Result<DaemonInfo> {
    if let Some(info) = running_daemon(store) {
        return Ok(info);
    }
    store.config()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("daemon")
        .env("RTQ_HOME", &store.home)
        // Not the caller's folder: Windows cannot delete a folder in use.
        .current_dir(&store.home);
    platform::spawn_detached(command).context("cannot start the background process")?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(info) = running_daemon(store) {
            return Ok(info);
        }
    }
    bail!("the background process did not start; run `rtq daemon` to see why")
}

pub struct SubmitOptions {
    pub command: Vec<String>,
    pub shell: Option<String>,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub needs: Vec<Resource>,
    pub estimate_secs: Option<u64>,
    pub key: Option<String>,
}

fn build_spec(options: SubmitOptions) -> Result<Spec> {
    let (command, shell) = match options.shell {
        Some(line) => (vec![line], true),
        None => (options.command, false),
    };
    if command.iter().all(|part| part.trim().is_empty()) {
        bail!("nothing to run: give a command after `--`, or use --shell");
    }
    let cwd = match options.cwd {
        Some(dir) => std::path::absolute(dir)?,
        None => std::env::current_dir()?,
    };
    if !cwd.is_dir() {
        bail!("{} is not a folder", cwd.display());
    }
    let project = project::detect(&cwd);
    let key = options
        .key
        .unwrap_or_else(|| project::history_key(&project, &cwd, &command.join(" ")));
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        // Windows keeps hidden per-drive variables whose names start with "=".
        .filter(|(k, _)| !k.starts_with('='))
        .collect();
    Ok(Spec {
        command,
        shell,
        cwd: cwd.display().to_string(),
        name: options.name,
        needs: options.needs,
        estimate_secs: options.estimate_secs,
        key,
        worktree: project.worktree.map(|p| p.display().to_string()),
        branch: project.branch,
        env: Some(env),
    })
}

pub fn submit(store: &Store, options: SubmitOptions) -> Result<u64> {
    let spec = build_spec(options)?;
    let info = ensure_daemon(store)?;
    match ipc::call(&info, Request::Submit(Box::new(spec)))? {
        Response::Submitted(id) => Ok(id),
        _ => bail!("unexpected answer from the background process"),
    }
}

/// The queue as it is now. Without a background process it comes from disk.
pub fn snapshot(store: &Store, id: Option<u64>, finished: usize) -> Result<Snapshot> {
    if let Some(info) = running_daemon(store) {
        return match ipc::call(&info, Request::Snapshot { id, finished })? {
            Response::Snapshot(snapshot) => Ok(*snapshot),
            _ => bail!("unexpected answer from the background process"),
        };
    }
    let mut tasks = store.load_tasks();
    // Without a background process nothing can still be running.
    for task in &mut tasks {
        if task.state == State::Running {
            task.state = State::Interrupted;
        }
    }
    let history = store.history();
    let log_of = |id| store.log_path(id).display().to_string();
    let now = now_ms();
    let mut snapshot = sched::snapshot(&tasks, &history, &store.config()?, log_of, now, finished);
    if let Some(task) = tasks.iter().find(|t| Some(t.id) == id)
        && snapshot.find(task.id).is_none()
    {
        let view = sched::view(task, &history, log_of(task.id), now);
        snapshot.finished.push(view);
    }
    Ok(snapshot)
}

pub fn cancel(store: &Store, id: u64) -> Result<String> {
    // Starting the background process just to cancel would start the queue.
    // Holding its lock keeps it from starting while the file changes.
    let lock = File::create(store.daemon_lock())?;
    if lock.try_lock().is_ok() {
        let mut task = store
            .load_task(id)
            .with_context(|| format!("there is no task {id}"))?;
        if task.state != State::Queued {
            return Ok(format!("task {id} is not waiting or running"));
        }
        task.state = State::Cancelled;
        task.finished_ms = Some(now_ms());
        task.spec.env = None;
        store.save_task(&task)?;
        return Ok(format!("task {id} removed from the queue"));
    }
    drop(lock);
    let info = ensure_daemon(store)?;
    match ipc::call(&info, Request::Cancel(id))? {
        Response::Cancelled(message) => Ok(message),
        _ => bail!("unexpected answer from the background process"),
    }
}

pub fn stop(store: &Store) -> Result<bool> {
    let Some(info) = running_daemon(store) else {
        return Ok(false);
    };
    ipc::call(&info, Request::Shutdown)?;
    // Return once it is gone, so the program file can be replaced right after.
    let lock = File::create(store.daemon_lock())?;
    let started = Instant::now();
    while lock.try_lock().is_err() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}

pub fn web_url(store: &Store) -> Result<String> {
    let info = ensure_daemon(store)?;
    Ok(format!("http://127.0.0.1:{}/", info.web_port))
}

/// One line that says where a task stands.
pub fn describe(view: &View, position: Option<usize>) -> String {
    let estimate = match view.expected_secs {
        Some(secs) => format!("{} ({:?})", format_secs(secs), view.source).to_lowercase(),
        None => "unknown time".into(),
    };
    match view.state {
        State::Queued => {
            let place = position.map_or(String::new(), |p| format!(" at position {p}"));
            let start = match view.starts_in_secs.unwrap_or(0) {
                0 if view.starts_in_at_least => "when the running task ends".into(),
                secs if view.starts_in_at_least => format!("in at least {}", format_secs(secs)),
                secs => format!("in ~{}", format_secs(secs)),
            };
            format!("queued{place}, starts {start}, expected to run {estimate}")
        }
        State::Running => {
            let late = if view.late {
                format!(", LATE by {}", format_secs(view.overdue_secs))
            } else {
                String::new()
            };
            format!(
                "running for {} of {estimate}{late}",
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

pub fn position(snapshot: &Snapshot, id: u64) -> Option<usize> {
    snapshot
        .waiting
        .iter()
        .position(|v| v.id == id)
        .map(|i| i + 1)
}

/// Copies what was added to the log since `offset`.
fn copy_new(path: &str, offset: &mut u64) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    if file.seek(SeekFrom::Start(*offset)).is_ok() {
        let mut out = std::io::stdout().lock();
        if let Ok(copied) = std::io::copy(&mut file, &mut out) {
            *offset += copied;
        }
        let _ = out.flush();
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

pub struct WaitOptions {
    pub timeout_secs: Option<u64>,
    pub follow: bool,
    pub tail: usize,
}

/// Waits for a task to finish and returns the exit code for this process.
/// Stopping the wait never stops the task.
pub fn wait(store: &Store, id: u64, options: WaitOptions) -> Result<i32> {
    let started = Instant::now();
    let mut offset = 0;
    let mut last_report: Option<(State, Option<usize>, bool)> = None;
    let mut unreachable = 0;
    let interactive = std::io::stderr().is_terminal();
    loop {
        let snapshot = snapshot(store, Some(id), 0)?;
        let Some(view) = snapshot.find(id) else {
            eprintln!("rtq: there is no task {id}");
            return Ok(exit::NO_SUCH_TASK);
        };
        if options.follow && view.state != State::Queued {
            copy_new(&view.log, &mut offset);
        }
        if view.state.is_finished() {
            eprintln!("rtq: task {id} {}", describe(view, None));
            if !options.follow && options.tail > 0 {
                let text = tail(&view.log, options.tail);
                if !text.is_empty() {
                    println!("{text}");
                }
            }
            eprintln!("rtq: full log: {}", view.log);
            return Ok(match view.state {
                State::Succeeded => 0,
                State::Failed => view.exit_code.filter(|c| *c != 0).unwrap_or(1),
                _ => exit::STOPPED,
            });
        }
        // Report changes only, so an agent's output stays short.
        let place = position(&snapshot, id);
        let report = (view.state, place, view.late);
        if last_report != Some(report) || (interactive && started.elapsed().as_secs() % 30 == 0) {
            eprintln!("rtq: task {id} {}", describe(view, place));
            last_report = Some(report);
        }
        unreachable = if snapshot.daemon_running {
            0
        } else {
            unreachable + 1
        };
        if unreachable >= 5 {
            eprintln!(
                "rtq: rtq is not running, so task {id} cannot progress; `rtq start` starts it"
            );
            return Ok(exit::RTQ);
        }
        if options
            .timeout_secs
            .is_some_and(|t| started.elapsed().as_secs() >= t)
        {
            eprintln!("rtq: still not finished; continue with `rtq wait {id}`");
            return Ok(exit::WAIT_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
