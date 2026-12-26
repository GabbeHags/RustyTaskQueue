//! What a front end does with the queue: talk to the background process, or
//! read the files when it is not running.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::envfile;
use crate::ipc::{self, Request, Response};
use crate::lookup;
use crate::model::{HIDDEN, Resource, Spec, State, is_secret_name, now_ms};
use crate::project;
use crate::sched::{self, Snapshot};
use crate::store::{DaemonInfo, Store};

fn running_daemon(store: &Store) -> Option<DaemonInfo> {
    let bytes = std::fs::read(store.daemon_file()).ok()?;
    let info: DaemonInfo = serde_json::from_slice(&bytes).ok()?;
    ipc::call(&info, Request::Ping).ok()?;
    Some(info)
}

/// Whether the background process of this queue is up.
pub fn is_running(store: &Store) -> bool {
    running_daemon(store).is_some()
}

/// Returns the background process, starting it if needed.
pub fn ensure_daemon(store: &Store) -> Result<DaemonInfo> {
    if let Some(info) = running_daemon(store) {
        return Ok(info);
    }
    store.config()?;
    spawn_daemon(store, &[])?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(info) = running_daemon(store) {
            return Ok(info);
        }
    }
    bail!("the background process did not start; run `rtq daemon` to see why")
}

/// Starts a background process without waiting for it.
pub(crate) fn spawn_daemon(store: &Store, more: &[&str]) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["daemon", "--background"])
        .args(more)
        .env("RTQ_HOME", &store.home)
        // Not the caller's folder: Windows cannot delete a folder in use.
        .current_dir(&store.home);
    rtq_sys::spawn_detached(command).context("cannot start the background process")
}

/// The env file that is looked for from the task's folder upwards. Not `.env`,
/// which often holds settings and secrets meant for something else.
const ENV_FILE: &str = ".rtq.env";

pub struct SubmitOptions {
    pub command: Vec<String>,
    pub shell: Option<String>,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub needs: Vec<Resource>,
    pub estimate_secs: Option<u64>,
    pub key: Option<String>,
    /// A file of variables for the command, instead of the one that would be
    /// found.
    pub env_file: Option<PathBuf>,
    /// `NAME=VALUE` variables for the command, added to those it is submitted
    /// with. They win over those of an env file.
    pub env: Vec<String>,
    /// The same, for values that must not be shown.
    pub secret_env: Vec<String>,
    pub rtq_command: Option<String>,
    pub rtq_options: Option<Vec<(String, String)>>,
}

fn build_spec(store: &Store, options: SubmitOptions) -> Result<Spec> {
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
    let mut env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        // Windows keeps hidden per-drive variables whose names start with "=".
        .filter(|(k, _)| !k.starts_with('='))
        .collect();
    let mut set_env = BTreeMap::new();
    let setting = store.config()?.env_file;
    if let Some(file) = lookup::find(options.env_file.as_deref(), &cwd, ENV_FILE, &setting)? {
        let variables = envfile::parse(&file.text)
            .with_context(|| format!("bad env file {}", file.path.display()))?;
        for (name, value) in variables {
            add_variable(&mut env, &mut set_env, name, value, false);
        }
    }
    for (option, assignments) in [
        ("--env", &options.env),
        ("--secret-env", &options.secret_env),
    ] {
        for assignment in assignments {
            // The text is left out: it may be a secret typed without its name.
            let (name, value) = assignment
                .split_once('=')
                .filter(|(name, _)| !name.is_empty())
                .with_context(|| format!("{option} needs NAME=VALUE"))?;
            let secret = option == "--secret-env";
            add_variable(&mut env, &mut set_env, name, value, secret);
        }
    }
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
        set_env,
        env_names: Vec::new(),
        rtq_command: options.rtq_command,
        rtq_options: options.rtq_options,
    })
}

/// Gives the task a variable: `env` gets its value, and `set_env` what may be
/// shown of it.
fn add_variable(
    env: &mut BTreeMap<String, String>,
    set_env: &mut BTreeMap<String, String>,
    name: &str,
    value: &str,
    secret: bool,
) {
    set_variable(env, name, value);
    let hidden = secret || is_secret_name(name);
    set_variable(set_env, name, if hidden { HIDDEN } else { value });
}

/// Sets a variable, replacing one of the same name. Windows does not tell
/// upper and lower case apart in these names.
fn set_variable(env: &mut BTreeMap<String, String>, name: &str, value: &str) {
    if cfg!(windows) {
        env.retain(|old, _| !old.eq_ignore_ascii_case(name));
    }
    env.insert(name.to_string(), value.to_string());
}

pub fn submit(store: &Store, options: SubmitOptions) -> Result<u64> {
    let spec = build_spec(store, options)?;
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
        task.spec.forget_env();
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

/// What stopping now would do to the tasks, to ask before doing it. `None` when
/// nothing runs or waits.
pub fn stop_warning(running: usize, waiting: usize) -> Option<String> {
    warning(running, waiting, "will stay queued until rtq starts again")
}

/// The same, for stopping and starting again at once.
pub fn restart_warning(running: usize, waiting: usize) -> Option<String> {
    warning(
        running,
        waiting,
        "will stay queued and run after the restart",
    )
}

fn warning(running: usize, waiting: usize, then: &str) -> Option<String> {
    if running + waiting == 0 {
        return None;
    }
    let plural = |n| if n == 1 { "task is" } else { "tasks are" };
    let mut lines = Vec::new();
    if running > 0 {
        lines.push(format!(
            "{running} {} running and will be stopped.",
            plural(running)
        ));
    }
    if waiting > 0 {
        lines.push(format!("{waiting} {} waiting and {then}.", plural(waiting)));
    }
    Some(lines.join("\n"))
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

/// Opens an address in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    command.arg(url).spawn().map(drop)
}

pub fn web_url(store: &Store) -> Result<String> {
    let info = ensure_daemon(store)?;
    Ok(format!("http://127.0.0.1:{}/", info.web_port))
}

pub fn position(snapshot: &Snapshot, id: u64) -> Option<usize> {
    snapshot
        .waiting
        .iter()
        .position(|v| v.id == id)
        .map(|i| i + 1)
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, set_variable, stop_warning};

    #[test]
    fn a_given_variable_replaces_the_inherited_one() {
        let mut env = BTreeMap::from([("Path".to_string(), "old".to_string())]);
        set_variable(&mut env, "PATH", "new");
        assert_eq!(env["PATH"], "new");
        assert_eq!(env.len(), if cfg!(windows) { 1 } else { 2 });
    }

    #[test]
    fn stopping_is_only_questioned_when_there_are_tasks() {
        assert_eq!(stop_warning(0, 0), None);
        assert_eq!(
            stop_warning(1, 0).unwrap(),
            "1 task is running and will be stopped."
        );
        assert_eq!(
            stop_warning(0, 2).unwrap(),
            "2 tasks are waiting and will stay queued until rtq starts again."
        );
        assert_eq!(stop_warning(1, 1).unwrap().lines().count(), 2);
    }
}
