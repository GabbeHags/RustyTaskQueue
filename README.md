# Rusty Task Queue (`rtq`)

[![CI on main](https://github.com/GabbeHags/RustyTaskQueue/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/GabbeHags/RustyTaskQueue/actions/workflows/ci.yml?query=branch%3Amain)

When several AI agents work in different worktrees, they tend to start builds,
test suites and benchmarks at the same time, and everything gets slower and the
measurements get noisy. `rtq` makes heavy tasks take turns, and shows what runs,
what waits and how long it is expected to take.

Windows and Linux are supported, and Windows comes first. macOS is not tested.
The tray icon is Windows only.

The [user guide](docs/guide.md) describes everything you need to use it.

## Install

```powershell
cargo install --path .
```

`rtq update` then installs the latest release, and `rtq update --dev` the newest
code on `main`, once the running task has ended; see
[updating](docs/guide.md#updating-rtq).

[Installing](docs/install.md) has the requirements and each step of building and
updating.

## Use

```powershell
rtq submit --name "build libs" --estimate 4m --needs cpu -- cmake --build build --target libs
rtq wait 1
rtq run -- cargo test
rtq list
```

`submit` prints a task id and returns at once. `run` is `submit` followed by
`wait`. The task keeps going if the command that waits for it is closed, and
`rtq wait <id>` picks it up again.

| Command | What it does |
| --- | --- |
| `rtq submit [options] -- <program> [args]` | Add a task, print its id |
| `rtq run [options] -- <program> [args]` | Add a task and wait for it |
| `rtq resubmit <id> [options]` | Add a task again with some options changed |
| `rtq wait <id>... [--any] [--timeout 9m] [--follow]` | Wait for tasks: all of them, or with `--any` the first to finish |
| `rtq status <id> [--json]` | Where one task stands |
| `rtq list [--json]` | Running, waiting and recently finished tasks |
| `rtq search <words> [--regex] [--limit 20] [--json]` | Find tasks, finished ones too; see [searching](#searching) |
| `rtq logs <id> [--tail 50]` | A task's output |
| `rtq cancel <id>...` | Remove a waiting task or stop a running one |
| `rtq web` | Open the queue page |
| `rtq start [--end-update]` | Start the background process |
| `rtq stop [--force] [--clear] [--yes] [--for-update]` | Stop the background process once the running task has ended |
| `rtq check [--json]` | List what rtq cannot read of its folder; see [checking](docs/guide.md#checking-the-queue-folder) |
| `rtq update [--dev]` | Install the latest release, or the newest code on `main`, once the running task has ended |
| `rtq config [set <key> <value>]` | Show or change settings |

Options for `submit` and `run`:

| Option | Meaning |
| --- | --- |
| `--name` | A short title for the queue |
| `--estimate 5m` | Your guess of the run time |
| `--estimator-shell "<line>"` | A command line that prints the run time in seconds, instead of `--estimate`; see [asking a program](docs/guide.md#asking-a-program-for-the-estimate) |
| `--needs cpu,gpu,disk` | What the task is heavy on. Shown now; separate locks may use it later |
| `--priority low` | Start it only when no normal task is waiting |
| `--cwd <dir>` | Folder to run in |
| `--shell "<line>"` | Run a command line through `cmd` (or `sh`) instead of a program |
| `--key <text>` | Tasks with the same key share run time history |
| `--after <id>` | Start only once that task has succeeded; see [tasks that wait](docs/guide.md#tasks-that-wait-for-another) |
| `--env-file <path>` | Add the variables of a file of `NAME=VALUE` lines |
| `--env NAME=VALUE` | Set an environment variable for the command (repeatable) |
| `--secret-env NAME=VALUE` | The same, and hide the value (repeatable) |
| `--deny-file <path>` | Refuse the command if it matches a pattern in this file |
| `--force` | Add the task even if it is refused |

A task runs in the folder and with the environment it was submitted from.
Variables in a `.rtq.env` file in that folder or above are added to it, and a
`prepend PATH=tools` line there puts a folder in front of `PATH`; see
[env files](docs/guide.md#env-files). A
script is read when its task starts, not when it is submitted, so do not reuse a
temporary script's file name for another task. The web page shows that script and
the scripts it calls as a graph, with how far the task has got through them and
the programs they run; select a box to read a script. Copies of them are kept
with the task. A line of commands joined with `&&` has
a graph with a box for each command.
It also shows
[the tree of processes](docs/guide.md#the-processes-of-a-task) that the task
started, and graphs of
[the CPU, memory, GPU and VRAM it used](docs/guide.md#what-a-task-used).

A command that matches a pattern in a `.rtq-deny` file, in the task's folder or
above, is refused; see [refusing commands](docs/guide.md#refusing-commands).

### Searching

`rtq search` and the search box on the queue page look through every task that is
kept, for example `rtq search relese` for a `cargo build --release`. Both read
what is typed the same way:

| Typed | Meaning |
| --- | --- |
| `cargo test` | and: both words |
| `build + docs` | or: either word, with or without spaces around the `+` |
| `cargo -test` | not: `cargo`, leaving out the tasks that have `test` |
| `"cargo build"` | exactly this text, with no typos |

Not binds before and, and and before or: `a b + c` is `(a and b) or c`, and
`a + b -c` is `a or (b and not c)`. Quoted text counts as one word, so it works
with all three: `"cargo build" + "cargo test"`, `-"cargo build"`. To search for
text that starts with `-` or has a `+` in it, quote it, as in `"--release"` or
`"c++"`. There are no parentheses.

`-` leaves out only what has the word as typed, without typos, and a `-` with a
space after it does nothing. On the command line, put `--` before a word that
starts with `-`, as in `rtq search cargo -- -test`, and quote as your shell
needs for the quotes to reach `rtq`.

For a regular expression, use `rtq search --regex` or turn on the `.*` toggle in
the search box. All that is typed is then one expression in
[the syntax of Rust's regex crate](https://docs.rs/regex/latest/regex/#syntax),
so spaces, `+`, `-` and quotes mean what they mean there, and there are no typos.
The case of letters does not matter. An expression is looked for in one thing
about a task at a time, and `^` and `$` are also the start and end of a line of a
script or env file. As the shell reads some of the same characters, quote it:
`rtq search --regex "cargo (test|clippy)"`. The page keeps the toggle over a
reload only while there is text in the box.

A word is looked for in all that is known about a task:

- its number (`12` or `#12`), name, command, folder, branch and worktree
- its state, such as `succeeded` or `failed`, exit code and note
- when it was added, started and finished, as `2026-12-29 14:30:00` in local
  time: any part finds it, such as `12-29`, `2026-12` or `14:30`
- the variables set for it with `--env`, `--secret-env` or an env file, by name
  or value, and the names of the others it got, typed in full (`CARGO_HOME`)
- the `rtq` command and options that added it, what it needs, its priority, key,
  estimates and how long it waited and ran, and the tasks it waits for or was
  resubmitted from
- the text of its env file and scripts, as they are kept

A hidden value is never found. Nor are the values of inherited variables, the
logs, or the record of its processes and of what it used.

The case of letters does not matter. In what the queue view shows of a task (its
number, name, command, folder, branch, needs, state, exit code, note and low
priority) a longer word that is not quoted may be misspelled: one typo from three letters on, two
from nine, and in a word of three or four letters only against a whole word. A
typo is a letter left out, added or wrong, or two that have changed places.
Everything else, and every number, date and time, has to be typed right.

The tasks with the most matches come first. Every place where a searched word is
found is a match, and an exact one is without a typo. Tasks are ordered by these,
where a later one only matters when the earlier ones are equal:

1. exact matches in what the queue view shows of the task
2. all matches there
3. exact matches in the whole task
4. all matches in the whole task

Tasks that are equal on all four come newest first. A word left out with `-` is
no match, so the tasks found only by what they lack come last. All matches of a
regular expression are exact, and at most 100 are counted in one text.

### Exit codes of `run` and `wait`

| Code | Meaning |
| --- | --- |
| 0 | The task succeeded |
| other | The task's own exit code |
| 121 | `rtq` could not do it, or is not running |
| 124 | `--timeout` passed, or the reader of the output went away. The task is still queued or running |
| 125 | The task was cancelled or interrupted |
| 127 | There is no task with that id |

When `wait` is given several tasks without `--any`, it exits 0 only if all
succeeded, and else with the code of the first one given that did not.

A reader that takes only the start of the output, such as `head`, is fine: `rtq`
drops the rest and says nothing about it.

## Tell your agents

Add this to your agent's instruction file, for example `AGENTS.md`:

```markdown
## Heavy tasks go through rtq

Run builds, test suites, benchmarks and game or A/B runs through `rtq`, never
directly, so they take turns across all agents and worktrees.

- `rtq run --name "<short title>" --estimate <time> --timeout 2m -- <program> <args>`
- Exit code 124 means it is not finished. Run `rtq wait <id> --timeout 2m` again.
  Do not submit it a second time.
- If you can run commands in the background, the wait can run there.
- `--estimate` is optional. Leave it out when you have no idea.
- When a script has a temporary name, add `--key <stable name>`.
- Do not queue a task from inside another task: it would wait for itself.
```

## Order and time estimates

Only one task runs at a time. The setting `order` decides which is next:

- `shortest` (default): shortest expected time first. Every second a task waits
  counts against its expected time (`aging`), so long tasks do get their turn.
- `fifo`: first in, first out.

A task added with `--priority low` starts only when no normal task is waiting,
in either order. Waiting does not raise it, so it can wait for as long as normal
tasks keep arriving.

The expected time is `--estimate` if given, else what the `--estimator-shell` line
printed, else what the task's [scripts add up to](docs/guide.md#time-estimates),
else the median of the last five successful runs with the same key, else
unknown. Unknown tasks rank in the middle.
By default the key is the repository, the folder inside it and the command, so
all worktrees of a repository share history.

A task that runs longer than expected is marked late. Nothing is stopped for you.

## The queue page and tray icon

The background process starts with the first task. Only one runs at a time:
starting `rtq` again says that it is running, gives the page's address and ends.
The page is opened only when you ask, with `rtq web` or from the tray icon. On Windows it puts an icon in
the tray: double-click it to open the queue page, or use the menu to exit.

`Exit` and `rtq stop` let the running task finish, start no other, and keep the
waiting ones for the next time `rtq` starts. `rtq stop --force` stops at once and
runs the killed task again first; `rtq stop --clear` removes the waiting tasks,
after a yes. See
[Stopping](docs/guide.md#stopping-restarting-and-crashes).

The page is at <http://127.0.0.1:7878/>. It shows the queue, every finished task
with its full output, lets you [search](#searching) them, and lets you change every setting below (on its own tab). Click a
task to see its details, the `rtq` command that added it and its log; it cannot add, cancel
or reorder tasks. Its `Stop` and `Restart` buttons act on `rtq` itself, once the running
task has ended. It is not reachable from other computers, and other websites
cannot send it changes.

The page updates as soon as something happens to a task. Other programs can follow
the same events with `rtq events`, one line of JSON for each. See
[Events](docs/guide.md#events).

## Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `order` | `shortest` | `shortest` or `fifo` |
| `aging` | `1.0` | Keeps long tasks from waiting forever, see below |
| `web_port` | `7878` | Port of the queue page (applies after a restart) |
| `web_refresh_secs` | `30` | Seconds between the page's full refreshes; `0` leaves it to the events |
| `web_log_mb` | `5` | MB from the end of a task's log that the page shows; `0` shows all |
| `keep_logs_gb` | `0` | GB of finished tasks and their logs to keep, such as `0.5`; `0` keeps all |
| `keep_history` | `0` | Kinds of task, and scripts and programs, to keep run times for; `0` keeps all |
| `env_file` | empty | Env file for tasks without `--env-file` or `.rtq.env` |
| `deny_file` | empty | Refusal file for tasks without `--deny-file` or `.rtq-deny` |
| `rtq_log_mb` | `1` | Size in MB at which rtq starts a new log of its own; `0` never does |
| `rtq_log_keep` | `0` | Older logs of its own that rtq keeps; `0` keeps all |

`aging` stops long tasks from waiting forever when the order is `shortest`.
Each minute a task waits counts as this many minutes off its expected time, which
moves it forward in the queue. Higher favours tasks that have waited long, lower
favours short tasks, and `0` turns it off. It has no effect on low priority
tasks, or when the order is `fifo`.

Over `keep_logs_gb`, the tasks that finished longest ago are deleted with their
logs until the rest fit, within seconds of going over, though never sooner than
10 seconds after they ended. Over `keep_history`, the kind of task whose last successful run is
oldest is forgotten. Deleting a log keeps the run times. Lowering a limit asks
first; without a terminal, `rtq config set` needs `--yes`.

## Files

Everything is under `~/.rtq` (set `RTQ_HOME` to move it): the settings, the run
time history, and one folder per task with its output. The environment of a task
is stored there until the task finishes; after that, the names of its variables
and the values given with `--env` stay. Nothing is deleted unless you set a limit.

## Not yet

- An MCP server.
- Guessing run time from the files to compile or the tests selected.
- Separate locks for CPU, GPU and disk.
- Changing the queue itself from the web page.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Copyright (C) 2026 GabbeHags.

This program is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, version 3 of the License. It comes with no warranty. See
[LICENSE](LICENSE).
