//! The command line: its arguments and what it prints.

// They panic when the reader has closed the pipe; `out` has what to use instead.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod out;
mod report;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::parser::ValueSource;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use rtq_core::client::{self, SubmitOptions};
use rtq_core::daemon;
use rtq_core::model::{HIDDEN, Priority, Resource, State, is_secret_name, parse_duration};
use rtq_core::store::{CONFIG_VERSION, Store};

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
    /// A program that prints how many seconds it will take; it gets the command
    /// as its arguments. A name without a folder is looked up on PATH
    #[arg(long, value_name = "PROGRAM", conflicts_with = "estimate")]
    estimator: Option<PathBuf>,
    /// An argument for the estimator, before the command (repeatable)
    #[arg(
        long,
        value_name = "ARG",
        requires = "estimator",
        allow_hyphen_values = true
    )]
    estimator_arg: Vec<String>,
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
    #[command(after_help = "Does not start rtq: while it is not running, this waits for it.")]
    Events,
    /// Open the web page
    Web {
        /// Print the address instead of opening it
        #[arg(long)]
        print: bool,
    },
    /// Start the background process (submitting a task also does)
    Start,
    /// Stop the background process and the running task
    Stop {
        /// Do not ask, even when tasks are running or waiting
        #[arg(short, long)]
        yes: bool,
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
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Set order, aging, web_port, web_refresh_secs, keep_logs_gb, keep_history, env_file or deny_file.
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
        estimator: task.estimator,
        estimator_args: task.estimator_arg,
        priority: task.priority.map(Priority::from),
        key: task.key,
        after: task.after,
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
        // One row for each variable, and for each argument, which may hold a
        // comma itself.
        if matches!(long, "env" | "secret-env") {
            given.extend(values.map(|v| (long.to_string(), shown(long, &v))));
        } else if long == "estimator-arg" {
            given.extend(values.map(|v| (long.to_string(), v.into_owned())));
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
            // Kept as it is, and not read as an option even when it looks
            // like one: `--` here does not end the options.
            Some("estimator-arg") => arg.into_owned(),
            Some(option) => shown(option, &arg),
            None if !options => arg.into_owned(),
            None => match arg.strip_prefix("--").and_then(|a| a.split_once('=')) {
                Some((option @ ("env" | "secret-env"), value)) => {
                    format!("--{option}={}", shown(option, value))
                }
                _ => {
                    pending = ["env", "secret-env", "estimator-arg"]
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

/// Asks before stopping when there are tasks. Returns the exit code when rtq
/// must not be stopped.
fn confirm_stop(store: &Store) -> Result<Option<i32>> {
    // Without a background process there is nothing to stop. Asked first, as
    // the queue on disk needs settings that may not be readable.
    if !client::is_running(store) {
        return Ok(None);
    }
    let snapshot = client::snapshot(store, None, 0)?;
    let lost = snapshot.lost_by_stopping();
    let warning = client::stop_warning(snapshot.running.len(), snapshot.waiting.len(), lost);
    let Some(warning) = warning else {
        return Ok(None);
    };
    let refused = "rtq: not stopped; `rtq stop --yes` stops anyway";
    let yes = ask(&warning, "Stop rtq anyway?", refused)?;
    Ok((!yes).then_some(exit::RTQ))
}

fn execute(command: Commands) -> Result<i32> {
    let store = Store::open()?;
    match command {
        Commands::Submit { task } => {
            say!("{}", client::submit(&store, options(task))?);
        }
        Commands::Run { task, wait } => {
            let id = client::submit(&store, options(task))?;
            // Said first, so the id is known even if the wait is cut off.
            tell!("rtq: added task {id} (`rtq wait {id}` resumes the wait)");
            return report::wait(&store, &[id], wait_options(wait));
        }
        Commands::Resubmit { id, task } => {
            let Some(old) = store.load_task(id) else {
                tell!("rtq: there is no task {id}");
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
            let snapshot = client::snapshot(&store, Some(id), 0)?;
            let Some(view) = snapshot.find(id) else {
                tell!("rtq: there is no task {id}");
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
            let snapshot = client::snapshot(&store, None, finished)?;
            if json {
                say!("{}", serde_json::to_string_pretty(&snapshot)?);
                return Ok(0);
            }
            if !snapshot.daemon_running {
                say!("rtq is not running.");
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
        Commands::Logs { id, tail } => {
            let path = store.log_path(id);
            if store.load_task(id).is_none() {
                tell!("rtq: there is no task {id}");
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
            client::events(&store, |event| {
                say!("{event}");
                !out::closed()
            })?;
        }
        Commands::Web { print } => {
            let url = client::web_url(&store)?;
            say!("{url}");
            if !print {
                client::open_url(&url)?;
            }
        }
        Commands::Start => {
            if client::is_running(&store) {
                return say_running(&store);
            }
            client::ensure_daemon(&store)?;
            say!(
                "rtq is running; the queue page is {}",
                client::web_url(&store)?
            );
        }
        Commands::Stop { yes } => {
            if !yes && let Some(code) = confirm_stop(&store)? {
                return Ok(code);
            }
            if client::stop(&store)? {
                say!("rtq stopped");
            } else {
                say!("rtq was not running");
            }
        }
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
        } => {
            if background {
                daemon::detached();
            }
            let started = daemon::run(
                store.clone(),
                take_over,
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
    fn an_argument_for_the_estimator_is_not_read_as_an_option_of_rtq() {
        let args = [
            "submit",
            "--estimator",
            "python",
            "--estimator-arg",
            "--",
            "--estimator-arg=--sizes=1,2",
            "--estimator-arg",
            "--env",
            "--secret-env",
            "DB=two",
            "--",
            "tool",
        ];
        assert_eq!(
            as_typed(args.into_iter().map(Into::into)),
            "rtq submit --estimator python --estimator-arg -- --estimator-arg=--sizes=1,2 \
             --estimator-arg --env --secret-env DB=**** -- tool"
        );
        let rows = given_options(["rtq"].into_iter().chain(args).map(Into::into)).unwrap();
        let rows: Vec<String> = rows.iter().map(|(n, v)| format!("{n} {v}")).collect();
        assert_eq!(
            rows,
            [
                "estimator python",
                "estimator-arg --",
                "estimator-arg --sizes=1,2",
                "estimator-arg --env",
                "secret-env DB=****",
            ]
        );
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
