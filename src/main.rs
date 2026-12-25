//! `rtq`: heavy tasks take turns.

#![forbid(unsafe_code)]

mod client;
mod daemon;
mod ipc;
mod model;
mod platform;
mod project;
mod sched;
mod store;
mod tray;
mod web;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use client::{SubmitOptions, WaitOptions, exit};
use model::{Resource, State, parse_duration};
use store::Store;

#[derive(Parser)]
#[command(version, about = "Queue heavy tasks so they run one at a time")]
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
    /// What the task is heavy on
    #[arg(long, value_delimiter = ',')]
    needs: Vec<Resource>,
    /// Folder to run in (default: the current one)
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Run one command line through the shell instead of a program
    #[arg(long, conflicts_with = "command")]
    shell: Option<String>,
    /// Tasks with the same key share run time history (default: repository and command)
    #[arg(long)]
    key: Option<String>,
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
    /// Wait for a task that was added earlier
    Wait {
        id: u64,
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
    /// Open the web page
    Web {
        /// Print the address instead of opening it
        #[arg(long)]
        print: bool,
    },
    /// Start the background process (submitting a task also does)
    Start,
    /// Stop the background process and the running task
    Stop,
    /// Show the settings, or change one
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    #[command(hide = true)]
    Daemon {
        /// Keep the queue in the current folder
        #[arg(long)]
        here: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Set order, aging, web_port or external_lock
    Set { key: String, value: String },
}

fn options(task: TaskArgs) -> SubmitOptions {
    SubmitOptions {
        command: task.command,
        shell: task.shell,
        cwd: task.cwd,
        name: task.name,
        needs: task.needs,
        estimate_secs: task.estimate,
        key: task.key,
    }
}

fn wait_options(wait: WaitArgs) -> WaitOptions {
    WaitOptions {
        timeout_secs: wait.timeout,
        follow: wait.follow,
        tail: wait.tail,
    }
}

fn execute(command: Commands) -> Result<i32> {
    let store = Store::open()?;
    match command {
        Commands::Submit { task } => {
            println!("{}", client::submit(&store, options(task))?);
        }
        Commands::Run { task, wait } => {
            let id = client::submit(&store, options(task))?;
            // Said first, so the id is known even if the wait is cut off.
            eprintln!("rtq: added task {id} (`rtq wait {id}` resumes the wait)");
            return client::wait(&store, id, wait_options(wait));
        }
        Commands::Wait { id, wait } => return client::wait(&store, id, wait_options(wait)),
        Commands::Status { id, json } => {
            let snapshot = client::snapshot(&store, Some(id), 0)?;
            let Some(view) = snapshot.find(id) else {
                eprintln!("rtq: there is no task {id}");
                return Ok(exit::NO_SUCH_TASK);
            };
            if json {
                println!("{}", serde_json::to_string_pretty(view)?);
            } else {
                println!(
                    "task {id} {}",
                    client::describe(view, client::position(&snapshot, id))
                );
                println!("title:   {}", view.title);
                println!("command: {}", view.command);
                println!("folder:  {}", view.cwd);
                if let Some(branch) = &view.branch {
                    println!("branch:  {branch}");
                }
                println!("log:     {}", view.log);
            }
        }
        Commands::List { finished, json } => {
            let snapshot = client::snapshot(&store, None, finished)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
                return Ok(0);
            }
            if !snapshot.daemon_running {
                println!("rtq is not running.");
            }
            if snapshot.external_lock_busy {
                println!("The external lock is held by something outside rtq.");
            }
            if snapshot.running.is_empty() && snapshot.waiting.is_empty() {
                println!("Nothing is running or waiting.");
            }
            for view in snapshot.running.iter().chain(&snapshot.waiting) {
                let place = client::position(&snapshot, view.id);
                println!(
                    "#{:<4} {}  [{}]",
                    view.id,
                    client::describe(view, place),
                    view.title
                );
            }
            for view in snapshot
                .finished
                .iter()
                .filter(|v| v.state != State::Queued)
            {
                println!(
                    "#{:<4} {}  [{}]",
                    view.id,
                    client::describe(view, None),
                    view.title
                );
            }
        }
        Commands::Logs { id, tail } => {
            let path = store.log_path(id);
            if store.load_task(id).is_none() {
                eprintln!("rtq: there is no task {id}");
                return Ok(exit::NO_SUCH_TASK);
            }
            match tail {
                Some(lines) => println!("{}", client::tail(&path.display().to_string(), lines)),
                None => {
                    if let Ok(mut file) = std::fs::File::open(&path) {
                        std::io::copy(&mut file, &mut std::io::stdout().lock())?;
                    }
                }
            }
        }
        Commands::Cancel { ids } => {
            for id in ids {
                println!("{}", client::cancel(&store, id)?);
            }
        }
        Commands::Web { print } => {
            let url = client::web_url(&store)?;
            println!("{url}");
            if !print {
                tray::open_url(&url)?;
            }
        }
        Commands::Start => {
            client::ensure_daemon(&store)?;
            println!(
                "rtq is running; the queue page is {}",
                client::web_url(&store)?
            );
        }
        Commands::Stop => {
            if client::stop(&store)? {
                println!("rtq stopped");
            } else {
                println!("rtq was not running");
            }
        }
        Commands::Config { action } => {
            if let Some(ConfigAction::Set { key, value }) = action {
                store.set_config(&key, &value)?;
            }
            println!("# {}", store.config_file().display());
            for setting in store.config()?.settings() {
                println!("\n# {}", setting.description);
                for (value, meaning) in setting.choices {
                    println!("#   {value}: {meaning}");
                }
                if setting.needs_restart {
                    println!("# Takes effect when rtq restarts.");
                }
                // Printed as TOML, so the output is a valid config file.
                let value = match setting.kind {
                    "number" => setting.value,
                    _ => toml::Value::String(setting.value).to_string(),
                };
                println!("{} = {value}", setting.key);
            }
        }
        Commands::Daemon { here } => {
            let store = if here {
                Store::at(std::env::current_dir()?)?
            } else {
                store
            };
            daemon::run(store)?;
        }
    }
    Ok(0)
}

fn main() {
    let code = execute(Cli::parse().command).unwrap_or_else(|e| {
        eprintln!("rtq: {e:#}");
        exit::RTQ
    });
    std::process::exit(code);
}
