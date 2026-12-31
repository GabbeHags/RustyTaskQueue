//! The command line: its arguments and what it prints.

// They panic when the reader has closed the pipe; `out` has what to use instead.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod out;
mod report;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::parser::ValueSource;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use rtq_core::Query;
use rtq_core::check;
use rtq_core::client::{self, Listened, Stopped, SubmitOptions};
use rtq_core::daemon;
use rtq_core::journal::Level;
use rtq_core::model::{
    HIDDEN, Priority, Resource, State, Stopping, is_secret_name, parse_duration,
};
use rtq_core::release::{self, GitHub};
use rtq_core::store::{CONFIG_VERSION, Store};
use rtq_core::upgrade::{self, Progress, Step, Updated};

use out::{say, tell};
use report::{WaitOptions, exit};

#[derive(Clone, Copy, ValueEnum)]
enum Need {
    Cpu,
    Gpu,
    Disk,
}

impl From<Need> for Resource {
    fn from(need: Need) -> Resource {
        match need {
            Need::Cpu => Resource::Cpu,
            Need::Gpu => Resource::Gpu,
            Need::Disk => Resource::Disk,
        }
    }
}
#[derive(Clone, Copy, ValueEnum)]
enum Urgency {
    Normal,
    Low,
}

impl From<Urgency> for Priority {
    fn from(urgency: Urgency) -> Priority {
        match urgency {
            Urgency::Normal => Priority::Normal,
            Urgency::Low => Priority::Low,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "rtq",
    version = rtq_core::VERSION,
    about = "Queue heavy tasks so they run one at a time"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args)]
struct TaskArgs {
    /// A short title, shown in the queue
    #[arg(long)]
    name: Option<String>,
    /// How long you think it will take, such as 45s, 5m or 1h30m
    #[arg(long, value_parser = parse_duration)]
    estimate: Option<u64>,
    /// A command line, run through the shell, that prints how many seconds the
    /// task will take; the task's command is in the variable RTQ_TASK_COMMAND
    #[arg(long, value_name = "LINE", conflicts_with = "estimate")]
    estimator_shell: Option<String>,
    /// What the task is heavy on
    #[arg(long, value_delimiter = ',')]
    needs: Vec<Need>,
    /// A low task starts only when no normal one is waiting
    #[arg(long)]
    priority: Option<Urgency>,
    /// Folder to run in (default: the current one)
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Run one command line through the shell instead of a program
    #[arg(long, conflicts_with = "command")]
    shell: Option<String>,
    /// Tasks with the same key share run time history (default: repository and command)
    #[arg(long)]
    key: Option<String>,
    /// Start only once this task has succeeded; if it does not, never run
    #[arg(long, value_name = "ID")]
    after: Option<u64>,
    /// Run the command this many times, go on after a failed run and count the
    /// runs that passed
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    repeat: Option<u32>,
    /// Add the variables of this file instead of those of `.rtq.env`
    #[arg(long, value_name = "PATH")]
    env_file: Option<PathBuf>,
    /// Set an environment variable for the command (repeatable)
    #[arg(long, value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// The same, and hide the value wherever rtq shows the task (repeatable)
    #[arg(long, value_name = "NAME=VALUE")]
    secret_env: Vec<String>,
    /// Refuse the command if it matches a pattern in this file
    #[arg(long, value_name = "PATH")]
    deny_file: Option<PathBuf>,
    /// Add the task even if the refusal file matches it
    #[arg(long)]
    force: bool,
    /// The program and its arguments
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct WaitArgs {
    /// Stop waiting after this long; the task keeps going
    #[arg(long, value_parser = parse_duration)]
    timeout: Option<u64>,
    /// Print the output while the task runs
    #[arg(long)]
    follow: bool,
    /// How many lines of output to print at the end
    #[arg(long, default_value_t = 20)]
    tail: usize,
}

#[derive(Subcommand)]
enum Commands {
    /// Add a task and print its id at once
    Submit {
        #[command(flatten)]
        task: TaskArgs,
    },
    /// Add a task and wait until it is done
    Run {
        #[command(flatten)]
        task: TaskArgs,
        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Add a task again with some options changed, cancelling it if it has not
    /// ended, and print the new id
    #[command(
        after_help = "Options left out, and the command, are the old task's. The new task \
                      joins the end of the queue. A task that waits for another, or is \
                      waited for, is added again with its whole chain; the options \
                      change only the task that is named."
    )]
    Resubmit {
        id: u64,
        #[command(flatten)]
        task: TaskArgs,
    },
    /// Wait for tasks that were added earlier
    #[command(
        after_help = "With several tasks and without --any, the exit code is 0 only if all \
                      succeeded, and else that of the first one given that did not."
    )]
    Wait {
        #[arg(required = true)]
        ids: Vec<u64>,
        /// Stop waiting when one of the tasks has finished, and exit as for that one
        #[arg(long)]
        any: bool,
        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Show one task
    Status {
        id: u64,
        #[arg(long)]
        json: bool,
    },
    /// Show what runs, what waits and what finished
    #[command(visible_alias = "queue")]
    List {
        /// How many finished tasks to include
        #[arg(long, default_value_t = 5)]
        finished: usize,
        #[arg(long)]
        json: bool,
    },
    /// Find tasks, finished ones too, by words that may be misspelled
    #[command(
        after_help = "A space between words means and, `+` means or, and `-` before a word \
                      leaves out the tasks that have it. Text in quotes has to be there as typed. \
                      With `--regex` all of it is one regular expression instead, in which \
                      these have their regex meaning. \
                      The closest matches come first. Put a word that starts with a dash after `--`."
    )]
    Search {
        /// What to look for
        #[arg(required = true)]
        words: Vec<String>,
        /// Read what is typed as one regular expression, in any case of letters
        #[arg(long)]
        regex: bool,
        /// The most tasks to show
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Print a task's output
    Logs {
        id: u64,
        /// Only the last lines
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Remove a waiting task, or stop a running one
    Cancel {
        #[arg(required = true)]
        ids: Vec<u64>,
    },
    /// Print a line of JSON for each thing that happens to the queue, until
    /// stopped
    #[command(
        after_help = "Does not start rtq: while it is not running, this waits for it, unless \
                      rtq is being updated."
    )]
    Events,
    /// Open the web page
    Web {
        /// Print the address instead of opening it
        #[arg(long)]
        print: bool,
    },
    /// Start the background process (submitting a task also does)
    Start {
        /// Say that the update is done or given up, which lets rtq start again
        #[arg(long)]
        end_update: bool,
    },
    /// Stop the background process once the running task has ended
    Stop {
        /// Stop at once: the running task is killed, and runs again first
        #[arg(long)]
        force: bool,
        /// Remove the waiting tasks, which cannot be undone
        #[arg(long)]
        clear: bool,
        /// Do not ask before --clear removes tasks
        #[arg(short, long)]
        yes: bool,
        /// Keep it stopped, for replacing the program: tasks are still added,
        /// and nothing starts rtq until `rtq start --end-update`
        #[arg(long)]
        for_update: bool,
    },
    /// Install a newer rtq once the running task has ended, and start it
    #[command(
        after_help = "Builds with cargo while the queue keeps running; a failed build changes \
                      nothing, and a new version that fails to start is undone. Waiting tasks \
                      stay, and new ones are taken meanwhile."
    )]
    Update {
        /// The newest code on main, released or not, instead of the latest
        /// release
        #[arg(long)]
        dev: bool,
    },
    /// List what rtq cannot read of its folder, without changing anything
    #[command(
        after_help = "Reads the settings, every task with its files and the run time history. \
                      Works while rtq is running. The exit code is 0 only if all can be read."
    )]
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Show the settings, or change one
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    #[command(hide = true)]
    Daemon {
        /// Started by another command: say and open nothing
        #[arg(long)]
        background: bool,
        /// Wait for the one that is running to end, to take its place
        #[arg(long)]
        take_over: bool,
        /// Started by an update: run nothing until it confirms this program
        #[arg(long)]
        unconfirmed: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Set order, aging, web_port, web_refresh_secs, web_log_mb, keep_logs_gb, keep_history, env_file or deny_file.
    /// web_port takes effect when rtq restarts
    Set {
        key: String,
        value: String,
        /// Do not ask, even when the change deletes logs or history
        #[arg(short, long)]
        yes: bool,
    },
}

