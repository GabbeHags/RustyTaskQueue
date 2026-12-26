# Rusty Task Queue (`rtq`)

When several AI agents work in different worktrees, they tend to start builds,
test suites and benchmarks at the same time, and everything gets slower and the
measurements get noisy. `rtq` makes heavy tasks take turns, and shows what runs,
what waits and how long it is expected to take.

Windows is supported first. The queue, command line and web page are built and
tested on Linux too. macOS is untested. The tray icon and `external_lock` are
Windows only.

## Install

```powershell
cargo install --path .
```

Run `rtq stop` before installing a new version, because a running `rtq` keeps its
program file locked.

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
| `rtq wait <id> [--timeout 9m] [--follow]` | Wait for a task |
| `rtq status <id> [--json]` | Where one task stands |
| `rtq list [--json]` | Running, waiting and recently finished tasks |
| `rtq logs <id> [--tail 50]` | A task's output |
| `rtq cancel <id>...` | Remove a waiting task or stop a running one |
| `rtq web` | Open the queue page |
| `rtq start` | Start the background process |
| `rtq stop [--yes]` | Stop the background process and the running task |
| `rtq config [set <key> <value>]` | Show or change settings |

Options for `submit` and `run`:

| Option | Meaning |
| --- | --- |
| `--name` | A short title for the queue |
| `--estimate 5m` | Your guess of the run time |
| `--needs cpu,gpu,disk` | What the task is heavy on. Shown now; separate locks may use it later |
| `--cwd <dir>` | Folder to run in |
| `--shell "<line>"` | Run a command line through `cmd` (or `sh`) instead of a program |
| `--key <text>` | Tasks with the same key share run time history |

A task runs in the folder and with the environment it was submitted from. A
script is read when its task starts, not when it is submitted, so do not reuse a
temporary script's file name for another task.

### Exit codes of `run` and `wait`

| Code | Meaning |
| --- | --- |
| 0 | The task succeeded |
| other | The task's own exit code |
| 121 | `rtq` could not do it, or is not running |
| 124 | `--timeout` passed. The task is still queued or running |
| 125 | The task was cancelled or interrupted |
| 127 | There is no task with that id |

## Tell your agents

Add this to your agent's instruction file, for example `AGENTS.md`:

```markdown
## Heavy tasks go through rtq

Run builds, test suites, benchmarks and game or A/B runs through `rtq`, never
directly, so they take turns across all agents and worktrees.

- `rtq run --name "<short title>" --estimate <time> --timeout 9m -- <program> <args>`
- Exit code 124 means it is not finished. Run `rtq wait <id> --timeout 9m` again.
  Do not submit it a second time.
- `--estimate` is optional. Leave it out when you have no idea.
- When a script has a temporary name, add `--key <stable name>`.
- Do not queue a task from inside another task: it would wait for itself.
```

## Order and time estimates

Only one task runs at a time. The setting `order` decides which is next:

- `shortest` (default): shortest expected time first. Every second a task waits
  counts against its expected time (`aging`), so long tasks do get their turn.
- `fifo`: first in, first out.

The expected time is `--estimate` if given, else the median of the last five
successful runs with the same key, else unknown. Unknown tasks rank in the middle.
By default the key is the repository, the folder inside it and the command, so
all worktrees of a repository share history.

A task that runs longer than expected is marked late. Nothing is stopped for you.

## The queue page and tray icon

The background process starts with the first task. Only one runs at a time:
starting `rtq` again says that it is running, gives the page's address and ends.
The page is opened only when you ask, with `rtq web` or from the tray icon. On Windows it puts an icon in
the tray: double-click it to open the queue page, or use the menu to exit. Exiting
stops the running task; waiting tasks run the next time `rtq` starts.

When tasks are running or waiting, both `Exit` and `rtq stop` ask first. Where
nobody can answer, as when an agent runs it, `rtq stop` leaves `rtq` running and
says so; `rtq stop --yes` stops without asking.

The page is at <http://127.0.0.1:7878/>. It shows the queue, every finished task
with its full output, and lets you change every setting below (on its own tab). Click a
task to see its details and log; it cannot add, stop or reorder tasks. It is not reachable
from other computers, and other websites cannot send it changes.

## Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `order` | `shortest` | `shortest` or `fifo` |
| `aging` | `1.0` | Seconds of expected time that one second of waiting makes up for |
| `web_port` | `7878` | Port of the queue page (applies after a restart) |
| `external_lock` | empty | Windows named mutex to hold while a task runs |

`external_lock` helps while you move from scripts that lock a mutex themselves:
set it to the same name and they will not run at the same time as `rtq`'s tasks.
A task that takes that mutex itself would then wait forever.

## Files

Everything is under `~/.rtq` (set `RTQ_HOME` to move it): the settings, the run
time history, and one folder per task with its output. The environment of a task
is stored there until the task finishes. Nothing is deleted automatically.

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
