//! What a front end does with the queue: talk to the background process, or,
//! when it is not running, give the same inputs to the queue of the files.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::daemon;
use crate::deny::{self, Refusal};
use crate::envfile::{self, Change};
use crate::estimator;
use crate::events::Kind;
use crate::formats;
use crate::ipc::{self, Request, Response};
use crate::journal::{Journal, Level};
use crate::lookup::{self, FileCopy};
use crate::model::{
    Asked, HIDDEN, Priority, Resource, Spec, Stopping, Submission, Task, is_secret_name, now_ms,
};
use crate::platform::{PATH_LIST_SEPARATOR, same_name, url_opener};
use crate::project;
use crate::queue::{Effect, Input, Queue, Refused};
use crate::sched::{self, Snapshot};
use crate::script;
use crate::search::{self, Query};
use crate::store::{CONFIG_VERSION, Config, DaemonInfo, Store};
use crate::update;

fn running_daemon(store: &Store) -> Option<DaemonInfo> {
    let path = store.daemon_file();
    let bytes = std::fs::read(&path).ok()?;
    let info: DaemonInfo = formats::decode(&formats::DAEMON, &path, &bytes).ok()?;
    ipc::call(&info, Request::Ping).ok()?;
    Some(info)
}

/// Whether the background process of this queue is up.
pub fn is_running(store: &Store) -> bool {
    running_daemon(store).is_some()
}

/// The settings that the running rtq needs a restart to apply. None when it is
/// not running, as the next start reads them all.
pub fn restart_pending(store: &Store) -> Result<Vec<&'static str>> {
    match running_daemon(store) {
        Some(info) => Ok(store.config()?.restart_pending(&info.in_use)),
        None => Ok(Vec::new()),
    }
}

/// Refuses a change of the settings that the running rtq could not read.
pub fn check_config_writable(store: &Store) -> Result<()> {
    if running_daemon(store).is_some_and(|info| info.config_version < CONFIG_VERSION) {
        bail!(
            "not changed: restart rtq first, with `rtq stop` and then `rtq start`. The running \
             rtq is an older program that only reads an older config version, and this would \
             write the file in version {CONFIG_VERSION}, which it cannot read. Restarting \
             starts the new program, which migrates the file."
        );
    }
    Ok(())
}

/// Saves one setting, unless the running rtq could not read the result.
pub fn set_config(store: &Store, key: &str, value: &str) -> Result<()> {
    check_config_writable(store)?;
    store.set_config(key, value)
}

/// Returns the background process, starting it if needed.
pub fn ensure_daemon(store: &Store) -> Result<DaemonInfo> {
    ensure_daemon_of(store, &std::env::current_exe()?)
}

/// The same, with the program to start. An update starts the one it has put in
/// place, which on Linux is not what `current_exe` says any more.
pub(crate) fn ensure_daemon_of(store: &Store, program: &Path) -> Result<DaemonInfo> {
    if let Some(info) = running_daemon(store) {
        return Ok(info);
    }
    if update::recent(store, now_ms()) {
        bail!(update::NOT_STARTED);
    }
    store.config()?;
    spawn_daemon_of(program, store, &[])?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while deadline.checked_duration_since(Instant::now()).is_some() {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(info) = running_daemon(store) {
            return Ok(info);
        }
    }
    bail!("the background process did not start; run `rtq daemon` to see why")
}

/// How long a new program has to answer on its first start.
pub(crate) const FIRST_ANSWER: Duration = Duration::from_secs(15);