fn options(task: TaskArgs) -> SubmitOptions {
    SubmitOptions {
        command: task.command,
        shell: task.shell,
        cwd: task.cwd,
        name: task.name,
        needs: task.needs.into_iter().map(Resource::from).collect(),
        estimate_secs: task.estimate,
        estimator_shell: task.estimator_shell,
        priority: task.priority.map(Priority::from),
        key: task.key,
        after: task.after,
        repeat: task.repeat,
        env_file: task.env_file,
        env: task.env,
        secret_env: task.secret_env,
        deny_file: task.deny_file,
        force: task.force,
        rtq_command: Some(as_typed(std::env::args_os().skip(1))),
        rtq_options: given_options(std::env::args_os()),
    }
}

/// A variable given with `--env` or `--secret-env`, as it may be shown and
/// saved: without its value when that is secret.
fn shown(option: &str, assignment: &str) -> String {
    let secret = option == "secret-env";
    match assignment.split_once('=') {
        Some((name, _)) if secret || is_secret_name(name) => format!("{name}={HIDDEN}"),
        // Without a name the whole text could be the secret.
        None if secret => HIDDEN.into(),
        _ => assignment.into(),
    }
}

/// The options written in an `rtq submit` or `rtq run` command, each with its
/// value as typed. Defaults are left out, and so is the program after `--`.
fn given_options(args: impl Iterator<Item = std::ffi::OsString>) -> Option<Vec<(String, String)>> {
    let command = Cli::command();
    let matches = command.clone().try_get_matches_from(args).ok()?;
    let (name, matches) = matches.subcommand()?;
    let options = command.find_subcommand(name)?.get_arguments();
    let mut given = Vec::new();
    for option in options {
        let Some(long) = option.get_long() else {
            continue;
        };
        let id = option.get_id().as_str();
        if matches.value_source(id) != Some(ValueSource::CommandLine) {
            continue;
        }
        if !option.get_action().takes_values() {
            given.push((long.to_string(), "yes".to_string()));
            continue;
        }
        let values = matches.get_raw(id)?.map(|v| v.to_string_lossy());
        // One row for each variable.
        if matches!(long, "env" | "secret-env") {
            given.extend(values.map(|v| (long.to_string(), shown(long, &v))));
        } else {
            given.push((long.to_string(), values.collect::<Vec<_>>().join(",")));
        }
    }
    Some(given)
}

