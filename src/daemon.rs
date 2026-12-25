//! The background process. It owns the queue and runs one task at a time.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::ipc::{self, Request, Response};
use crate::model::{Spec, State, Task, now_ms};
use crate::platform::{ExternalGuard, ExternalLock, Leader, ProcessTree};
use crate::sched::{self, Snapshot};
use crate::store::{DaemonInfo, History, Store, write_replace};
use crate::{tray, web};

struct Running {
    tree: Arc<ProcessTree>,
    cancelled: bool,
}

struct Core {
    tasks: BTreeMap<u64, Task>,
    history: History,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    external_lock_busy: bool,
    stopping: bool,
}

pub struct Daemon {
    pub store: Store,
    core: Mutex<Core>,
    changed: Condvar,
}

impl Daemon {
    fn core(&self) -> MutexGuard<'_, Core> {
        // A panic elsewhere must not take the whole queue down with it.
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, task: &Task) {
        if let Err(e) = self.store.save_task(task) {
            eprintln!("rtq: cannot save task {}: {e:#}", task.id);
        }
    }

    pub fn snapshot(&self, id: Option<u64>, finished: usize) -> Snapshot {
        let config = self.store.config().unwrap_or_default();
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
        );
        snapshot.daemon_running = true;
        snapshot.external_lock_busy = core.external_lock_busy && !snapshot.waiting.is_empty();
        if let Some(task) = id.and_then(|id| core.tasks.get(&id))
            && snapshot.find(task.id).is_none()
        {
            let view = sched::view(task, &core.history, log_of(task.id), now);
            snapshot.finished.push(view);
        }
        snapshot
    }

    fn submit(&self, spec: Spec) -> Result<u64> {
        let mut core = self.core();
        let task = Task::new(core.next_id, spec);
        self.store.save_task(&task)?;
        core.next_id += 1;
        let id = task.id;
        core.tasks.insert(id, task);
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
                self.changed.notify_all();
                Ok(format!("task {id} removed from the queue"))
            }
            State::Running => {
                if let Some(running) = core.running.get_mut(&id) {
                    running.cancelled = true;
                    running.tree.kill();
                }
                Ok(format!("task {id} is being stopped"))
            }
            state => Ok(format!("task {id} had already {}", state.label())),
        }
    }

    /// Stops the running task and ends this process. Queued tasks stay on disk
    /// and run the next time rtq starts.
    pub fn shutdown(&self) -> ! {
        {
            let mut core = self.core();
            core.stopping = true;
            let core = &mut *core;
            for (id, running) in &core.running {
                running.tree.kill();
                if let Some(task) = core.tasks.get_mut(id) {
                    finish(task, State::Interrupted, None);
                    task.note = Some("rtq was stopped while the task ran".into());
                    self.save(task);
                }
            }
            let _ = std::fs::remove_file(self.store.daemon_file());
        }
        std::process::exit(0);
    }

    fn schedule(&self) {
        loop {
            // Wait for work.
            let mut core = self.core();
            while core.stopping || !core.tasks.values().any(|t| t.state == State::Queued) {
                core = self.changed.wait(core).unwrap_or_else(|e| e.into_inner());
            }
            drop(core);

            let config = self.store.config().unwrap_or_default();
            // Take the external lock first and choose the task afterwards, so
            // a task that arrives while we wait can still go first.
            let lock = match config.external_lock.as_str() {
                "" => None,
                name => match self.wait_for_lock(name) {
                    Ok(None) => continue,
                    Ok(lock) => lock,
                    Err(e) => {
                        eprintln!("rtq: cannot use external_lock {name}: {e}");
                        std::thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                },
            };
            if let Some((id, spec)) = self.take_next() {
                self.run(id, spec);
            }
            drop(lock);
        }
    }

    /// Returns the taken lock, or `None` when it is no longer wanted: the queue
    /// emptied or the setting changed while waiting.
    fn wait_for_lock(&self, name: &str) -> std::io::Result<Option<ExternalGuard>> {
        let request = ExternalLock::open(name)?.request();
        loop {
            let answer = request.recv_timeout(Duration::from_millis(500));
            let mut core = self.core();
            match answer {
                Ok(guard) => {
                    core.external_lock_busy = false;
                    return guard.map(Some);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(std::io::Error::other("cannot wait for the lock"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let wanted = core.tasks.values().any(|t| t.state == State::Queued)
                && self
                    .store
                    .config()
                    .map_or(true, |config| config.external_lock == name);
            core.external_lock_busy = wanted;
            if !wanted {
                return Ok(None);
            }
        }
    }
    /// Picks the next queued task and marks it running.
    fn take_next(&self) -> Option<(u64, Spec)> {
        let config = self.store.config().unwrap_or_default();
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
        Some((id, task.spec.clone()))
    }

    fn run(&self, id: u64, spec: Spec) {
        let started = start(&spec, self.store.log_path(id).as_path());
        let (mut child, tree) = match started {
            Ok((child, tree)) => (child, Arc::new(tree)),
            Err(e) => {
                let message = format!("could not start: {e:#}");
                if let Ok(mut log) = File::create(self.store.log_path(id)) {
                    let _ = writeln!(log, "rtq: {message}");
                }
                self.complete(id, State::Failed, None, Some(message));
                return;
            }
        };
        {
            let mut core = self.core();
            // A cancel or shutdown may have arrived while the process started.
            let cancelled = core
                .tasks
                .get(&id)
                .is_some_and(|t| t.state != State::Running);
            if cancelled || core.stopping {
                tree.kill();
            }
            core.running.insert(
                id,
                Running {
                    tree: tree.clone(),
                    cancelled: false,
                },
            );
        }
        let status = child.wait();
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
                eprintln!("rtq: cannot write history: {e:#}");
            }
        }
        self.save(task);
    }
}

fn finish(task: &mut Task, state: State, code: Option<i32>) {
    task.state = state;
    task.exit_code = code;
    task.finished_ms = Some(now_ms());
    task.spec.env = None;
}

fn start(spec: &Spec, log: &std::path::Path) -> Result<(Leader, ProcessTree)> {
    let mut command = build_command(spec)?;
    command.current_dir(&spec.cwd);
    if let Some(env) = &spec.env {
        command.env_clear().envs(env);
    }
    let out = File::create(log).context("cannot create the log file")?;
    command
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    Ok(ProcessTree::spawn(command)?)
}

fn build_command(spec: &Spec) -> Result<Command> {
    let first = spec.command.first().context("the command is empty")?;
    if spec.shell {
        return Ok(shell_command(&spec.command_line()));
    }
    // Look the program up in the submitter's PATH. This also finds `npm.cmd`
    // and other scripts, which plain process creation on Windows does not.
    let path = spec.env.as_ref().and_then(|env| {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| v.clone())
    });
    let program = which::which_in(first, path, &spec.cwd)
        .with_context(|| format!("cannot find the program '{first}'"))?;
    let mut command = Command::new(program);
    command.args(&spec.command[1..]);
    Ok(command)
}

#[cfg(windows)]
fn shell_command(line: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new("cmd.exe");
    command.raw_arg(format!("/d /s /c \"{line}\""));
    command
}

#[cfg(not(windows))]
fn shell_command(line: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", line]);
    command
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
                Request::Ping => Response::Ok,
                Request::Submit(spec) => daemon
                    .submit(*spec)
                    .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Submitted),
                Request::Cancel(id) => daemon
                    .cancel(id)
                    .map_or_else(|e| Response::Error(format!("{e:#}")), Response::Cancelled),
                Request::Snapshot { id, finished } => {
                    Response::Snapshot(Box::new(daemon.snapshot(id, finished)))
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

/// Runs until stopped. Returns at once if another instance holds the lock.
pub fn run(store: Store) -> Result<()> {
    let lock = File::create(store.daemon_lock())?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let config = store.config()?;

    let mut tasks = BTreeMap::new();
    for mut task in store.load_tasks() {
        // Left over from a run that ended without cleaning up.
        if task.state == State::Running {
            finish(&mut task, State::Interrupted, None);
            task.note = Some("rtq ended while the task ran".into());
            store.save_task(&task)?;
        }
        tasks.insert(task.id, task);
    }
    let core = Core {
        history: store.history(),
        next_id: store.last_id() + 1,
        tasks,
        running: BTreeMap::new(),
        external_lock_busy: false,
        stopping: false,
    };
    let daemon = Arc::new(Daemon {
        store,
        core: Mutex::new(core),
        changed: Condvar::new(),
    });

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let web_port = web::start(daemon.clone(), config.web_port)?;
    let mut secret = [0u8; 24];
    getrandom::fill(&mut secret).context("cannot make a token")?;
    let info = DaemonInfo {
        pid: std::process::id(),
        port: listener.local_addr()?.port(),
        web_port,
        token: secret.iter().map(|b| format!("{b:02x}")).collect(),
    };
    write_replace(&daemon.store.daemon_file(), &serde_json::to_vec(&info)?)?;

    let server = daemon.clone();
    let token = info.token.clone();
    std::thread::spawn(move || serve(server, listener, token));
    let scheduler = daemon.clone();
    let handle = std::thread::spawn(move || scheduler.schedule());

    // The tray needs the main thread; it only returns where there is no tray.
    if std::env::var_os("RTQ_NO_TRAY").is_none() {
        tray::run(&daemon, web_port);
    }
    let _ = handle.join();
    Ok(())
}
