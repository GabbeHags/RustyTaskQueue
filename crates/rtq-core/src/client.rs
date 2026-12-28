//! What a front end does with the queue: talk to the background process, or
//! read the files when it is not running.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::daemon;
use crate::deny::{self, Refusal};
use crate::envfile::{self, Change};
use crate::estimator;
use crate::ipc::{self, Request, Response};
use crate::lookup::{self, FileCopy};
use crate::model::{HIDDEN, Priority, Resource, Spec, State, Task, is_secret_name, now_ms};
use crate::project;
use crate::sched::{self, Snapshot};
use crate::store::{CONFIG_VERSION, DaemonInfo, Store};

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
/// The refusal file that is looked for from the task's folder upwards.
const DENY_FILE: &str = ".rtq-deny";

pub struct SubmitOptions {
    pub command: Vec<String>,
    pub shell: Option<String>,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub needs: Vec<Resource>,
    pub estimate_secs: Option<u64>,
    /// A program to ask how long the task will take, instead of `estimate_secs`.
    pub estimator: Option<PathBuf>,
    /// Arguments the estimator gets before the task's command.
    pub estimator_args: Vec<String>,
    /// Normal for a new task when not given.
    pub priority: Option<Priority>,
    pub key: Option<String>,
    /// The task that must succeed before this one starts.
    pub after: Option<u64>,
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
    let separator = if cfg!(windows) { ';' } else { ':' };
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
    // The arguments belong to the estimator, and go where it goes.
    let (estimate_secs, estimator, estimator_args) =
        if given.estimate_secs.is_some() || given.estimator.is_some() {
            (given.estimate_secs, given.estimator, given.estimator_args)
        } else {
            (
                old.estimate_secs,
                old.estimator.as_ref().map(PathBuf::from),
                old.estimator_args.clone(),
            )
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
        estimator,
        estimator_args,
        priority: given.priority.or(Some(old.priority)),
        after: given.after.or(old.after),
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
fn old_env(old: &Spec, kept: Option<FileCopy>, given: &SubmitOptions) -> Result<Env> {
    // Only a file that is named now: one that would be found was either read for
    // the old task, or came after it.
    let file = match &given.env_file {
        Some(path) => lookup::find(Some(path), Path::new(""), ENV_FILE, "")?,
        None => None,
    };
    if let Some(all) = &old.env {
        let mut env = Env {
            all: all.clone(),
            set: old.set_env.clone(),
            prepended: old.prepended.clone(),
            file: kept,
        };
        add_file(&mut env, file)?;
        return Ok(env);
    }
    // The task has finished, so only what was given and may be shown is left.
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
fn changed_secrets(old: &Spec, new: &Spec) -> Option<Vec<String>> {
    let (before, after) = (old.env.as_ref()?, new.env.as_ref()?);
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

/// Whether it is only a name, to look up on `PATH`, with no folder in it.
fn is_bare_name(program: &Path) -> bool {
    program.file_name() == Some(program.as_os_str())
}

/// The estimator as it is kept. A bare name is left to be looked up on the
/// task's `PATH`; a path is from where the person is, like the other files they
/// name.
fn estimator_program(given: PathBuf) -> Result<String> {
    let program = if is_bare_name(&given) {
        given
    } else {
        std::path::absolute(&given)?
    };
    program
        .into_os_string()
        .into_string()
        .map_err(|program| anyhow!("{} is not UTF-8", program.to_string_lossy()))
}

/// `environment` gives the task's variables, before `--env` and `--secret-env`,
/// for the folder it will run in. `deny_setting` is the setting `deny_file`.
fn build_spec(
    options: SubmitOptions,
    deny_setting: &str,
    environment: impl FnOnce(&Path) -> Result<Env>,
) -> Result<Spec> {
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
    Ok(Spec {
        command,
        shell,
        cwd: cwd.display().to_string(),
        name: options.name,
        needs: options.needs,
        estimate_secs: options.estimate_secs,
        estimator: options.estimator.map(estimator_program).transpose()?,
        estimator_args: options.estimator_args,
        estimator_secs: None,
        priority: options.priority.unwrap_or_default(),
        key,
        worktree: project.worktree.map(|p| p.display().to_string()),
        branch: project.branch,
        env: Some(env.all),
        set_env: env.set,
        prepended: env.prepended,
        env_names: Vec::new(),
        rtq_command: options.rtq_command,
        rtq_options: options.rtq_options,
        resubmit_of: None,
        changed_secrets: None,
        after: options.after,
        env_file: env.file,
        refusal,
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

/// Whether two names are of the same variable. Windows does not tell upper and
/// lower case apart in these.
fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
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
fn ask_estimator(spec: &mut Spec) {
    let (Some(file), Some(env)) = (&spec.estimator, &spec.env) else {
        return;
    };
    let file = Path::new(file);
    // Not `eprintln!`, which panics when nobody reads it.
    let warn = |text: String| {
        let _ = writeln!(std::io::stderr(), "rtq: {text}");
    };
    let waiting = |passed: Duration| {
        warn(format!(
            "still waiting for the estimate from {} after {} seconds",
            file.display(),
            passed.as_secs()
        ));
    };
    let asked = if is_bare_name(file) {
        which::which_in(file, spec.search_path(), &spec.cwd)
            .context("cannot find the program on PATH")
    } else {
        Ok(file.to_path_buf())
    }
    .and_then(|program| {
        estimator::ask(
            &program,
            &spec.estimator_args,
            &spec.command,
            Path::new(&spec.cwd),
            env,
            estimator::warnings(),
            waiting,
        )
    });
    match asked {
        Ok(secs) => spec.estimator_secs = secs,
        Err(e) => warn(format!("no estimate from {}: {e:#}", file.display())),
    }
}

fn add(store: &Store, mut spec: Spec) -> Result<u64> {
    // Here, so that a resubmitted task is asked about after the old one is
    // cancelled, and sees what that left behind.
    ask_estimator(&mut spec);
    let info = ensure_daemon(store)?;
    let answer = match spec.after {
        None => ipc::call(&info, Request::Submit(Box::new(spec))),
        Some(_) => ipc::call(&info, Request::SubmitAfter(Box::new(spec))).map_err(|e| {
            // An older one drops the request without a word.
            if e.to_string() == ipc::CLOSED {
                e.context(
                    "the running rtq cannot make a task wait for another; an older version \
                     needs `rtq stop` and `rtq start`",
                )
            } else {
                e
            }
        }),
    };
    match answer? {
        Response::Submitted(id) => Ok(id),
        _ => bail!("unexpected answer from the background process"),
    }
}

/// Calls `each` with every event as a line of JSON, until it returns false.
/// While rtq is not running this waits for it, without starting it, and goes
/// on after a restart.
pub fn events(store: &Store, mut each: impl FnMut(&str) -> bool) -> Result<()> {
    // Since when there has been no rtq to listen to.
    let mut waiting_since = None;
    let mut refused = 0;
    loop {
        let Some(info) = running_daemon(store) else {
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
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line.ends_with('\n') {
            let event = line.trim_end();
            if !event.is_empty() && !each(event) {
                return Ok(());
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
fn for_the_rest(old: &Spec, given: &SubmitOptions) -> SubmitOptions {
    // Only a finished task has lost its hidden values.
    let lost: Vec<&String> = match old.env {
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
        estimator: None,
        estimator_args: Vec::new(),
        priority: None,
        key: None,
        after: None,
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
    let prepare = |task: &Task, options: SubmitOptions| -> Result<Spec> {
        let options = inherit(options, &task.spec);
        let env = old_env(&task.spec, store.load_env_file(task.id), &options)?;
        let mut spec = build_spec(options, &deny_file, |_| Ok(env))?;
        spec.resubmit_of = Some(task.id);
        // Now or never: cancelling the old task removes its values.
        spec.changed_secrets = changed_secrets(&task.spec, &spec);
        Ok(spec)
    };
    let mut specs = BTreeMap::new();
    for task in chain.iter().filter(|t| t.id != old.id) {
        let spec = prepare(task, for_the_rest(&task.spec, &given))
            .with_context(|| format!("cannot add task {} of the chain again", task.id))?;
        specs.insert(task.id, spec);
    }
    specs.insert(old.id, prepare(old, given)?);

    // Before the new ones are added: without a background process, adding starts
    // the queue, which would start an old task. Those that wait go first, so
    // each is cancelled by name.
    let mut cancelled = Vec::new();
    for task in chain.iter().rev().filter(|t| !t.state.is_finished()) {
        cancelled.push(cancel(store, task.id)?);
    }
    let mut ids: BTreeMap<u64, u64> = BTreeMap::new();
    for task in &chain {
        let Some(mut spec) = specs.remove(&task.id) else {
            continue;
        };
        if let Some(after) = task.spec.after {
            spec.after = ids.get(&after).copied();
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
    let config = store.config()?;
    Ok(sched::snapshot(
        &tasks, &history, &config, log_of, now, finished, id,
    ))
}

pub fn cancel(store: &Store, id: u64) -> Result<String> {
    // Starting the background process just to cancel would start the queue.
    // Holding its lock keeps it from starting while the file changes.
    let lock = File::create(store.daemon_lock())?;
    if lock.try_lock().is_ok() {
        let mut tasks: BTreeMap<u64, Task> =
            store.load_tasks().into_iter().map(|t| (t.id, t)).collect();
        let task = tasks
            .get_mut(&id)
            .with_context(|| format!("there is no task {id}"))?;
        if task.state != State::Queued {
            return Ok(format!("task {id} is not waiting or running"));
        }
        task.state = State::Cancelled;
        task.finished_ms = Some(now_ms());
        task.spec.forget_env();
        store.save_task(task)?;
        let ended = daemon::end_blocked(&mut tasks);
        for id in &ended {
            store.save_task(&tasks[id])?;
        }
        return Ok(daemon::removed(id, &ended));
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
/// `lost` of the waiting tasks wait for a running one, directly or through
/// others, and so will not run.
pub fn stop_warning(running: usize, waiting: usize, lost: usize) -> Option<String> {
    warning(
        running,
        waiting,
        lost,
        "will stay queued until rtq starts again",
    )
}

/// The same, for stopping and starting again at once.
pub fn restart_warning(running: usize, waiting: usize, lost: usize) -> Option<String> {
    warning(
        running,
        waiting,
        lost,
        "will stay queued and run after the restart",
    )
}

fn warning(running: usize, waiting: usize, lost: usize, then: &str) -> Option<String> {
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
    let stay = waiting.saturating_sub(lost);
    if stay > 0 {
        lines.push(format!("{stay} {} waiting and {then}.", plural(stay)));
    }
    if lost > 0 {
        lines.push(format!(
            "{lost} {} waiting for a running one and will not run.",
            plural(lost)
        ));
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
    use super::{
        BTreeMap, Env, FileCopy, HIDDEN, Priority, Resource, Spec, SubmitOptions, add_variable,
        build_spec, inherit, old_env, prepend, project, set_variable, stop_warning,
    };

    fn nothing_given() -> SubmitOptions {
        SubmitOptions {
            command: Vec::new(),
            shell: None,
            cwd: None,
            name: None,
            needs: Vec::new(),
            estimate_secs: None,
            estimator: None,
            estimator_args: Vec::new(),
            priority: None,
            key: None,
            after: None,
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
        let old = Spec {
            set_env: BTreeMap::from([
                ("RTQ_TEST_PLAIN".to_string(), "a".to_string()),
                ("RTQ_TEST_HUSH".to_string(), HIDDEN.to_string()),
            ]),
            ..Spec::default()
        };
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
        let old = Spec {
            env: Some(BTreeMap::new()),
            ..Spec::default()
        };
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
            spec.env_file.unwrap().text,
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

    #[test]
    fn stopping_is_only_questioned_when_there_are_tasks() {
        assert_eq!(stop_warning(0, 0, 0), None);
        assert_eq!(
            stop_warning(1, 0, 0).unwrap(),
            "1 task is running and will be stopped."
        );
        assert_eq!(
            stop_warning(0, 2, 0).unwrap(),
            "2 tasks are waiting and will stay queued until rtq starts again."
        );
        assert_eq!(stop_warning(1, 1, 0).unwrap().lines().count(), 2);
        assert_eq!(
            stop_warning(1, 1, 1).unwrap(),
            "1 task is running and will be stopped.\n\
             1 task is waiting for a running one and will not run."
        );
    }
}