/// The `rtq` command this process was started with. The shell has already taken
/// the quotes off the arguments, so they are put back where one needs them.
fn as_typed(args: impl Iterator<Item = std::ffi::OsString>) -> String {
    let mut line = String::from("rtq");
    // The option whose value comes next, when it is one that sets a variable.
    let mut pending = None;
    let mut options = true;
    for arg in args {
        let arg = arg.to_string_lossy();
        // After `--` everything belongs to the program.
        let arg = match pending.take() {
            Some(option) => shown(option, &arg),
            None if !options => arg.into_owned(),
            None => match arg.strip_prefix("--").and_then(|a| a.split_once('=')) {
                Some((option @ ("env" | "secret-env"), value)) => {
                    format!("--{option}={}", shown(option, value))
                }
                _ => {
                    pending = ["env", "secret-env"]
                        .into_iter()
                        .find(|option| arg.strip_prefix("--") == Some(*option));
                    options = arg != "--";
                    arg.into_owned()
                }
            },
        };
        let plain = !arg.is_empty()
            && !arg.contains(|c: char| c.is_whitespace() || "\"'&|<>^;()$`".contains(c));
        line.push(' ');
        if plain {
            line.push_str(&arg);
        } else {
            line.push('"');
            line.push_str(&arg.replace('"', "\\\""));
            line.push('"');
        }
    }
    line
}

fn wait_options(wait: WaitArgs) -> WaitOptions {
    WaitOptions {
        timeout_secs: wait.timeout,
        follow: wait.follow,
        tail: wait.tail,
        any: false,
    }
}

/// Says where the rtq that is already running is. It opens nothing: only
/// `rtq web` and the tray icon open the page.
fn say_running(store: &Store) -> Result<i32> {
    let url = client::web_url(store)?;
    say!("rtq is already running; the queue page is {url}");
    Ok(0)
}

/// Shows a warning and asks for a yes. Without a terminal there is nobody to
/// answer, such as when an agent runs it, and waiting would hang: then it prints
/// `refused` and the answer is no.
fn ask(warning: &str, question: &str, refused: &str) -> Result<bool> {
    tell!("{warning}");
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        tell!("{refused}");
        return Ok(false);
    }
    out::stderr(format_args!("{question} [y/N] "));
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Asks before `rtq stop --clear` removes waiting tasks. Returns the exit code
/// when nothing must change.
fn confirm_clear(store: &Store) -> Result<Option<i32>> {
    let snapshot = client::snapshot(store, &[], 0)?;
    let Some(warning) = client::clear_warning(snapshot.waiting.len()) else {
        return Ok(None);
    };
    let refused = "rtq: not stopped; `rtq stop --clear --yes` removes them and stops";
    let yes = ask(&warning, "Remove them and stop rtq?", refused)?;
    Ok((!yes).then_some(exit::RTQ))
}