/// Starts the background process of a program that is new. It runs no task and
/// changes no file of the queue until the record of the update is removed. An
/// error says what is wrong with it, and leaves none of it running.
pub(crate) fn start_unconfirmed(
    store: &Store,
    program: &Path,
    version: &str,
    more: &[(&str, &str)],
    limit: Duration,
) -> Result<Child> {
    let mut command = daemon_command(program, store, &["--unconfirmed"]);
    command.envs(more.iter().copied());
    let mut child = rtq_sys::spawn_detached(command).context("it cannot be run")?;
    let deadline = Instant::now() + limit;
    let why = loop {
        if let Some(status) = child.try_wait()? {
            let said = last_error(store).map_or_else(String::new, |e| format!(": {e}"));
            break format!("it ended while starting ({status}){said}");
        }
        match answered(running_daemon(store), child.id(), version) {
            Some(Ok(())) => return Ok(child),
            Some(Err(why)) => break why,
            None => {}
        }
        if deadline.checked_duration_since(Instant::now()).is_none() {
            break format!("it did not answer within {} seconds", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    end_process(&mut child);
    bail!(why)
}

/// What the process `pid` says it is, if the rtq that answers is that one and
/// not another: whether that is `version`.
fn answered(
    info: Option<DaemonInfo>,
    pid: u32,
    version: &str,
) -> Option<std::result::Result<(), String>> {
    let info = info.filter(|info| info.pid == pid)?;
    Some(match info.version == version {
        true => Ok(()),
        false => Err(format!(
            "it answers as version '{}', not '{version}'",
            info.version
        )),
    })
}

/// Ends a process that was only started to see that it can be.
pub(crate) fn end_unless(child: &mut Child, keep: bool) {
    if !keep {
        end_process(child);
    }
}

fn end_process(child: &mut Child) {
    // It may have ended by itself.
    let _ = child.kill();
    let _ = child.wait();
}

/// The last error in rtq's own log, where a start in the background says why it
/// failed.
fn last_error(store: &Store) -> Option<String> {
    let chunk = Journal::new(store.log_dir()).read(None, 64 * 1024).ok()?;
    // The level follows the date and time, which are always as long, so a
    // message cannot pass for one.
    let mut errors = chunk
        .text
        .lines()
        .filter_map(|line| line.get(19..)?.strip_prefix(" error "))
        // How an earlier update went is not why this start failed.
        .filter(|message| !message.starts_with(crate::upgrade::LOGGED));
    errors.next_back().map(str::to_string)
}

/// How long to wait for the lock of an rtq that does not answer.
const REACH_WAIT: Duration = Duration::from_secs(30);

enum Reached {
    Running(DaemonInfo),
    /// Nothing runs the queue, and nothing starts to while this lock is held:
    /// the files can be changed.
    Stopped(File),
}

/// The background process, or the lock it would hold. Another command may hold
/// that for a moment, and one that is starting or ending does not answer yet.
fn reach(store: &Store) -> Result<Reached> {
    let deadline = Instant::now() + REACH_WAIT;
    let lock = File::create(store.daemon_lock())?;
    loop {
        if lock.try_lock().is_ok() {
            return Ok(Reached::Stopped(lock));
        }
        if let Some(info) = running_daemon(store) {
            return Ok(Reached::Running(info));
        }
        if deadline.checked_duration_since(Instant::now()).is_none() {
            bail!("rtq holds its lock but does not answer");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether an update is going on: tasks are kept, and rtq is not started.
pub fn updating(store: &Store) -> bool {
    update::recorded(store)
        && (update::recent(store, now_ms())
            // A stop that waits for a long task has not run out.
            || running_daemon(store).is_some_and(|info| {
                ask_snapshot(&info, None, Vec::new(), 0).is_ok_and(|q| q.stopping.is_some())
            }))
}

/// Records that rtq is being updated, before it is asked to stop. From here on
/// nothing starts it until `end_update`, or until the record runs out.
pub fn begin_update(store: &Store) -> Result<()> {
    update::record(store, now_ms())
}

/// Says that the update is over, or given up. It starts nothing by itself.
pub fn end_update(store: &Store) -> Result<()> {
    // With the lock when nothing runs, so that no task is being added beside an
    // rtq that is about to start.
    let _reached = reach(store)?;
    update::remove(store)
}

/// To be held by a command for as long as it runs, as it runs the program file
/// that an update replaces.
pub fn in_use(store: &Store) -> Result<File> {
    update::in_use(store)
}

/// How long an update waits for the other commands to end.
const OTHERS_WAIT: Duration = Duration::from_secs(10);

/// Waits until no other command holds `in_use`, so that the program file can be
/// replaced. `false` if one still does.
pub fn wait_for_others(store: &Store) -> Result<bool> {
    update::wait_unused(store, OTHERS_WAIT)
}

/// Starts a background process without waiting for it.
pub(crate) fn spawn_daemon(store: &Store, more: &[&str]) -> Result<()> {
    spawn_daemon_of(&std::env::current_exe()?, store, more)
}

fn spawn_daemon_of(program: &Path, store: &Store, more: &[&str]) -> Result<()> {
    let command = daemon_command(program, store, more);
    rtq_sys::spawn_detached(command).context("cannot start the background process")?;
    Ok(())
}

fn daemon_command(program: &Path, store: &Store, more: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(["daemon", "--background"])
        .args(more)
        .env("RTQ_HOME", &store.home)
        // Not the caller's folder: Windows cannot delete a folder in use.
        .current_dir(&store.home);
    command
}

/// The env file that is looked for from the task's folder upwards. Not `.env`,
/// which often holds settings and secrets meant for something else.
const ENV_FILE: &str = ".rtq.env";
/// The refusal file that is looked for from the task's folder upwards.
const DENY_FILE: &str = ".rtq-deny";

pub struct SubmitOptions {
    pub command: Vec<String>,
    pub shell: Option<String>,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub needs: Vec<Resource>,
    pub estimate_secs: Option<u64>,
    /// A command line to ask how long the task will take, instead of
    /// `estimate_secs`.
    pub estimator_shell: Option<String>,
    /// Normal for a new task when not given.
    pub priority: Option<Priority>,
    pub key: Option<String>,
    /// The task that must succeed before this one starts.
    pub after: Option<u64>,
    /// How many times to run the command.
    pub repeat: Option<u32>,
    /// A file of variables for the command, instead of the one that would be
    /// found.
    pub env_file: Option<PathBuf>,
    /// `NAME=VALUE` variables for the command, added to those it is submitted
    /// with. They win over those of an env file.
    pub env: Vec<String>,
    /// The same, for values that must not be shown.
    pub secret_env: Vec<String>,
    /// The refusal file to use instead of the one that would be found.
    pub deny_file: Option<PathBuf>,
    /// Add the task even when a pattern in the refusal file matches it.
    pub force: bool,
    pub rtq_command: Option<String>,
    pub rtq_options: Option<Vec<(String, String)>>,
}

/// The variables of a task, as `Spec` keeps them.
#[derive(Debug, Default)]
struct Env {
    /// All of them, with their real values.
    all: BTreeMap<String, String>,
    /// Those given with `--env`, `--secret-env` or an env file, as they may be
    /// shown.
    set: BTreeMap<String, String>,
    /// Folders added in front of inherited variables.
    prepended: Vec<(String, String)>,
    /// The env file as it may be shown, if one was read.
    file: Option<FileCopy>,
}

fn current_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        // Windows keeps hidden per-drive variables whose names start with "=".
        .filter(|(k, _)| !k.starts_with('='))
        .collect()
}

/// Applies the lines of an env file, if one was chosen, and keeps a copy of it
/// in place of any earlier one. Returns the names it gives a value to.
fn add_file(env: &mut Env, file: Option<lookup::Found>) -> Result<Vec<String>> {
    let Some(file) = file else {
        return Ok(Vec::new());
    };
    let lines = envfile::parse(&file.text)
        .with_context(|| format!("bad env file {}", file.path.display()))?;
    let mut given = Vec::new();
    // Written again from what was read: comments can hold secrets.
    let mut copy = String::new();
    for (name, change) in lines {
        match change {
            Change::Set(value) => {
                add_variable(env, name, value, false);
                given.push(name.to_string());
                let value = if is_secret_name(name) { HIDDEN } else { value };
                copy += &format!("{name}={value}\n");
            }
            Change::Prepend(folder) => {
                copy += &format!("prepend {name}={folder}\n");
                // From the file's folder, so that it means the same wherever
                // the task runs.
                let base = file.path.parent().unwrap_or(Path::new(""));
                let folder = std::path::absolute(base.join(folder))?
                    .into_os_string()
                    .into_string()
                    .ok()
                    .with_context(|| format!("{} is not UTF-8", base.display()))?;
                prepend(env, name, &folder);
            }
        }
    }
    env.file = Some(FileCopy {
        path: file.path.display().to_string(),
        text: copy,
    });
    Ok(given)
}

/// Puts a folder in front of a variable that lists folders.
fn prepend(env: &mut Env, name: &str, folder: &str) {
    // The name as it is already written: Windows calls it `Path`.
    let name = find_name(&env.all, name).unwrap_or(name).to_string();
    let value = in_front(folder, env.all.get(&name));
    env.all.insert(name.clone(), value);
    match find_name(&env.set, &name).map(str::to_string) {
        // A hidden value stays hidden, whatever is put in front of it.
        Some(set) if env.set[&set] == HIDDEN => {}
        // The whole value was given, so all of it can be shown.
        Some(set) => {
            let value = in_front(folder, env.set.get(&set));
            env.set.insert(set, value);
        }
        None => env.prepended.push((name, folder.to_string())),
    }
}

fn in_front(folder: &str, list: Option<&String>) -> String {
    let separator = PATH_LIST_SEPARATOR;
    match list {
        Some(list) if !list.is_empty() => format!("{folder}{separator}{list}"),
        _ => folder.to_string(),
    }
}

/// The options for running a task again: those given now, and the old task's
/// for the rest. Every field is named, so that a new option cannot be added
/// without saying here what happens to it.
fn inherit(given: SubmitOptions, old: &Spec) -> SubmitOptions {
    // The program and the shell line are two ways to say what runs, so giving
    // either one replaces both.
    let new_command = given.shell.is_some() || !given.command.is_empty();
    let (command, shell) = if new_command {
        (given.command, given.shell)
    } else if old.shell {
        (Vec::new(), Some(old.command_line()))
    } else {
        (old.command.clone(), None)
    };
    // A key that rtq made itself must follow a new command or folder. Only one
    // that was chosen is kept.
    let old_cwd = PathBuf::from(&old.cwd);
    let made = project::history_key(&project::detect(&old_cwd), &old_cwd, &old.command_line());
    // Two ways to say how long it takes, so giving either one replaces both.
    let (estimate_secs, estimator_shell) =
        if given.estimate_secs.is_some() || given.estimator_shell.is_some() {
            (given.estimate_secs, given.estimator_shell)
        } else {
            (old.estimate_secs, old.estimator_shell.clone())
        };
    SubmitOptions {
        command,
        shell,
        cwd: given.cwd.or(Some(old_cwd)),
        name: given.name.or_else(|| old.name.clone()),
        needs: if given.needs.is_empty() {
            old.needs.clone()
        } else {
            given.needs
        },
        estimate_secs,
        estimator_shell,
        priority: given.priority.or(Some(old.priority)),
        after: given.after.or(old.after),
        repeat: given.repeat.or(old.repeat),
        key: given
            .key
            .or_else(|| Some(old.key.clone()).filter(|k| *k != made)),
        // Not the old task's file: its variables are in the environment already,
        // and reading it again would undo the old `--env`.
        env_file: given.env_file,
        env: given.env,
        secret_env: given.secret_env,
        // Said for one addition, not for the task: what is added again is
        // checked again.
        deny_file: given.deny_file,
        force: given.force,
        rtq_command: given.rtq_command,
        rtq_options: given.rtq_options,
    }
}

/// The environment to run a task again in, before the variables given with
/// `--env` and `--secret-env` now.
fn old_env(old: &Task, kept: Option<FileCopy>, given: &SubmitOptions) -> Result<Env> {
    // Only a file that is named now: one that would be found was either read for
    // the old task, or came after it.
    let file = match &given.env_file {
        Some(path) => lookup::find(Some(path), Path::new(""), ENV_FILE, "")?,
        None => None,
    };
    if let Some(all) = old.env() {
        let mut env = Env {
            all: all.clone(),
            set: old.spec.set_env.clone(),
            prepended: old.spec.prepended.clone(),
            file: kept,
        };
        add_file(&mut env, file)?;
        return Ok(env);
    }
    // The task has finished, so only what was given and may be shown is left.
    let old = &old.spec;
    let mut set_env = old.set_env.clone();
    set_env.retain(|_, value| value != HIDDEN);
    let mut env = Env {
        all: current_env(),
        set: set_env,
        prepended: Vec::new(),
        file: kept,
    };
    for (name, value) in &env.set {
        set_variable(&mut env.all, name, value);
    }
    // In front of what is inherited now: the old value was not kept.
    for (name, folder) in &old.prepended {
        prepend(&mut env, name, folder);
    }
    let in_file = add_file(&mut env, file)?;
    let given_again = |name: &str| {
        in_file.iter().any(|new| same_name(new, name))
            || given.env.iter().chain(&given.secret_env).any(|assignment| {
                assignment
                    .split_once('=')
                    .is_some_and(|(new, _)| same_name(new, name))
            })
    };
    let missing: Vec<&str> = old
        .set_env
        .iter()
        .filter(|(name, value)| *value == HIDDEN && !given_again(name))
        .map(|(name, _)| name.as_str())
        .collect();
    if !missing.is_empty() {
        bail!(
            "hidden values are not saved after a task ends; give these again with \
             --secret-env NAME=VALUE or --env-file: {}",
            missing.join(", ")
        );
    }
    Ok(env)
}

/// The names of the hidden values that are not the same in `new` as in `old`,
/// which only tells something while `old` still has its values.
fn changed_secrets(old: &impl Asked, new: &Submission) -> Option<Vec<String>> {
    let (before, after) = (old.env()?, new.env.as_ref()?);
    let (old, new) = (old.spec(), &new.spec);
    let value = |env: &BTreeMap<String, String>, name: &str| {
        find_name(env, name).map(|name| env[name].clone())
    };
    let changed = new.set_env.iter().filter(|(name, shown)| {
        *shown == HIDDEN
            && find_name(&old.set_env, name).is_some_and(|old_name| old.set_env[old_name] == HIDDEN)
            && value(before, name) != value(after, name)
    });
    Some(changed.map(|(name, _)| name.clone()).collect())
}

/// `environment` gives the task's variables, before `--env` and `--secret-env`,
/// for the folder it will run in. `deny_setting` is the setting `deny_file`.
fn build_spec(
    options: SubmitOptions,
    deny_setting: &str,
    environment: impl FnOnce(&Path) -> Result<Env>,
) -> Result<Submission> {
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
    // The file is read even with `force`: one that was chosen but cannot be
    // read is an error either way.
    let refusal = match lookup::find(options.deny_file.as_deref(), &cwd, DENY_FILE, deny_setting)? {
        Some(file) => {
            let matched = deny::matching(&file, &command.join(" "))?;
            if let Some((_, pattern)) = &matched
                && !options.force
            {
                bail!(
                    "refused: the command matches `{pattern}` in {}; --force adds it anyway",
                    file.path.display()
                );
            }
            let line = matched.map(|(line, _)| line);
            Some(Refusal::new(&file, options.force, line))
        }
        None => None,
    };
    let project = project::detect(&cwd);
    let key = options
        .key
        .unwrap_or_else(|| project::history_key(&project, &cwd, &command.join(" ")));
    let mut env = environment(&cwd)?;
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
            add_variable(&mut env, name, value, secret);
            if secret && let Some(file) = &mut env.file {
                hide_in_file(file, name);
            }
        }
    }
    let spec = Spec {
        command,
        shell,
        cwd: cwd.display().to_string(),
        name: options.name,
        needs: options.needs,
        estimate_secs: options.estimate_secs,
        estimator_shell: options.estimator_shell,
        estimator_secs: None,
        estimator_script: None,
        priority: options.priority.unwrap_or_default(),
        key,
        worktree: project.worktree.map(|p| p.display().to_string()),
        branch: project.branch,
        set_env: env.set,
        prepended: env.prepended,
        rtq_command: options.rtq_command,
        rtq_options: options.rtq_options,
        resubmit_of: None,
        changed_secrets: None,
        after: options.after,
        repeat: options.repeat,
        env_file: env.file,
        refusal,
    };
    Ok(Submission {
        spec,
        env: Some(env.all),
        env_names: Vec::new(),
    })
}

/// Gives the task a variable: `all` gets its value, and `set` what may be
/// shown of it.
fn add_variable(env: &mut Env, name: &str, value: &str, secret: bool) {
    set_variable(&mut env.all, name, value);
    let hidden = secret || is_secret_name(name);
    set_variable(&mut env.set, name, if hidden { HIDDEN } else { value });
    // The new value replaces the folders added before it.
    env.prepended.retain(|(old, _)| !same_name(old, name));
}

/// Hides the value of one variable in the copy of an env file.
fn hide_in_file(file: &mut FileCopy, name: &str) {
    let lines = file.text.lines().map(|line| match line.split_once('=') {
        Some((old, _)) if same_name(old, name) => format!("{old}={HIDDEN}\n"),
        _ => format!("{line}\n"),
    });
    file.text = lines.collect();
}

/// The name of this variable as `map` writes it.
fn find_name<'a>(map: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    map.keys()
        .find(|old| same_name(old, name))
        .map(String::as_str)
}

/// Sets a variable, replacing one of the same name.
fn set_variable(env: &mut BTreeMap<String, String>, name: &str, value: &str) {
    env.retain(|old, _| !same_name(old, name));
    env.insert(name.to_string(), value.to_string());
}

pub fn submit(store: &Store, options: SubmitOptions) -> Result<u64> {
    let env_file = options.env_file.clone();
    let config = store.config()?;
    let spec = build_spec(options, &config.deny_file, |cwd| {
        let setting = &config.env_file;
        let file = lookup::find(env_file.as_deref(), cwd, ENV_FILE, setting)?;
        let mut env = Env {
            all: current_env(),
            ..Env::default()
        };
        add_file(&mut env, file)?;
        Ok(env)
    })?;
    add(store, spec)
}

/// Asks the task's estimator, if it has one. A task is added whether or not
/// that works.
pub(crate) fn ask_estimator(submission: &mut Submission) {
    // Before it runs, so that what is kept is what was asked.
    let script = script::of_estimator(submission);
    let Submission { spec, env, .. } = submission;
    let (Some(line), Some(env)) = (&spec.estimator_shell, env) else {
        return;
    };
    spec.estimator_script = script;
    // Not `eprintln!`, which panics when nobody reads it.
    let warn = |text: String| {
        let _ = writeln!(std::io::stderr(), "rtq: {text}");
    };
    let waiting = |passed: Duration| {
        warn(format!(
            "still waiting for the estimate from `{line}` after {} seconds",
            passed.as_secs()
        ));
    };
    let asked = estimator::ask(
        line,
        &spec.command,
        Path::new(&spec.cwd),
        env,
        estimator::warnings(),
        waiting,
    );
    match asked {
        Ok(secs) => spec.estimator_secs = secs,
        Err(e) => warn(format!("no estimate from `{line}`: {e:#}")),
    }
}

pub(crate) fn add(store: &Store, submission: impl Into<Submission>) -> Result<u64> {
    let mut submission = submission.into();
    // Here, so that a resubmitted task is asked about after the old one is
    // cancelled, and sees what that left behind.
    ask_estimator(&mut submission);
    loop {
        let info = match reach(store)? {
            Reached::Running(info) => info,
            Reached::Stopped(lock) => {
                if update::recent(store, now_ms()) {
                    return add_stopped(store, submission);
                }
                drop(lock);
                ensure_daemon(store)?
            }
        };
        match send(&info, submission.clone()) {
            // It ended for an update before it could take the task.
            Err(e)
                if e.to_string() == ipc::ENDING
                    || (update::recorded(store) && !is_running(store)) =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            sent => return sent,
        }
    }
}

/// Hands a task to the background process.
fn send(info: &DaemonInfo, submission: Submission) -> Result<u64> {
    // An older one drops a request it does not know without a word.
    let unknown = |e: anyhow::Error, cannot: &str| {
        if e.to_string() == ipc::CLOSED {
            e.context(format!(
                "the running rtq cannot {cannot}; an older version needs `rtq stop` and \
                 `rtq start`"
            ))
        } else {
            e
        }
    };
    let spec = &submission.spec;
    let (repeat, after) = (spec.repeat, spec.after);
    let submission = Box::new(submission);
    let answer = match (repeat, after) {
        (Some(_), _) => ipc::call(info, Request::SubmitRepeat(submission))
            .map_err(|e| unknown(e, "run a task several times")),
        (None, Some(_)) => ipc::call(info, Request::SubmitAfter(submission))
            .map_err(|e| unknown(e, "make a task wait for another")),
        (None, None) => ipc::call(info, Request::Submit(submission)),
    };
    match answer? {
        Response::Submitted(id) => Ok(id),
        _ => bail!("unexpected answer from the background process"),
    }
}

/// The queue of the files as it is to be shown. What taking it up changes is
/// written by what changes the queue next, not by a look at it.
fn shown_queue(store: &Store, config: &Config) -> Queue<()> {
    daemon::read_queue(store, config, false).0
}

/// The queue of the files, taken up as a background process would take it up
/// before it changes anything. Only with its lock held.
fn take_up_files(store: &Store) -> Result<Queue<()>> {
    // The settings only give the waiting order, which nobody is told of here.
    let config = store.config().unwrap_or_default();
    let (queue, effects) = daemon::read_queue(store, &config, false);
    carry_out(store, effects)?;
    Ok(queue)
}

/// Does what the queue of the files says to, and returns its answer.
fn carry_out(store: &Store, effects: Vec<Effect<()>>) -> Result<Option<String>> {
    let mut answer = None;
    for effect in effects {
        match effect {
            Effect::Save(task) => store.save_task(&task)?,
            Effect::Tell(event) => {
                if let Some(mut said) = event.said() {
                    // Only then does a command add a task itself.
                    if event.event == Kind::Added {
                        said += " during an update";
                    }
                    note(store, Level::Info, &said);
                }
            }
            Effect::Log(message) => note(store, Level::Info, &message),
            Effect::Answer(said) => answer = Some(said),
            // For a run or an end of rtq, and the files have neither.
            Effect::Start(..)
            | Effect::Kill
            | Effect::Release(())
            | Effect::RecordRun { .. }
            | Effect::Learn(_)
            | Effect::Exit(_) => {}
        }
    }
    Ok(answer)
}

/// Adds a task to the files, for the next background process. Only with its
/// lock held.
fn add_stopped(store: &Store, mut submission: Submission) -> Result<u64> {
    let kept = daemon::Kept::take(&mut submission.spec);
    let script = script::read(&submission, false);
    let mut queue = take_up_files(store)?;
    let refused = |refused| match refused {
        Refused::NoTask(after) => anyhow!("{} to wait for", store.no_task(after)),
        _ => anyhow!("the task cannot be added"),
    };
    let task = queue.draft(now_ms(), submission, script).map_err(refused)?;
    let id = task.id;
    store.save_task(&task)?;
    kept.save(store, id, |warning| {
        // Not `eprintln!`, which panics when nobody reads it.
        let _ = writeln!(std::io::stderr(), "rtq: {warning}");
    });
    let effects = queue
        .apply(now_ms(), Input::Add(Box::new(task)))
        .map_err(refused)?;
    carry_out(store, effects)?;
    Ok(id)
}

/// Puts a line in rtq's own log, which the background process writes otherwise.
/// Command lines, variables and task output must not be in `message`.
pub fn note(store: &Store, level: Level, message: &str) {
    let limits = store.config().unwrap_or_default().log_limits();
    // What is done is done whether or not this can be said.
    let _ = Journal::new(store.log_dir()).write(level, message, limits, now_ms());
}

/// Why `events` returned.
#[derive(Debug, PartialEq, Eq)]
pub enum Listened {
    /// `each` wanted no more.
    Enough,
    /// rtq stopped for an update, which a listener must not be in the way of.
    Updating,
}

/// Calls `each` with every event as a line of JSON, until it returns false.
/// While rtq is not running this waits for it, without starting it, and goes
/// on after a restart. It does not wait while rtq is being updated.
pub fn events(store: &Store, mut each: impl FnMut(&str) -> bool) -> Result<Listened> {
    // Since when there has been no rtq to listen to.
    let mut waiting_since = None;
    let mut refused = 0;
    loop {
        let Some(info) = running_daemon(store) else {
            if update::recent(store, now_ms()) {
                return Ok(Listened::Updating);
            }
            waiting_since.get_or_insert_with(now_ms);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let mut reader = match ipc::listen(&info, waiting_since) {
            Ok(reader) => reader,
            // It may be stopping. One that keeps refusing is too old.
            Err(_) if refused < 3 => {
                refused += 1;
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            Err(e) => {
                return Err(e).context(
                    "the running rtq does not send events; an older version needs `rtq stop` \
                     and `rtq start`",
                );
            }
        };
        refused = 0;
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok() && line.ends_with('\n') {
            let event = line.trim_end();
            if !event.is_empty() && !each(event) {
                return Ok(Listened::Enough);
            }
            line.clear();
        }
        waiting_since = Some(now_ms());
    }
}

/// What `resubmit` did.
pub struct Resubmitted {
    /// The new number of the task that was named.
    pub id: u64,
    /// What happened to the old tasks that had not ended.
    pub cancelled: Vec<String>,
    /// The old and new number of each task, when the named one is part of a
    /// chain; empty otherwise.
    pub chain: Vec<(u64, u64)>,
}

/// The options for the other tasks of a chain: none of those given for the
/// named one, except what they cannot be added again without.
fn for_the_rest(task: &Task, given: &SubmitOptions) -> SubmitOptions {
    // Only a finished task has lost its hidden values.
    let old = &task.spec;
    let lost: Vec<&String> = match task.env() {
        Some(_) => Vec::new(),
        None => old
            .set_env
            .iter()
            .filter(|(_, value)| *value == HIDDEN)
            .map(|(name, _)| name)
            .collect(),
    };
    let needed = |assignments: &[String]| -> Vec<String> {
        assignments
            .iter()
            .filter(|assignment| {
                assignment
                    .split_once('=')
                    .is_some_and(|(new, _)| lost.iter().any(|name| same_name(new, name)))
            })
            .cloned()
            .collect()
    };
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
        env_file: given.env_file.clone().filter(|_| !lost.is_empty()),
        env: needed(&given.env),
        secret_env: needed(&given.secret_env),
        deny_file: given.deny_file.clone(),
        force: given.force,
        rtq_command: given.rtq_command.clone(),
        // Nothing of this task was changed.
        rtq_options: Some(Vec::new()),
    }
}

/// Adds `old` again, with the options given now in place of its own, after
/// cancelling it if it has not ended. When it waits for another task, or one
/// waits for it, the whole chain is added again, waiting as before.
pub fn resubmit(store: &Store, old: &Task, given: SubmitOptions) -> Result<Resubmitted> {
    let mut tasks: BTreeMap<u64, Task> =
        store.load_tasks().into_iter().map(|t| (t.id, t)).collect();
    tasks.insert(old.id, old.clone());
    let chain = sched::chain(&tasks, old.id).map_err(|(task, gone)| {
        anyhow!(
            "task {task} waited for task {gone}, which was deleted, so the chain cannot be \
             added again as a whole; add its tasks anew"
        )
    })?;
    let whole = chain.len() > 1;
    if whole && given.after.is_some() {
        bail!("--after cannot change what a task of a chain waits for");
    }
    // Everything is read and checked before the cancel: that removes the old
    // environment, and a mistake must leave the old tasks as they were.
    let deny_file = store.config()?.deny_file;
    let prepare = |task: &Task, options: SubmitOptions| -> Result<Submission> {
        let options = inherit(options, &task.spec);
        let env = old_env(task, store.load_env_file(task.id), &options)?;
        let mut new = build_spec(options, &deny_file, |_| Ok(env))?;
        new.spec.resubmit_of = Some(task.id);
        // Now or never: cancelling the old task removes its values.
        new.spec.changed_secrets = changed_secrets(task, &new);
        Ok(new)
    };
    let mut specs = BTreeMap::new();
    for task in chain.iter().filter(|t| t.id != old.id) {
        let spec = prepare(task, for_the_rest(task, &given))
            .with_context(|| format!("cannot add task {} of the chain again", task.id))?;
        specs.insert(task.id, spec);
    }
    specs.insert(old.id, prepare(old, given)?);

    // Before the new ones are added: without a background process, adding starts
    // the queue, which would start an old task. Those that wait go first, so
    // each is cancelled by name.
    let mut cancelled = Vec::new();
    for task in chain.iter().rev().filter(|t| !t.state().is_finished()) {
        cancelled.push(cancel(store, task.id)?);
    }
    let mut ids: BTreeMap<u64, u64> = BTreeMap::new();
    for task in &chain {
        let Some(mut spec) = specs.remove(&task.id) else {
            continue;
        };
        if let Some(after) = task.spec.after {
            spec.spec.after = ids.get(&after).copied();
        }
        let id = add(store, spec).with_context(|| {
            let mut done = cancelled.clone();
            done.extend(
                ids.iter()
                    .map(|(old, new)| format!("task {old} was added as {new}")),
            );
            match done.is_empty() {
                true => "the task was not added".into(),
                false => format!("{}, but not all was added", done.join(", ")),
            }
        })?;
        ids.insert(task.id, id);
    }
    Ok(Resubmitted {
        id: ids[&old.id],
        cancelled,
        chain: if whole {
            ids.into_iter().collect()
        } else {
            Vec::new()
        },
    })
}

/// The queue as it is now. Without a background process it comes from disk.
/// The tasks `ids` are in it however long ago they finished.
pub fn snapshot(store: &Store, ids: &[u64], finished: usize) -> Result<Snapshot> {
    // It may end or restart after it is found and before it has answered. Then
    // the one there is now is asked, or else the files are read.
    while let Some(info) = running_daemon(store) {
        match asked_snapshot(&info, ids, finished) {
            Err(e) if running_daemon(store).is_some_and(|now| now.token == info.token) => {
                return Err(e);
            }
            Err(_) => {}
            answered => return answered,
        }
    }
    let config = store.config()?;
    let queue = shown_queue(store, &config);
    let log_of = |id| store.log_path(id).display().to_string();
    Ok(sched::snapshot(
        queue.all().into_values(),
        queue.history(),
        &config,
        log_of,
        now_ms(),
        finished,
        ids,
    ))
}

/// The queue as `info` tells it, with the tasks `ids`.
fn asked_snapshot(info: &DaemonInfo, ids: &[u64], finished: usize) -> Result<Snapshot> {
    let (id, more) = match ids.split_first() {
        Some((&id, more)) => (Some(id), more),
        None => (None, ids),
    };
    let mut snapshot = ask_snapshot(info, id, more.to_vec(), finished)?;
    // An older background process knows nothing of `more`, so what it left out
    // is asked for one at a time.
    for &id in more {
        if snapshot.find(id).is_none() {
            let alone = ask_snapshot(info, Some(id), Vec::new(), 0)?;
            let found = alone.finished.into_iter().find(|v| v.id == id);
            snapshot.finished.extend(found);
        }
    }
    Ok(snapshot)
}

/// The tasks that match `query`, the closest first and at most `limit` of them,
/// with the queue they are in. Ask for just the ids so a long history never
/// has to be sent over at once.
pub fn search(store: &Store, query: &Query, limit: usize) -> Result<(Snapshot, Vec<u64>)> {
    let mut ids = matching_ids(store, query, limit);
    let snapshot = snapshot(store, &ids, 0)?;
    // One may have been deleted in between.
    ids.retain(|&id| snapshot.find(id).is_some());
    Ok((snapshot, ids))
}

fn matching_ids(store: &Store, query: &Query, limit: usize) -> Vec<u64> {
    if let Some(info) = running_daemon(store) {
        let (typed, regex) = query.input();
        let request = Request::Search {
            typed: typed.into(),
            regex,
            limit,
        };
        if let Ok(Response::Matches(ids)) = ipc::call(&info, request) {
            return ids;
        }
    }
    // No background process, one that ended, or one too old to know Search.
    let queue = shown_queue(store, &store.config().unwrap_or_default());
    let tasks: Vec<Task> = queue.all().into_values().map(|t| t.to_task()).collect();
    let kept: BTreeMap<u64, search::Kept> = tasks
        .iter()
        .map(|t| (t.id, search::Kept::new(store.kept_texts(t.id))))
        .collect();
    let mut ids = search::matching(query, &tasks, |id| kept.get(&id));
    ids.truncate(limit);
    ids
}

fn ask_snapshot(
    info: &DaemonInfo,
    id: Option<u64>,
    more: Vec<u64>,
    finished: usize,
) -> Result<Snapshot> {
    match ipc::call(info, Request::Snapshot { id, more, finished })? {
        Response::Snapshot(snapshot) => Ok(*snapshot),
        _ => bail!("unexpected answer from the background process"),
    }
}

pub fn cancel(store: &Store, id: u64) -> Result<String> {
    // Starting the background process just to cancel would start the queue.
    // Holding its lock keeps it from starting while the file changes.
    let info = match reach(store)? {
        Reached::Running(info) => info,
        Reached::Stopped(_lock) => return cancel_stopped(store, id),
    };
    match ipc::call(&info, Request::Cancel(id))? {
        Response::Cancelled(message) => Ok(message),
        _ => bail!("unexpected answer from the background process"),
    }
}

/// Cancels a task in the files. Only with the lock of the background process
/// held.
fn cancel_stopped(store: &Store, id: u64) -> Result<String> {
    let mut queue = take_up_files(store)?;
    let effects = queue
        .apply(now_ms(), Input::Cancel(id))
        .map_err(|_| anyhow!(store.no_task(id)))?;
    carry_out(store, effects)?.context("the cancel was not answered")
}

/// What clearing the queue would remove, to ask before doing it. `None` when
/// nothing waits.
pub fn clear_warning(waiting: usize) -> Option<String> {
    let tasks = match waiting {
        0 => return None,
        1 => "task is",
        _ => "tasks are",
    };
    Some(format!(
        "{waiting} {tasks} waiting and will be removed. This cannot be undone."
    ))
}

/// How long a stopping rtq gets to be gone once it no longer answers.
const GONE_WAIT: Duration = Duration::from_secs(10);
/// How often a waiting stop asks whether the running task is still there.
const ASK_EVERY: Duration = Duration::from_millis(500);

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// It was not running. With `clear`, its queue is cleared all the same.
    NotRunning,
    Stopped,
    /// The stop was taken back while it waited for the running task.
    TakenBack,
}

/// Stops rtq: once the running task has ended, or at once with `force`, which
/// puts that task back at the top of the queue. `clear` removes the waiting
/// tasks. Returns when the background process is gone, so the program file can
/// be replaced right after. `waiting` is told the tasks that are waited for.
pub fn stop(
    store: &Store,
    force: bool,
    clear: bool,
    mut waiting: impl FnMut(&[u64]),
) -> Result<Stopped> {
    let info = match running_daemon(store) {
        Some(info) => Some(info),
        // For an update, one that is starting is waited for, and then stopped.
        None if update::recorded(store) => match reach(store)? {
            Reached::Running(info) => Some(info),
            Reached::Stopped(_) => None,
        },
        None => None,
    };
    let Some(info) = info else {
        if clear {
            clear_stopped(store)?;
        }
        return Ok(Stopped::NotRunning);
    };
    if let Err(e) = ipc::call(&info, Request::Stop { force, clear }) {
        // An older one drops the request without a word.
        if e.to_string() != ipc::CLOSED {
            return Err(e);
        }
        if !force || clear {
            return Err(e.context(
                "the running rtq is an older version that can only stop at once, ending the \
                 running task: `rtq stop --force` does that",
            ));
        }
        ipc::call(&info, Request::Shutdown)?;
    }
    let lock = File::create(store.daemon_lock())?;
    let mut told = false;
    let mut ask_at = Instant::now();
    let mut gone_by = None;
    loop {
        if lock.try_lock().is_ok() {
            return Ok(Stopped::Stopped);
        }
        if ask_at.checked_duration_since(Instant::now()).is_none() {
            ask_at = Instant::now() + ASK_EVERY;
            match running_daemon(store) {
                // Another one has taken over, so the one asked is gone.
                Some(now) if now.token != info.token => return Ok(Stopped::Stopped),
                Some(now) => {
                    gone_by = None;
                    // It may end between the two questions.
                    if let Ok(queue) = ask_snapshot(&now, None, Vec::new(), 0) {
                        if queue.stopping != Some(Stopping::Stop) {
                            return Ok(Stopped::TakenBack);
                        }
                        if !told && !force && !queue.running.is_empty() {
                            told = true;
                            let ids: Vec<u64> = queue.running.iter().map(|v| v.id).collect();
                            waiting(&ids);
                        }
                    }
                }
                None => {
                    let by = *gone_by.get_or_insert_with(|| Instant::now() + GONE_WAIT);
                    if by.checked_duration_since(Instant::now()).is_none() {
                        return Ok(Stopped::Stopped);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Removes the waiting tasks while rtq is not running.
fn clear_stopped(store: &Store) -> Result<()> {
    // Keeps rtq from starting while the files change.
    let lock = File::create(store.daemon_lock())?;
    lock.try_lock()
        .context("rtq started just now; run the command again")?;
    let mut queue = take_up_files(store)?;
    let clear = Input::Stop {
        then: Stopping::Stop,
        force: false,
        clear: true,
    };
    let effects = queue
        .apply(now_ms(), clear)
        .map_err(|refused| anyhow!("cannot clear the queue: {refused:?}"))?;
    carry_out(store, effects)?;
    Ok(())
}

/// Takes back a stop or restart that waits for the running task. `false` when
/// none does.
pub fn resume(store: &Store) -> Result<bool> {
    let Some(info) = running_daemon(store) else {
        return Ok(false);
    };
    // An older one has no stop that waits.
    let queue = ask_snapshot(&info, None, Vec::new(), 0)?;
    if queue.stopping.is_none() {
        return Ok(false);
    }
    ipc::call(&info, Request::Resume)?;
    Ok(true)
}

/// Opens an address in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let mut command = url_opener();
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
    use crate::model::State;
    use std::collections::VecDeque;
    use std::io::Write;
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::sched::View;
    use crate::store::History;
    use crate::testing::{self, Folder};

    fn nothing_given() -> SubmitOptions {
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

    #[test]
    fn a_new_command_replaces_the_old_one_and_a_chosen_key_is_kept() {
        let cwd = std::env::temp_dir();
        let made = project::history_key(&project::detect(&cwd), &cwd, "echo old");
        let mut old = Spec {
            command: vec!["echo old".into()],
            shell: true,
            cwd: cwd.display().to_string(),
            needs: vec![Resource::Cpu],
            estimate_secs: Some(60),
            key: made,
            ..Spec::default()
        };
        let same = inherit(nothing_given(), &old);
        assert_eq!(same.shell.as_deref(), Some("echo old"));
        assert_eq!(same.needs, [Resource::Cpu]);
        assert_eq!(same.estimate_secs, Some(60));
        assert_eq!(same.priority, Some(Priority::Normal));
        assert_eq!(same.key, None);

        let given = SubmitOptions {
            command: vec!["tool".into()],
            estimate_secs: Some(5),
            ..nothing_given()
        };
        let changed = inherit(given, &old);
        assert_eq!(
            (changed.shell, changed.command),
            (None, vec!["tool".into()])
        );
        assert_eq!(changed.estimate_secs, Some(5));

        old.priority = Priority::Low;
        assert_eq!(inherit(nothing_given(), &old).priority, Some(Priority::Low));
        let given = SubmitOptions {
            priority: Some(Priority::Normal),
            ..nothing_given()
        };
        assert_eq!(inherit(given, &old).priority, Some(Priority::Normal));

        old.key = "mine".into();
        assert_eq!(inherit(nothing_given(), &old).key.as_deref(), Some("mine"));
    }

    #[test]
    fn a_finished_task_needs_its_hidden_values_again() {
        let spec = Spec {
            set_env: BTreeMap::from([
                ("RTQ_TEST_PLAIN".to_string(), "a".to_string()),
                ("RTQ_TEST_HUSH".to_string(), HIDDEN.to_string()),
            ]),
            ..Spec::default()
        };
        let old = testing::task(1, State::Succeeded, spec);
        let error = old_env(&old, None, &nothing_given())
            .unwrap_err()
            .to_string();
        assert!(error.ends_with(": RTQ_TEST_HUSH"), "{error}");

        let given = SubmitOptions {
            secret_env: vec!["RTQ_TEST_HUSH=b".into()],
            ..nothing_given()
        };
        let env = old_env(&old, None, &given).unwrap();
        assert_eq!(env.all["RTQ_TEST_PLAIN"], "a");
        assert!(!env.set.contains_key("RTQ_TEST_HUSH"));
    }

    #[test]
    fn a_new_secret_is_hidden_in_the_kept_env_file_too() {
        let queued = testing::with_env(Spec::default(), BTreeMap::new());
        let old = testing::task(1, State::Queued, queued);
        let kept = FileCopy {
            path: "x.env".into(),
            text: "RTQ_TEST_A=shown\nRTQ_TEST_B=b\n".into(),
        };
        let given = SubmitOptions {
            shell: Some("echo".into()),
            secret_env: vec!["RTQ_TEST_A=other".into()],
            ..nothing_given()
        };
        let env = old_env(&old, Some(kept), &given).unwrap();
        let spec = build_spec(given, "", |_| Ok(env)).unwrap();
        assert_eq!(
            spec.spec.env_file.unwrap().text,
            "RTQ_TEST_A=****\nRTQ_TEST_B=b\n"
        );
    }

    #[test]
    fn a_given_variable_replaces_the_inherited_one() {
        let mut env = BTreeMap::from([("Path".to_string(), "old".to_string())]);
        set_variable(&mut env, "PATH", "new");
        assert_eq!(env["PATH"], "new");
        assert_eq!(env.len(), if cfg!(windows) { 1 } else { 2 });
    }

    #[test]
    fn a_prepended_folder_is_shown_without_what_was_inherited() {
        let joined = |a: &str, b: &str| format!("{a}{}{b}", if cfg!(windows) { ';' } else { ':' });
        let mut env = Env {
            all: BTreeMap::from([("LIB".to_string(), "inherited".to_string())]),
            ..Env::default()
        };

        prepend(&mut env, "LIB", "a");
        assert_eq!(env.all["LIB"], joined("a", "inherited"));
        assert_eq!(env.set, BTreeMap::new());
        assert_eq!(env.prepended, [("LIB".to_string(), "a".to_string())]);

        // A value that is set replaces the folders before it, and one added to
        // it is part of what was given.
        add_variable(&mut env, "LIB", "given", false);
        assert!(env.prepended.is_empty());
        prepend(&mut env, "LIB", "b");
        assert_eq!(env.set["LIB"], joined("b", "given"));
        assert!(env.prepended.is_empty());

        add_variable(&mut env, "LIB", "hush", true);
        prepend(&mut env, "LIB", "c");
        assert_eq!(env.all["LIB"], joined("c", "hush"));
        assert_eq!(env.set["LIB"], HIDDEN);

        // Alone, with no separator that would stand for the current folder.
        prepend(&mut env, "NEW", "d");
        assert_eq!(env.all["NEW"], "d");
    }

    /// What is wrong with a script that is started as a new program.
    fn first_start(name: &str, windows: &str, unix: &str, limit: u64) -> String {
        let folder = crate::testing::Folder::new();
        let store = folder.store();
        let program = crate::upgrade::scripted::program(&folder, name, windows, unix);
        let limit = Duration::from_secs(limit);
        let started = start_unconfirmed(&store, &program, "1.0", &[], limit);
        format!("{:#}", started.map(drop).unwrap_err())
    }

    #[test]
    fn a_new_program_that_ends_or_does_not_answer_is_said() {
        let _limit = crate::testing::time_limit();
        let ended = first_start("ends", "exit /b 3", "exit 3", 20);
        assert!(ended.starts_with("it ended while starting ("), "{ended}");
        assert!(ended.contains('3'), "{ended}");
        // It outlasts the limit, then ends by itself.
        let silent = first_start("silent", "ping -n 4 127.0.0.1 >nul", "exec sleep 3", 1);
        assert_eq!(silent, "it did not answer within 1 seconds");
    }

    #[test]
    fn only_the_process_that_was_started_says_its_version() {
        let info = |pid, version: &str| DaemonInfo {
            pid,
            port: 0,
            web_port: 0,
            token: String::new(),
            in_use: BTreeMap::new(),
            config_version: CONFIG_VERSION,
            version: version.into(),
        };
        assert_eq!(answered(None, 7, "1.0"), None);
        assert_eq!(answered(Some(info(8, "1.0")), 7, "1.0"), None);
        assert_eq!(answered(Some(info(7, "1.0")), 7, "1.0"), Some(Ok(())));
        let other = answered(Some(info(7, "0.9")), 7, "1.0")
            .unwrap()
            .unwrap_err();
        assert_eq!(other, "it answers as version '0.9', not '1.0'");
    }

    #[test]
    fn a_process_is_ended_unless_it_is_to_stay() {
        let _limit = crate::testing::time_limit();
        let folder = crate::testing::Folder::new();
        let program = crate::upgrade::scripted::program(
            &folder,
            "stays",
            "ping -n 6 127.0.0.1 >nul",
            "exec sleep 5",
        );
        let mut child = Command::new(program).spawn().unwrap();
        end_unless(&mut child, true);
        assert!(child.try_wait().unwrap().is_none());
        end_unless(&mut child, false);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn a_new_program_that_cannot_be_run_is_said() {
        let folder = crate::testing::Folder::new();
        let store = folder.store();
        let none = folder.path().join("none");
        let started = start_unconfirmed(&store, &none, "1.0", &[], FIRST_ANSWER);
        let e = format!("{:#}", started.map(drop).unwrap_err());
        assert!(e.starts_with("it cannot be run"), "{e}");
    }

    #[test]
    fn the_last_error_in_the_log_says_why_a_start_failed() {
        let folder = crate::testing::Folder::new();
        let store = folder.store();
        assert_eq!(last_error(&store), None);
        let journal = Journal::new(store.log_dir());
        let limits = crate::store::Config::default().log_limits();
        for (level, said) in [
            (Level::Error, "first"),
            (Level::Error, "rtq could not start: no port"),
            (
                Level::Error,
                "update: failed, from rtq 0.1.0: an earlier one",
            ),
            (Level::Info, "no error here"),
        ] {
            journal.write(level, said, limits, 0).unwrap();
        }
        assert_eq!(last_error(&store).unwrap(), "rtq could not start: no port");
        // Still found with much said after it.
        for _ in 0..100 {
            journal
                .write(Level::Info, &"-".repeat(100), limits, 0)
                .unwrap();
        }
        assert_eq!(last_error(&store).unwrap(), "rtq could not start: no port");
    }

    /// What the fake background process does with one request.
    enum Act {
        Answer(Response),
        /// As an older one does with a request it does not know.
        HangUp,
        /// The bytes of an event stream, after which it hangs up.
        Events(&'static str),
    }

    /// Stands in for the background process of `store`, on this computer only.
    /// It answers pings itself and leaves every other request to `act`.
    fn serve(store: &Store, config_version: u32, act: impl FnMut(Request) -> Act + Send + 'static) {
        serve_as(store, "token", config_version, act);
    }

    /// The same, as one that knows its callers by `token`.
    fn serve_as(
        store: &Store,
        token: &'static str,
        config_version: u32,
        mut act: impl FnMut(Request) -> Act + Send + 'static,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let info = DaemonInfo {
            pid: std::process::id(),
            port: listener.local_addr().unwrap().port(),
            web_port: 4321,
            token: token.into(),
            in_use: BTreeMap::new(),
            config_version,
            version: String::new(),
        };
        std::fs::write(store.daemon_file(), serde_json::to_vec(&info).unwrap()).unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Ok(request) = ipc::receive(&stream, token) else {
                    continue;
                };
                if matches!(request, Request::Ping) {
                    let _ = ipc::reply(&stream, &Response::Ok);
                    continue;
                }
                match act(request) {
                    Act::Answer(response) => {
                        let _ = ipc::reply(&stream, &response);
                    }
                    Act::HangUp => {}
                    Act::Events(bytes) => {
                        let _ = ipc::reply(&stream, &Response::Ok);
                        let _ = stream.write_all(bytes.as_bytes());
                    }
                }
            }
        });
    }

    /// What the last of the fakes of `handing_over` does when asked the queue.
    #[derive(Clone, Copy, Debug)]
    pub(super) enum Last {
        Answers,
        /// Ends without answering, as one that stops does.
        Ends,
        /// Hangs up and runs on, which is an error.
        HangsUp,
    }

    /// A fake that `left` times is replaced by another just as it is asked for
    /// the queue, as by a restart.
    fn handing_over(store: &Store, left: usize, last: Last) {
        const TOKENS: [&str; 5] = ["a", "b", "c", "d", "e"];
        let home = store.home.clone();
        let mut asks = 0;
        serve_as(store, TOKENS[left], CONFIG_VERSION, move |_| {
            let store = Store { home: home.clone() };
            if left > 0 {
                handing_over(&store, left - 1, last);
                return Act::HangUp;
            }
            match last {
                Last::Answers => Act::Answer(waiting_queue(Some(Stopping::Restart))),
                Last::Ends => {
                    std::fs::remove_file(store.daemon_file()).unwrap();
                    Act::HangUp
                }
                // It ends in the end, so that asking it for ever fails the
                // test instead of hanging it.
                Last::HangsUp => {
                    asks += 1;
                    if asks == 20 {
                        std::fs::remove_file(store.daemon_file()).unwrap();
                    }
                    Act::HangUp
                }
            }
        });
    }

    /// Asks for the queue while `restarts` restarts get in the way.
    pub(super) fn asked_over_restarts(restarts: usize, last: Last) {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        store.save_task(&task(1, State::Queued, None)).unwrap();
        handing_over(store, restarts, last);
        let got = snapshot(store, &[], 0);
        match last {
            Last::Answers => assert_eq!(got.unwrap().stopping, Some(Stopping::Restart)),
            Last::Ends => {
                let got = got.unwrap();
                assert!(!got.daemon_running);
                assert_eq!(got.waiting.len(), 1);
            }
            Last::HangsUp => assert_eq!(got.err().unwrap().to_string(), ipc::CLOSED),
        }
    }

    #[test]
    fn the_queue_is_told_though_rtq_ends_or_restarts_while_asked() {
        for restarts in [0, 1] {
            for last in [Last::Answers, Last::Ends, Last::HangsUp] {
                asked_over_restarts(restarts, last);
            }
        }
    }

    /// A fake that takes every task, and keeps what it was given.
    fn accepting(store: &Store) -> Arc<Mutex<Vec<Submission>>> {
        let added = Arc::new(Mutex::new(Vec::new()));
        let kept = added.clone();
        serve(store, CONFIG_VERSION, move |request| match request {
            Request::Submit(spec) | Request::SubmitAfter(spec) | Request::SubmitRepeat(spec) => {
                let mut kept = kept.lock().unwrap();
                kept.push(*spec);
                Act::Answer(Response::Submitted(100 + kept.len() as u64))
            }
            _ => Act::HangUp,
        });
        added
    }

    /// Holds the lock of the background process, as a running or starting one
    /// does.
    fn locked(store: &Store) -> File {
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// Lets go of `held` a little later.
    fn release_later<T: Send + 'static>(held: T) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        })
    }

    #[test]
    fn the_lock_is_waited_for_while_nobody_answers() {
        let folder = Folder::new();
        let queue = folder.store();
        let released = release_later(locked(&queue));
        assert!(matches!(reach(&queue), Ok(Reached::Stopped(_))));
        released.join().unwrap();
    }

    #[test]
    fn a_stop_waits_for_one_that_is_starting_only_during_an_update() {
        for updating in [false, true] {
            let folder = Folder::new();
            let queue = folder.store();
            let store = &queue;
            if updating {
                begin_update(store).unwrap();
            }
            let released = release_later(locked(store));
            let asked = Instant::now();
            let stopped = stop(store, false, false, |_| {}).unwrap();
            assert_eq!(stopped, Stopped::NotRunning);
            assert_eq!(asked.elapsed() >= Duration::from_millis(300), updating);
            released.join().unwrap();
        }
    }

    #[test]
    fn the_other_commands_are_waited_for() {
        let folder = Folder::new();
        let queue = folder.store();
        let released = release_later(in_use(&queue).unwrap());
        let asked = Instant::now();
        assert!(wait_for_others(&queue).unwrap());
        assert!(asked.elapsed() >= Duration::from_millis(300));
        released.join().unwrap();
    }

    #[test]
    fn an_update_goes_on_while_it_is_recorded_and_rtq_waits_to_stop() {
        for (stopping, since, expected) in [
            (Some(Stopping::Stop), None, false),
            (Some(Stopping::Stop), Some(0), true),
            (None, Some(0), false),
        ] {
            let folder = Folder::new();
            let queue = folder.store();
            serve(&queue, CONFIG_VERSION, move |_| {
                Act::Answer(waiting_queue(stopping))
            });
            if let Some(since) = since {
                update::record(&queue, since).unwrap();
            }
            assert_eq!(updating(&queue), expected, "{stopping:?} {since:?}");
        }
    }

    #[test]
    fn a_task_is_sent_again_only_when_it_was_not_taken() {
        // What the first answer is, whether an update is recorded, and whether
        // the task is then sent a second time.
        for (answer, recorded, again) in [
            (ipc::ENDING, false, true),
            (ipc::ENDING, true, true),
            ("there is no task 7", false, false),
            ("there is no task 7", true, false),
        ] {
            let folder = Folder::new();
            let queue = folder.store();
            let store = &queue;
            let mut first = true;
            serve(store, CONFIG_VERSION, move |_| {
                let response = match std::mem::take(&mut first) {
                    true => Response::Error(answer.into()),
                    false => Response::Submitted(5),
                };
                Act::Answer(response)
            });
            let _running = locked(store);
            if recorded {
                begin_update(store).unwrap();
            }
            let added = add(store, Spec::default());
            match again {
                true => assert_eq!(added.unwrap(), 5),
                false => assert_eq!(added.unwrap_err().to_string(), answer),
            }
        }
    }

    fn echo() -> SubmitOptions {
        SubmitOptions {
            shell: Some("echo forbidden".into()),
            cwd: Some(std::env::temp_dir()),
            ..nothing_given()
        }
    }

    fn task(id: u64, state: State, after: Option<u64>) -> Task {
        let spec = Spec {
            cwd: std::env::temp_dir().display().to_string(),
            after,
            ..testing::spec(&["echo"])
        };
        testing::task(id, state, testing::with_env(spec, BTreeMap::new()))
    }

    fn snapshot_of(tasks: &[Task], asked: &[u64]) -> Snapshot {
        sched::snapshot(
            tasks,
            &History::default(),
            &Default::default(),
            |_| String::new(),
            0,
            0,
            asked,
        )
    }

    #[test]
    fn a_running_rtq_is_found_by_asking_it() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        assert!(!is_running(store));
        assert!(running_daemon(store).is_none());
        assert!(restart_pending(store).unwrap().is_empty());
        assert_eq!(
            stop(store, false, false, |_| {}).unwrap(),
            Stopped::NotRunning
        );

        serve(store, CONFIG_VERSION, |_| Act::HangUp);
        assert!(is_running(store));
        assert_eq!(running_daemon(store).unwrap().web_port, 4321);
        // It did not say which port it uses, so that one is not applied.
        assert_eq!(restart_pending(store).unwrap(), ["web_port"]);
        assert_eq!(web_url(store).unwrap(), "http://127.0.0.1:4321/");
    }

    #[test]
    fn an_update_finds_a_running_rtq_and_does_not_start_another() {
        use crate::upgrade::{Source, System};
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        serve(store, CONFIG_VERSION, |_| Act::HangUp);
        assert!(Source::main().running(store));
        // Nothing has to be started, so the program is not looked at.
        let none = store.home.join("none");
        Source::main().start(store, &none).unwrap();
    }

    #[test]
    fn settings_are_kept_from_an_rtq_too_old_to_read_them() {
        for (version, writable) in [
            (CONFIG_VERSION - 1, false),
            (CONFIG_VERSION, true),
            (CONFIG_VERSION + 1, true),
        ] {
            let folder = Folder::new();
            let queue = folder.store();
            let store = &queue;
            serve(store, version, |_| Act::HangUp);
            assert_eq!(check_config_writable(store).is_ok(), writable);
            assert_eq!(set_config(store, "web_port", "8123").is_ok(), writable);
            let saved = store.config().unwrap().web_port == 8123;
            assert_eq!(saved, writable);
        }
    }

    #[test]
    fn a_background_process_is_started_and_waited_for() {
        let folder = Folder::new();
        let queue = folder.store();
        let nowhere = Store {
            home: queue.home.join("missing"),
        };
        // It starts in the queue's folder, so this cannot work.
        assert!(spawn_daemon(&nowhere, &[]).is_err());

        // What is started here is this test program, which does not know the
        // arguments and ends. The fake comes up a little later in its place.
        let home = queue.home.clone();
        let later = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            serve(&Store { home }, CONFIG_VERSION, |_| Act::HangUp);
        });
        assert_eq!(ensure_daemon(&queue).unwrap().web_port, 4321);
        later.join().unwrap();
    }

    #[test]
    fn the_environment_of_a_task_is_the_one_it_is_submitted_from() {
        let env = current_env();
        let ours: Vec<(String, String)> = std::env::vars()
            .filter(|(name, _)| !name.starts_with('='))
            .collect();
        assert!(!ours.is_empty());
        assert_eq!(env, ours.into_iter().collect());
    }

    #[test]
    fn an_env_file_tells_which_names_it_gives_a_value() {
        let mut env = Env::default();
        assert!(add_file(&mut env, None).unwrap().is_empty());
        let file = lookup::Found {
            path: std::env::temp_dir().join("x.env"),
            text: "A=1\nprepend P=bin\nB=2\n".into(),
        };
        assert_eq!(add_file(&mut env, Some(file)).unwrap(), ["A", "B"]);
    }

    #[test]
    fn nothing_is_put_after_a_folder_when_the_list_is_empty() {
        assert_eq!(in_front("a", Some(&String::new())), "a");
    }

    #[test]
    fn only_hidden_values_that_differ_are_reported_as_changed() {
        let spec = |variables: &[(&str, bool, &str)]| {
            let spec = Spec {
                set_env: variables
                    .iter()
                    .map(|&(name, hidden, value)| {
                        let shown = if hidden { HIDDEN } else { value };
                        (name.to_string(), shown.to_string())
                    })
                    .collect(),
                ..Spec::default()
            };
            let env = variables
                .iter()
                .map(|(name, _, value)| (name.to_string(), value.to_string()))
                .collect();
            testing::with_env(spec, env)
        };
        let old = spec(&[
            ("CHANGED", true, "1"),
            ("SAME", true, "1"),
            ("WAS_SHOWN", false, "1"),
            ("NOW_SHOWN", true, "1"),
        ]);
        let new = spec(&[
            ("CHANGED", true, "2"),
            ("SAME", true, "1"),
            ("WAS_SHOWN", true, "2"),
            ("NOW_SHOWN", false, "2"),
        ]);
        assert_eq!(changed_secrets(&old, &new).unwrap(), ["CHANGED"]);
        assert_eq!(changed_secrets(&Submission::default(), &new), None);
    }

    #[test]
    fn a_refused_command_is_added_only_with_force() {
        let folder = Folder::new();
        let queue = folder.store();
        let deny = queue.home.join("deny");
        std::fs::write(&deny, "forbidden\n").unwrap();
        let build = |force| {
            let options = SubmitOptions {
                deny_file: Some(deny.clone()),
                force,
                ..echo()
            };
            build_spec(options, "", |_| Ok(Env::default()))
        };
        let refused = build(false).unwrap_err().to_string();
        assert!(refused.starts_with("refused"), "{refused}");
        assert_eq!(build(true).unwrap().spec.refusal.unwrap().matched, Some(1));
    }

    #[test]
    fn a_submitted_task_has_its_environment_and_its_estimate() {
        let _limit = crate::testing::time_limit();
        let folder = Folder::new();
        let queue = folder.store();
        let added = accepting(&queue);
        let options = SubmitOptions {
            estimator_shell: Some("echo 5".into()),
            ..echo()
        };
        assert_eq!(submit(&queue, options).unwrap(), 101);
        assert_eq!(submit(&queue, echo()).unwrap(), 102);
        let added = added.lock().unwrap();
        assert_eq!(added[0].spec.estimator_secs, Some(5));
        assert_eq!(added[0].env, Some(current_env()));
    }

    #[test]
    fn an_rtq_that_hangs_up_on_a_waiting_task_is_too_old_for_it() {
        for (act, too_old) in [
            (Act::HangUp, true),
            (Act::Answer(Response::Error("no room".into())), false),
        ] {
            let folder = Folder::new();
            let queue = folder.store();
            let mut act = Some(act);
            serve(&queue, CONFIG_VERSION, move |_| act.take().unwrap());
            let spec = Spec {
                after: Some(1),
                ..Spec::default()
            };
            let error = format!("{:#}", add(&queue, spec).unwrap_err());
            assert_eq!(
                error.contains("cannot make a task wait"),
                too_old,
                "{error}"
            );
        }
    }

    /// Listens to a fake that goes through `acts` and then keeps refusing, so
    /// that listening always ends. Returns the events up to "last".
    fn listen_to(acts: Vec<Act>) -> Result<Vec<String>> {
        let folder = Folder::new();
        let queue = folder.store();
        let mut acts = VecDeque::from(acts);
        serve(&queue, CONFIG_VERSION, move |_| {
            acts.pop_front()
                .unwrap_or_else(|| Act::Answer(Response::Error("done".into())))
        });
        // On a thread of its own, so that listening without an end fails the
        // test instead of hanging it.
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let listened = events(&queue, |event| {
                seen.push(event.to_string());
                event != "last"
            });
            let _ = done.send(listened.map(|_| seen));
        });
        ended
            .recv_timeout(Duration::from_secs(20))
            .expect("listening did not end")
    }

    fn refusals(count: usize) -> Vec<Act> {
        let mut acts: Vec<Act> = (0..count)
            .map(|_| Act::Answer(Response::Error("not now".into())))
            .collect();
        acts.push(Act::Events("last\n"));
        acts
    }

    #[test]
    fn events_are_whole_lines_that_are_not_empty() {
        let acts = vec![
            Act::Events("\none\n\ntwo\nhalf"),
            Act::Events("last\nafter\n"),
        ];
        assert_eq!(listen_to(acts).unwrap(), ["one", "two", "last"]);
    }

    #[test]
    fn an_rtq_that_refuses_to_send_events_is_asked_a_few_times() {
        assert_eq!(listen_to(refusals(3)).unwrap(), ["last"]);
        let error = listen_to(refusals(4)).unwrap_err();
        assert!(
            error.to_string().contains("does not send events"),
            "{error}"
        );
    }

    #[test]
    fn the_rest_of_a_chain_only_gets_back_what_it_has_lost() {
        let old = Spec {
            set_env: BTreeMap::from([
                ("PLAIN".to_string(), "a".to_string()),
                ("HUSH".to_string(), HIDDEN.to_string()),
            ]),
            ..Spec::default()
        };
        let given = SubmitOptions {
            env: vec!["PLAIN=x".into()],
            secret_env: vec!["HUSH=y".into()],
            env_file: Some("x.env".into()),
            ..nothing_given()
        };
        let rest = for_the_rest(&testing::task(1, State::Succeeded, old), &given);
        assert!(rest.env.is_empty());
        assert_eq!(rest.secret_env, ["HUSH=y"]);
        assert_eq!(rest.env_file, Some("x.env".into()));
    }

    #[test]
    fn a_chain_is_added_again_as_a_whole() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        let added = accepting(store);
        let first = task(1, State::Succeeded, None);
        let second = task(2, State::Queued, Some(1));
        store.save_task(&first).unwrap();
        store.save_task(&second).unwrap();

        let after = SubmitOptions {
            after: Some(9),
            ..nothing_given()
        };
        assert!(resubmit(store, &second, after).is_err());

        let done = resubmit(store, &second, nothing_given()).unwrap();
        // Only the one that had not ended was cancelled.
        assert_eq!(done.cancelled.len(), 1, "{:?}", done.cancelled);
        assert_eq!(done.chain, [(1, 101), (2, 102)]);
        assert_eq!(done.id, 102);
        assert_eq!(added.lock().unwrap()[1].spec.after, Some(101));
    }

    #[test]
    fn a_task_on_its_own_can_be_made_to_wait_when_added_again() {
        let folder = Folder::new();
        let queue = folder.store();
        accepting(&queue);
        let old = task(1, State::Succeeded, None);
        let after = SubmitOptions {
            after: Some(9),
            ..nothing_given()
        };
        let done = resubmit(&queue, &old, after).unwrap();
        assert_eq!((done.id, done.chain), (101, Vec::new()));
    }

    #[test]
    fn search_asks_the_running_queue_for_the_closest_tasks() {
        let folder = Folder::new();
        let queue = folder.store();
        // Only the running queue has these tasks.
        let tasks = [
            task(1, State::Succeeded, None),
            task(2, State::Succeeded, None),
        ];
        serve(&queue, CONFIG_VERSION, move |request| match request {
            Request::Search {
                typed,
                regex: true,
                limit: 2,
            } if typed == "^make" => Act::Answer(Response::Matches(vec![2, 1])),
            Request::Snapshot { id, more, .. } => {
                let asked: Vec<_> = id.into_iter().chain(more).collect();
                Act::Answer(Response::Snapshot(Box::new(snapshot_of(&tasks, &asked))))
            }
            _ => Act::HangUp,
        });
        let query = Query::new("^make", true).unwrap();
        assert_eq!(search(&queue, &query, 2).unwrap().1, [2, 1]);
    }

    #[test]
    fn search_reads_the_files_when_an_older_rtq_does_not_answer_search() {
        let folder = Folder::new();
        let queue = folder.store();
        let mut done = task(1, State::Succeeded, None);
        done.spec.command = vec!["make".into()];
        queue.save_task(&done).unwrap();
        serve(&queue, CONFIG_VERSION, move |request| match request {
            Request::Snapshot { id: Some(1), .. } => {
                let answer = snapshot_of(std::slice::from_ref(&done), &[1]);
                Act::Answer(Response::Snapshot(Box::new(answer)))
            }
            _ => Act::HangUp,
        });
        let query = Query::new("make", false).unwrap();
        assert_eq!(search(&queue, &query, 1).unwrap().1, [1]);
    }

    #[test]
    fn an_older_rtq_is_asked_for_each_further_task_by_itself() {
        let folder = Folder::new();
        let queue = folder.store();
        let tasks = [
            task(1, State::Succeeded, None),
            task(2, State::Succeeded, None),
        ];
        // It knows nothing of `more`.
        serve(&queue, CONFIG_VERSION, move |request| {
            let Request::Snapshot { id, .. } = request else {
                return Act::HangUp;
            };
            let asked: Vec<u64> = id.into_iter().collect();
            let answer = snapshot_of(&tasks, &asked);
            Act::Answer(Response::Snapshot(Box::new(answer)))
        });
        let got = snapshot(&queue, &[1, 2], 0).unwrap();
        let ids: Vec<u64> = got.finished.iter().map(|v: &View| v.id).collect();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn without_rtq_nothing_is_still_running() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        store.save_task(&task(1, State::Running, None)).unwrap();
        store.save_task(&task(2, State::Queued, None)).unwrap();
        let got = snapshot(store, &[], 5).unwrap();
        assert!(got.running.is_empty());
        let ids = |views: &[View]| -> Vec<u64> { views.iter().map(|v| v.id).collect() };
        assert_eq!((ids(&got.waiting), ids(&got.finished)), (vec![2], vec![1]));
    }

    #[test]
    fn cancelling_without_rtq_changes_the_file() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        store.save_task(&task(1, State::Queued, None)).unwrap();
        assert_eq!(cancel(store, 1).unwrap(), "task 1 removed from the queue");
        assert_eq!(store.load_task(1).unwrap().state(), State::Cancelled);
        assert_eq!(cancel(store, 1).unwrap(), "task 1 had already cancelled");
    }

    #[test]
    fn cancelling_while_rtq_runs_is_left_to_it() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        serve(store, CONFIG_VERSION, |_| {
            Act::Answer(Response::Cancelled("gone".into()))
        });
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        assert_eq!(cancel(store, 1).unwrap(), "gone");
    }

    #[test]
    fn stopping_returns_once_the_background_process_is_gone() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        serve(store, CONFIG_VERSION, |_| Act::Answer(Response::Ok));
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        let gone = Arc::new(AtomicBool::new(false));
        let going = gone.clone();
        let started = Instant::now();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            going.store(true, Ordering::SeqCst);
            drop(lock);
        });
        assert_eq!(stop(store, true, false, |_| {}).unwrap(), Stopped::Stopped);
        assert!(gone.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(5));
        holder.join().unwrap();
    }

    #[test]
    fn an_address_that_cannot_be_passed_on_is_an_error() {
        // No program can be given a NUL, so nothing is opened here.
        assert!(open_url("\0").is_err());
    }

    #[test]
    fn clearing_is_questioned_only_when_something_waits() {
        assert_eq!(clear_warning(0), None);
        assert_eq!(
            clear_warning(1).unwrap(),
            "1 task is waiting and will be removed. This cannot be undone."
        );
        assert!(clear_warning(2).unwrap().starts_with("2 tasks are waiting"));
    }

    /// What a background process answers with while `stopping` waits for task 7.
    fn waiting_queue(stopping: Option<Stopping>) -> Response {
        let tasks = [task(7, State::Running, None)];
        let mut snapshot = snapshot_of(&tasks, &[]);
        snapshot.stopping = stopping;
        Response::Snapshot(Box::new(snapshot))
    }

    /// Holds the lock of the background process, and lets go after a while, so
    /// that a stop which waits for it for ever fails instead of hanging.
    fn hold_lock(store: &Store) {
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            drop(lock);
        });
    }

    #[test]
    fn a_stop_that_is_taken_back_is_said_to_be() {
        for now in [None, Some(Stopping::Restart)] {
            let folder = Folder::new();
            let queue = folder.store();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let kept = asked.clone();
            serve(&queue, CONFIG_VERSION, move |request| match request {
                Request::Stop { .. } => Act::Answer(Response::Ok),
                Request::Snapshot { .. } => {
                    let mut asked = kept.lock().unwrap();
                    asked.push(Instant::now());
                    let then = if asked.len() < 3 {
                        Some(Stopping::Stop)
                    } else {
                        now
                    };
                    Act::Answer(waiting_queue(then))
                }
                _ => Act::HangUp,
            });
            hold_lock(&queue);
            let mut told = Vec::new();
            let stopped = stop(&queue, false, false, |ids| told.push(ids.to_vec()));
            assert_eq!(stopped.unwrap(), Stopped::TakenBack);
            assert_eq!(told, [[7]], "said once");
            // It does not ask all the time.
            let asked = asked.lock().unwrap();
            assert!(asked[2] - asked[0] >= ASK_EVERY, "{asked:?}");
        }
    }

    #[test]
    fn a_forced_stop_does_not_say_that_it_waits() {
        let folder = Folder::new();
        let queue = folder.store();
        let mut asked = 0;
        serve(&queue, CONFIG_VERSION, move |request| match request {
            Request::Stop { .. } => Act::Answer(Response::Ok),
            _ => {
                asked += 1;
                Act::Answer(waiting_queue((asked == 1).then_some(Stopping::Stop)))
            }
        });
        hold_lock(&queue);
        let mut told = 0;
        let stopped = stop(&queue, true, false, |_| told += 1);
        assert_eq!(stopped.unwrap(), Stopped::TakenBack);
        assert_eq!(told, 0);
    }

    #[test]
    fn a_stop_is_done_once_another_rtq_has_taken_over() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        serve_as(store, "new", CONFIG_VERSION, |_| {
            Act::Answer(waiting_queue(None))
        });
        let new = std::fs::read(store.daemon_file()).unwrap();
        let file = store.daemon_file();
        serve(store, CONFIG_VERSION, move |request| match request {
            Request::Stop { .. } => {
                std::fs::write(&file, &new).unwrap();
                Act::Answer(Response::Ok)
            }
            _ => Act::HangUp,
        });
        hold_lock(store);
        let started = Instant::now();
        assert_eq!(stop(store, false, false, |_| {}).unwrap(), Stopped::Stopped);
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn a_stop_waits_for_an_rtq_that_no_longer_answers_to_be_gone() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        let file = store.daemon_file();
        serve(store, CONFIG_VERSION, move |_| {
            std::fs::remove_file(&file).unwrap();
            Act::Answer(Response::Ok)
        });
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        let gone = Arc::new(AtomicBool::new(false));
        let going = gone.clone();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            going.store(true, Ordering::SeqCst);
            drop(lock);
        });
        assert_eq!(stop(store, true, false, |_| {}).unwrap(), Stopped::Stopped);
        assert!(gone.load(Ordering::SeqCst));
        holder.join().unwrap();
    }

    #[test]
    fn an_older_rtq_is_only_stopped_when_told_to_stop_at_once() {
        for (force, clear) in [(false, false), (false, true), (true, true), (true, false)] {
            let folder = Folder::new();
            let queue = folder.store();
            let asked = Arc::new(AtomicBool::new(false));
            let kept = asked.clone();
            serve(&queue, CONFIG_VERSION, move |request| match request {
                Request::Shutdown => {
                    kept.store(true, Ordering::SeqCst);
                    Act::Answer(Response::Ok)
                }
                _ => Act::HangUp,
            });
            let stopped = stop(&queue, force, clear, |_| {});
            let at_once = force && !clear;
            assert_eq!(asked.load(Ordering::SeqCst), at_once);
            match stopped {
                Ok(stopped) => assert!(at_once && stopped == Stopped::Stopped),
                Err(e) => assert!(format!("{e:#}").contains("rtq stop --force"), "{e:#}"),
            }
        }
    }

    #[test]
    fn clearing_without_a_background_process_removes_what_waits() {
        let folder = Folder::new();
        let queue = folder.store();
        let store = &queue;
        store.save_task(&task(1, State::Queued, None)).unwrap();
        store.save_task(&task(2, State::Succeeded, None)).unwrap();
        for (clear, left) in [(false, State::Queued), (true, State::Cancelled)] {
            assert_eq!(
                stop(store, false, clear, |_| {}).unwrap(),
                Stopped::NotRunning
            );
            assert_eq!(store.load_task(1).unwrap().state(), left);
        }
        assert_eq!(store.load_task(2).unwrap().state(), State::Succeeded);

        // Not while another is starting.
        let lock = File::create(store.daemon_lock()).unwrap();
        lock.lock().unwrap();
        assert!(stop(store, false, true, |_| {}).is_err());
    }

    #[test]
    fn only_a_stop_that_waits_is_taken_back() {
        for (stopping, expected) in [(None, false), (Some(Stopping::Stop), true)] {
            let folder = Folder::new();
            let queue = folder.store();
            assert!(!resume(&queue).unwrap());
            let asked = Arc::new(AtomicBool::new(false));
            let kept = asked.clone();
            serve(&queue, CONFIG_VERSION, move |request| match request {
                Request::Resume => {
                    kept.store(true, Ordering::SeqCst);
                    Act::Answer(Response::Ok)
                }
                _ => Act::Answer(waiting_queue(stopping)),
            });
            assert_eq!(resume(&queue).unwrap(), expected);
            assert_eq!(asked.load(Ordering::SeqCst), expected);
        }
    }

    #[test]
    fn a_position_counts_the_waiting_tasks_from_one() {
        let tasks = [
            task(1, State::Queued, None),
            task(2, State::Queued, None),
            task(3, State::Queued, None),
        ];
        let snapshot = snapshot_of(&tasks, &[]);
        for (place, view) in snapshot.waiting.iter().enumerate() {
            assert_eq!(position(&snapshot, view.id), Some(place + 1));
        }
        assert_eq!(snapshot.waiting.len(), 3);
        assert_eq!(position(&snapshot, 4), None);
    }
}