/// What `rtq stop` says while it waits for the running task.
fn waiting_to_stop(ids: &[u64]) {
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    tell!(
        "rtq: stopping once task {} has ended; Ctrl+C leaves it so, `rtq stop --force` stops \
         at once and `rtq start` takes the stop back",
        ids.join(", ")
    );
}

/// What `submit`, `run` and `resubmit` say while rtq is being updated.
fn say_updating(store: &Store, ids: &[u64]) {
    if client::updating(store) {
        let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
        tell!(
            "rtq: rtq is being updated; task {} runs after the update",
            ids.join(", ")
        );
    }
}

/// The line `rtq update` prints as a step starts. A line each and never redrawn,
/// so that it reads the same in a terminal, a file and an agent's output.
fn say_step(step: Step, dev: bool) {
    let what = match step {
        Step::LookUp if dev => "Looking up the newest code on main",
        Step::LookUp => "Looking up the latest release",
        Step::Get if dev => "Building the new rtq",
        Step::Get => "Downloading the new rtq",
        Step::Check => "Checking that the new rtq can read the queue",
        Step::Stop => "Stopping rtq",
        Step::Try => "Trying the new rtq on a copy of the queue",
        Step::Install => "Installing the new rtq and starting it",
    };
    tell!("rtq: [{}/{}] {what}", step.number(), Step::COUNT);
}

/// What `rtq update` says while it waits for the running task.
fn waiting_to_update(ids: &[u64]) {
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    tell!(
        "rtq: updating once task {} has ended; to give the update up, press Ctrl+C and run \
         `rtq start --end-update`",
        ids.join(", ")
    );
}

fn update(store: &Store, dev: bool) -> Result<i32> {
    // Looked up first: without a release there is nothing to do.
    let version = rtq_core::VERSION;
    let asked = match dev {
        true => "the newest code on main",
        false => "the latest release",
    };
    let begun = format!("started by `rtq update`, from rtq {version} to {asked}");
    upgrade::note(store, Level::Info, &begun);
    say_step(Step::LookUp, dev);
    let release = match dev {
        true => None,
        false => Some(
            release::latest(&GitHub::new())
                .inspect_err(|e| upgrade::note_failure(store, version, e))?,
        ),
    };
    let tag = release.as_ref().map(|r| r.tag.clone());
    let (source, newest) = match release {
        None => (upgrade::Source::main(), "the newest on main".to_string()),
        Some(release) => {
            let newest = format!("the latest release, {}", release.tag);
            (upgrade::Source::release(release), newest)
        }
    };
    // Asked for before the program is moved aside, which changes the answer on
    // Linux.
    let installed = std::env::current_exe()?;
    if let Some(tag) = &tag {
        upgrade::note(store, Level::Info, &format!("the latest release is {tag}"));
    }
    let mut progress = |progress: Progress| match progress {
        Progress::Began(step) => say_step(step, dev),
        Progress::Waiting(ids) => waiting_to_update(ids),
    };
    let updated = upgrade::run(&source, store, &installed, version, &mut progress)?;
    match updated {
        Updated::AlreadyNewest => say!("rtq {version} is {newest}; it is running"),
        Updated::Installed(new) => {
            say!("rtq updated from {version} to {new}, {newest}; it is running")
        }
    }
    Ok(0)
}

/// Stops rtq for an update: it stays stopped until `rtq start --end-update`.
fn stop(store: &Store, force: bool, clear: bool, for_update: bool) -> Result<i32> {
    if for_update {
        client::begin_update(store)?;
        let begun = "by hand: stopping, to stay stopped until `rtq start --end-update`";
        upgrade::note(store, Level::Info, begun);
    }
    let stopped = client::stop(store, force, clear, waiting_to_stop);
    // Nothing is left to update around if it could not be asked to stop.
    if stopped.is_err() && for_update {
        client::end_update(store)?;
        let given_up = "by hand: given up, as rtq could not be stopped";
        upgrade::note(store, Level::Warning, given_up);
    }
    match stopped? {
        Stopped::Stopped => say!("rtq stopped"),
        Stopped::NotRunning => say!("rtq was not running"),
        Stopped::TakenBack => {
            tell!("rtq: not stopped; the stop was taken back");
            return Ok(exit::RTQ);
        }
    }
    if for_update {
        if !client::wait_for_others(store)? {
            tell!(
                "rtq: another rtq command is still running, so the program file may be \
                 locked until it ends"
            );
        }
        tell!("rtq: `rtq start --end-update` starts it once the update is done");
    }
    Ok(0)
}

/// `rtq check`. The folder is not opened, which would make it.
fn check_queue(json: bool) -> Result<i32> {
    let store = Store::find()?;
    let report = check::check(&store);
    let code = match report.problems.is_empty() {
        true => 0,
        false => exit::RTQ,
    };
    if json {
        say!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(code);
    }
    let home = store.home.display();
    for problem in &report.problems {
        say!("{problem}");
    }
    match report.problems.len() {
        0 => say!("rtq can read all of {home}"),
        1 => tell!("rtq: 1 thing in {home} cannot be read"),
        n => tell!("rtq: {n} things in {home} cannot be read"),
    }
    Ok(code)
}

fn execute(command: Commands) -> Result<i32> {
    if let Commands::Check { json } = command {
        return check_queue(json);
    }
    let store = Store::open()?;
    // Those that stop or start rtq are part of an update; the others are waited
    // for by it, as they run the program file.
    match command {
        Commands::Start { .. }
        | Commands::Stop { .. }
        | Commands::Update { .. }
        | Commands::Daemon { .. } => {}
        // Never closed, so that it is held until the process is gone.
        _ => std::mem::forget(client::in_use(&store)?),
    }
    match command {
        Commands::Submit { task } => {
            let id = client::submit(&store, options(task))?;
            say_updating(&store, &[id]);
            say!("{id}");
        }
        Commands::Run { task, wait } => {
            let id = client::submit(&store, options(task))?;
            // Said first, so the id is known even if the wait is cut off.
            tell!("rtq: added task {id} (`rtq wait {id}` resumes the wait)");
            say_updating(&store, &[id]);
            return report::wait(&store, &[id], wait_options(wait));
        }
        Commands::Resubmit { id, task } => {
            let Some(old) = store.load_task(id) else {
                tell!("rtq: {}", store.no_task(id));
                return Ok(exit::NO_SUCH_TASK);
            };
            let done = client::resubmit(&store, &old, options(task))?;
            // Kept off stdout, which holds only the new id, as for `submit`.
            for message in done.cancelled {
                tell!("rtq: {message}");
            }
            if !done.chain.is_empty() {
                let pairs: Vec<String> = done
                    .chain
                    .iter()
                    .map(|(old, new)| format!("{old} as {new}"))
                    .collect();
                tell!(
                    "rtq: task {id} is part of a chain, so all of it was added again: task {}",
                    pairs.join(", ")
                );
            }
            say_updating(&store, &[done.id]);
            say!("{}", done.id);
        }
        Commands::Wait { ids, any, wait } => {
            let options = WaitOptions {
                any,
                ..wait_options(wait)
            };
            return report::wait(&store, &ids, options);
        }
        Commands::Status { id, json } => {
            let snapshot = client::snapshot(&store, &[id], 0)?;
            let Some(view) = snapshot.find(id) else {
                tell!("rtq: {}", store.no_task(id));
                return Ok(exit::NO_SUCH_TASK);
            };
            if json {
                say!("{}", serde_json::to_string_pretty(view)?);
            } else {
                say!(
                    "task {id} {}",
                    report::describe(view, client::position(&snapshot, id))
                );
                say!("title:   {}", view.title);
                say!("command: {}", view.command);
                say!("folder:  {}", view.cwd);
                if let Some(branch) = &view.branch {
                    say!("branch:  {branch}");
                }
                if view.priority == Priority::Low {
                    say!("priority: low");
                }
                say!("log:     {}", view.log);
                for line in report::estimate_lines(view) {
                    say!("{line}");
                }
            }
        }
        Commands::List { finished, json } => {
            let snapshot = client::snapshot(&store, &[], finished)?;
            if json {
                say!("{}", serde_json::to_string_pretty(&snapshot)?);
                return Ok(0);
            }
            if !snapshot.daemon_running {
                say!("rtq is not running.");
            }
            let updating = client::updating(&store);
            if updating {
                say!("rtq is being updated; `rtq start --end-update` ends that.");
            }
            if let Some(stopping) = snapshot.stopping.filter(|_| !updating) {
                let then = match stopping {
                    Stopping::Stop => "stops",
                    Stopping::Restart => "restarts",
                };
                say!("rtq {then} once the running task has ended; `rtq start` takes that back.");
            }
            if snapshot.running.is_empty() && snapshot.waiting.is_empty() {
                say!("Nothing is running or waiting.");
            }
            for view in snapshot.running.iter().chain(&snapshot.waiting) {
                let place = client::position(&snapshot, view.id);
                say!("{}", report::list_line(view, place));
            }
            for view in snapshot
                .finished
                .iter()
                .filter(|v| v.state != State::Queued)
            {
                say!("{}", report::list_line(view, None));
            }
        }
        Commands::Search {
            words,
            regex,
            limit,
            json,
        } => {
            let typed = words.join(" ");
            let query = match Query::new(&typed, regex) {
                Ok(query) => query,
                Err(error) => bail!("{error}"),
            };
            let (snapshot, ids) = client::search(&store, &query, limit)?;
            let found = ids.iter().filter_map(|&id| snapshot.find(id));
            if json {
                say!(
                    "{}",
                    serde_json::to_string_pretty(&found.collect::<Vec<_>>())?
                );
                return Ok(0);
            }
            if ids.is_empty() {
                say!("No task matches {typed:?}.");
            }
            for view in found {
                let place = client::position(&snapshot, view.id);
                say!("{}", report::list_line(view, place));
            }
        }
        Commands::Logs { id, tail } => {
            let path = store.log_path(id);
            if store.load_task(id).is_none() {
                tell!("rtq: {}", store.no_task(id));
                return Ok(exit::NO_SUCH_TASK);
            }
            match tail {
                Some(lines) => say!("{}", report::tail(&path.display().to_string(), lines)),
                None => {
                    if let Ok(mut file) = std::fs::File::open(&path) {
                        out::copy(&mut file)?;
                    }
                }
            }
        }
        Commands::Cancel { ids } => {
            for id in ids {
                say!("{}", client::cancel(&store, id)?);
            }
        }
        Commands::Events => {
            // Kept off stdout, which holds only the events.
            if !client::is_running(&store) {
                tell!("rtq: not running; waiting for it");
            }
            let listened = client::events(&store, |event| {
                say!("{event}");
                !out::closed()
            })?;
            if listened == Listened::Updating {
                tell!(
                    "rtq: rtq is being updated, so this stops listening; run `rtq events` \
                     again after the update"
                );
                return Ok(exit::RTQ);
            }
        }
        Commands::Web { print } => {
            let url = client::web_url(&store)?;
            say!("{url}");
            if !print {
                client::open_url(&url)?;
            }
        }
        Commands::Start { end_update } => {
            if end_update {
                let was_updating = client::updating(&store);
                client::end_update(&store)?;
                if was_updating {
                    let ended = "ended by `rtq start --end-update`";
                    upgrade::note(&store, Level::Info, ended);
                }
            }
            if client::is_running(&store) {
                // A stop that waits for an update is not taken back by the way.
                if client::updating(&store) {
                    bail!(
                        "rtq is being updated and stops once the running task has ended; \
                         `rtq start --end-update` takes that back"
                    );
                }
                if client::resume(&store)? {
                    say!("rtq goes on; the stop was taken back");
                    return Ok(0);
                }
                return say_running(&store);
            }
            client::ensure_daemon(&store)?;
            say!(
                "rtq is running; the queue page is {}",
                client::web_url(&store)?
            );
        }
        Commands::Stop {
            force,
            clear,
            yes,
            for_update,
        } => {
            if clear
                && !force
                && !yes
                && let Some(code) = confirm_clear(&store)?
            {
                return Ok(code);
            }
            return stop(&store, force, clear, for_update);
        }
        Commands::Update { dev } => return update(&store, dev),
        Commands::Check { .. } => unreachable!("answered before the folder is opened"),
        Commands::Config { action } => {
            if let Some(ConfigAction::Set { key, value, yes }) = action {
                // Before any question about what the change would delete.
                client::check_config_writable(&store)?;
                if !yes && let Some(warning) = store.deletion_warning(&key, &value)? {
                    let refused = format!(
                        "rtq: not changed; `rtq config set {key} {value} --yes` changes it anyway"
                    );
                    if !ask(&warning, "Save this and delete them?", &refused)? {
                        return Ok(exit::RTQ);
                    }
                }
                client::set_config(&store, &key, &value)?;
            }
            // Read first, so that an unreadable file prints nothing.
            let settings = store.config()?.settings();
            say!("# {}", store.config_file().display());
            say!("\n# The version of this file's format. It is not a setting.");
            say!("version = {CONFIG_VERSION}");
            for setting in settings {
                say!("\n# {}", setting.description);
                for (value, meaning) in setting.choices {
                    say!("#   {value}: {meaning}");
                }
                if setting.needs_restart {
                    say!("# Takes effect when rtq restarts.");
                }
                // Printed as TOML, so the output is a valid config file.
                let value = match setting.kind {
                    "number" => setting.value,
                    _ => toml::Value::String(setting.value).to_string(),
                };
                say!("{} = {value}", setting.key);
            }
            // Last, so that it is seen after a change, and a comment, so that
            // the output stays a config file.
            let pending = client::restart_pending(&store)?;
            if !pending.is_empty() {
                say!(
                    "\n# Restart needed to apply: {}. Use Restart on the page (`rtq web`), \
                     or `rtq stop` and then `rtq start`.",
                    pending.join(", ")
                );
            }
        }
        Commands::Daemon {
            background,
            take_over,
            unconfirmed,
        } => {
            if background {
                daemon::detached();
            }
            let started = daemon::run(
                store.clone(),
                take_over,
                unconfirmed,
                rtq_web::start,
                |daemon, web_port| {
                    if std::env::var_os("RTQ_NO_TRAY").is_none() {
                        rtq_tray::run(daemon, web_port);
                    }
                },
            )?;
            // Only one runs at a time: a second one points to the first and ends.
            if !started && !background {
                return say_running(&store);
            }
        }
    }
    Ok(0)
}