#[cfg(test)]
mod updates {
    use super::*;
    use crate::model::State;
    use crate::testing::{self, Folder};

    fn task(folder: &Folder, after: Option<u64>) -> Spec {
        Spec {
            cwd: folder.path().display().to_string(),
            after,
            ..testing::shell_spec("echo")
        }
    }

    #[test]
    fn during_an_update_the_files_take_the_tasks() {
        let folder = Folder::new();
        let store = folder.store();
        begin_update(&store).unwrap();
        assert!(updating(&store));
        // Nothing here may start a process: it would be the test program.
        let error = ensure_daemon(&store).unwrap_err().to_string();
        assert_eq!(error, update::NOT_STARTED);

        assert_eq!(add(&store, task(&folder, None)).unwrap(), 1);
        assert_eq!(add(&store, task(&folder, Some(1))).unwrap(), 2);
        let refused = add(&store, task(&folder, Some(7))).unwrap_err();
        assert_eq!(refused.to_string(), "there is no task 7 to wait for");
        let state = |id| store.load_task(id).unwrap().state();
        assert_eq!([state(1), state(2)], [State::Queued; 2]);
        cancel(&store, 1).unwrap();
        assert_eq!([state(1), state(2)], [State::Cancelled; 2]);
        // Added after what it waits for had ended.
        assert_eq!(add(&store, task(&folder, Some(1))).unwrap(), 3);
        assert_eq!(state(3), State::Cancelled);
        let log: String = std::fs::read_dir(store.log_dir())
            .unwrap()
            .filter_map(|file| std::fs::read_to_string(file.unwrap().path()).ok())
            .collect();
        assert!(log.contains("task 1 added during an update"), "{log}");

        let listened = events(&store, |_| true).unwrap();
        assert_eq!(listened, Listened::Updating);
        assert_eq!(
            stop(&store, false, false, |_| {}).unwrap(),
            Stopped::NotRunning
        );
        assert!(updating(&store));
        end_update(&store).unwrap();
        assert!(!updating(&store));
    }
}