/// Runs the command given on the command line and returns the exit code.
pub fn run() -> i32 {
    execute(Cli::parse().command).unwrap_or_else(|e| {
        tell!("rtq: {e:#}");
        exit::RTQ
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_is_shown_with_quotes_where_an_argument_needs_them() {
        let args = [
            "submit",
            "--name",
            "full build",
            "--shell",
            "echo \"a\" && b",
            "",
        ];
        assert_eq!(
            as_typed(args.into_iter().map(Into::into)),
            r#"rtq submit --name "full build" --shell "echo \"a\" && b" """#
        );
    }

    #[test]
    fn only_the_options_that_were_given_are_listed() {
        let list = |args: &[&str]| given_options(args.iter().map(Into::into)).unwrap();
        let args = [
            "rtq",
            "run",
            "--estimate",
            "4m",
            "--needs",
            "cpu,disk",
            "--follow",
            "--timeout=9m",
            "--",
            "cargo",
            "--release",
        ];
        let expected = [
            ("estimate", "4m"),
            ("needs", "cpu,disk"),
            ("timeout", "9m"),
            ("follow", "yes"),
        ];
        assert_eq!(
            list(&args),
            expected.map(|(name, value)| (name.to_string(), value.to_string()))
        );
        assert_eq!(list(&["rtq", "submit", "--", "cargo"]), []);
    }

    #[test]
    fn secret_values_are_left_out_of_what_is_shown() {
        let args = [
            "run",
            "--env",
            "RUST_LOG=debug",
            "--env=API_TOKEN=one",
            "--secret-env",
            "DB=two",
            "--secret-env=OTHER=three",
            "--",
            "tool",
            "--env",
            "PASS=kept",
        ];
        assert_eq!(
            as_typed(args.into_iter().map(Into::into)),
            "rtq run --env RUST_LOG=debug --env=API_TOKEN=**** --secret-env DB=**** \
             --secret-env=OTHER=**** -- tool --env PASS=kept"
        );
        let rows = given_options(["rtq"].into_iter().chain(args).map(Into::into)).unwrap();
        let rows: Vec<String> = rows.iter().map(|(n, v)| format!("{n} {v}")).collect();
        assert_eq!(
            rows,
            [
                "env RUST_LOG=debug",
                "env API_TOKEN=****",
                "secret-env DB=****",
                "secret-env OTHER=****",
            ]
        );
    }
}