#[cfg(test)]
mod properties {
    use crate::testing;
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::tests::{Last, asked_over_restarts};
    use super::*;

    proptest! {
        // Every case opens connections of its own.
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn any_number_of_restarts_leaves_the_queue_told(
            restarts in 0usize..5,
            last in select(vec![Last::Answers, Last::Ends, Last::HangsUp]),
        ) {
            asked_over_restarts(restarts, last);
        }
    }

    proptest! {
        #[test]
        fn changed_secrets_are_those_hidden_both_times_with_another_value(
            variables in proptest::collection::btree_map(
                "[A-C]{3}",
                (any::<bool>(), any::<bool>(), "[ab]", "[ab]"),
                0..8,
            ),
        ) {
            let mut old = testing::with_env(Spec::default(), BTreeMap::new());
            let mut new = old.clone();
            let mut expected = Vec::new();
            for (name, (hidden_before, hidden_after, before, after)) in variables {
                for (spec, hidden, value) in [
                    (&mut old, hidden_before, &before),
                    (&mut new, hidden_after, &after),
                ] {
                    let shown = if hidden { HIDDEN } else { value };
                    spec.spec.set_env.insert(name.clone(), shown.to_string());
                    spec.env.get_or_insert_default().insert(name.clone(), value.clone());
                }
                if hidden_before && hidden_after && before != after {
                    expected.push(name);
                }
            }
            prop_assert_eq!(changed_secrets(&old, &new), Some(expected));
        }
    }
}
