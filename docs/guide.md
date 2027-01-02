# Using Rusty Task Queue (`rtq`)

How to use `rtq` once it is installed, for people and AI agents. To install or
update it, see the [README](../README.md#install).

- [What it is for](#what-it-is-for)
- [First steps](#first-steps)
- [Adding tasks](#adding-tasks)
- [Refusing commands](#refusing-commands)
- [Waiting for a task](#waiting-for-a-task)
- [All commands](#all-commands)
- [Exit codes](#exit-codes)
- [Which task runs next](#which-task-runs-next)
- [Time estimates](#time-estimates)
- [Settings](#settings)
- [The web page](#the-web-page)
- [The tray icon](#the-tray-icon)
- [Stopping, restarting and crashes](#stopping-restarting-and-crashes)
- [Updating rtq](#updating-rtq)
- [Logs, history and files](#logs-history-and-files)
- [Windows and Linux](#windows-and-linux)
- [Tell your agents](#tell-your-agents)
- [Common problems](#common-problems)

## What it is for

Builds, test suites and benchmarks that run at the same time slow each other
down, and make measurements noisy. This happens easily when several agents work
in different worktrees. `rtq` puts such tasks in one queue per user account and
runs them one at a time. You can see what runs, what waits and how long it is
expected to take.

`rtq` only controls what is added to it. A command started directly runs at once.

## First steps

```powershell
rtq submit --name "build" --estimate 4m -- cargo build --release
```

This adds a task and prints its number, such as `1`, at once. The first task also
starts `rtq` in the background; there is nothing else to set up.

```powershell
rtq list
rtq wait 1
rtq web
```

`list` shows the queue, `wait 1` waits for task 1 and prints the end of its
output, and `web` opens the queue page.

Each line of `list` ends like a shell prompt, with the folder the task runs in and
then its branch, so that you can tell your tasks from others':

```text
#1    running for 1m 05s of 4m 00s (guess)  [build]  /path/to/folder (branch_name)
```

The branch is the one that was checked out when the task was added. A folder that
is not in a git repository has no parentheses.

To add a task and wait for it in one go:

```powershell
rtq run -- cargo test
```

## Adding tasks

```text
rtq submit [options] -- <program> [arguments]
rtq run    [options] -- <program> [arguments]
```

Everything after `--` is the program and its arguments. The `--` is required.

| Option | Meaning |
| --- | --- |
| `--name <title>` | A short title for the queue. Without it the command is shown |
| `--estimate <time>` | Your guess of the run time: `45s`, `5m`, `1h30m`, or seconds |
| `--estimator-shell "<line>"` | A [command line that says how long it will take](#asking-a-program-for-the-estimate), instead of `--estimate` |
| `--repeat <N>` | [Run the command N times](#running-a-command-many-times) and count the runs that passed |
| `--after <number>` | Start only once [that task has succeeded](#tasks-that-wait-for-another) |
| `--needs cpu,gpu,disk` | What the task is heavy on. It is only shown, and does not change what runs |
| `--priority <normal\|low>` | A `low` task [waits for the normal ones](#which-task-runs-next). Default: `normal` |
| `--cwd <folder>` | The folder to run in. Default: the current one |
| `--shell "<line>"` | Run a command line through the shell, instead of `--` and a program |
| `--key <text>` | Tasks with the same key share their run time history |
| `--env-file <path>` | Add the variables of an [env file](#env-files) |
| `--env NAME=VALUE` | Set an [environment variable](#environment-variables) for the command. Repeatable |
| `--secret-env NAME=VALUE` | The same, and hide the value. Repeatable |
| `--deny-file <path>` | Use this [refusal file](#refusing-commands) |
| `--force` | Add the task even if the refusal file matches it |

A task runs in that folder with the environment variables it was added from.
[Naming a program](#naming-a-program) says how the program is found.

Use `--shell` for things only a shell can do, such as `&&`, pipes or redirection:

```powershell
rtq run --shell "cargo build && cargo test"
```

On Windows the line runs in `cmd`, not in PowerShell. On Linux it runs in `sh`.
To run PowerShell, name it:

```powershell
rtq run -- powershell -NoProfile -File .\build.ps1
```

### Running a command many times

To find out whether a test is flaky, run it many times:

```powershell
rtq run --repeat 50 -- cargo test the_flaky_one
```

`rtq` runs the command 50 times and goes on after a failed run. How many runs
passed, such as `48 of 50 runs passed`, is said by `wait`, `run` and `status`,
and shown on the web page. If any run failed, the task has failed, with the exit
code of the first run that did.

- The log has a line `rtq: run 7 of 50` before the output of each run, one that
  says so after a run that failed, and at the end the numbers of the failed runs.
- All runs are one task: it keeps its turn until the last has ended.
- A task that is cancelled says how many runs passed before that. One that a
  forced stop puts back in the queue starts again from the first run.
- `--estimate` and `--estimator-shell` are about the whole task. What `rtq` knows
  from earlier runs is of one run, and is counted once for each.

### Naming a program

A task and its [estimator](#asking-a-program-for-the-estimate) both run in the
task's folder with the task's environment, and a shell line means the same in
both. A program after `--` is found by the rules for a name and a path.

| You write | What runs |
| --- | --- |
| A name, such as `python` | Looked up on the task's `PATH`, so scripts such as `npm.cmd` are found |
| A full path | That program. On Windows the extension can be left out |
| A relative path, such as `.\tools\build.cmd` | The same, from the task's folder (`--cwd`), not from where you are |
| A line, with `--shell` or `--estimator-shell` | The line, as `cmd` (or `sh`) reads it |

### Environment variables

A task already gets the variables of the terminal or agent that added it. An
[env file](#env-files) and `--env` add more. `--env` wins over both, also for
`PATH`:

```powershell
rtq run --env RUST_LOG=debug --secret-env DEPLOY=abc123 -- cargo test
```

A value is hidden, and shown as `****`, when it is given with `--secret-env`, or
when the name, also one from an env file, contains `TOKEN`, `SECRET`, `PASS`, `KEY` or `AUTH` in any case.
This also hides some harmless ones, such as `GIT_AUTHOR_NAME`.

- A hidden value is not in the `rtq` command or the options that are saved and
  shown, on the web page or by `rtq status`.
- The command gets the real value. Until the task finishes, it is kept with the
  rest of its environment in `tasks/<number>/task.json`.
- What the program prints is not filtered.
- The value is still in your shell's history, and in the list of running
  processes while `rtq` adds the task. To avoid that, set the variable in your
  terminal instead; the task inherits it.
- Names are matched without regard to case on Windows, and with it on Linux.

On the web page, a task's view has one list of
[the variables that `rtq` and its scripts change or use](#the-variables-in-the-task-view).
An inherited value is shown as `****` if its name marks it as secret, **but any
other secret you have in your environment is shown as it is**. Once the task has
finished, only the names of inherited variables are kept.

### Env files

Variables that every build in a project should get, such as those of a compiler
cache, can be kept in a file instead of being set in each shell. Put a file called
`.rtq.env` in the project's folder:

```text
# Lines that start with # are comments.
RUSTC_WRAPPER=sccache
RUST_TEST_THREADS=4
CARGO_TARGET_DIR="D:\shared target"
```

A task takes one file, the first of these. Files are never merged.

1. The file given with `--env-file <path>`, relative to where you are.
2. Else the first `.rtq.env` found in the task's folder (`--cwd`) or a folder
   above it.
3. Else the file named in the setting `env_file`, which is a full path.

A plain `.env` is not looked for, as it often holds settings and secrets meant for
something else. Name it with `--env-file .env` if you want it.

- A variable of the file wins over an inherited one, and `--env` and
  `--secret-env` win over the file.
- Each line is `NAME=VALUE`, and may start with `export `, or is
  [`prepend NAME=FOLDER`](#adding-folders-to-path). A value is taken as
  written: there are no escapes and no `$NAME` or `%NAME%` expansion.
- Quotes around a whole value are removed. Without them, a `#` after a space
  starts a comment. A value cannot span lines.
- The file is UTF-8. It is read when the task is added, so later changes do not
  reach that task.
- If the chosen file cannot be read, or has a line of another form, the task is
  not added.
- On the web page, a task's view has an `Env file` drop-down with the file's full
  path. It shows the variables as they were read when the task was added, one
  line each, without comments. A hidden value is `****` there and is
  not written into that copy.
- A `.rtq.env` that came with a folder can set any variable, `PATH` included,
  and put its own programs in front of yours. Look at it before you run tasks in
  a folder that you do not trust.

#### Adding folders to PATH

A `PATH=` line replaces the `PATH` that a task inherits. A `prepend` line puts a
folder in front of it instead, so that a project's own tools are found first:

```text
prepend PATH=tools\bin
```

- A relative folder is relative to the folder of the env file, not to where the
  task runs.
- Write one folder on each line. A later line goes in front of an earlier one.
- The folder is taken as written, like a value, and need not exist.
- It also works for other lists of folders, such as `INCLUDE`, but not for a
  variable whose name marks it as secret.
- Lines apply in the order of the file, so a `PATH=` line after a `prepend PATH=`
  line replaces the added folder too. `--env PATH=...` replaces the whole value.
- `rtq resubmit` of an ended task puts the same folders in front of the `PATH` it
  is run with.

Things to know:

- A task cannot ask you anything. It gets no input.
- A script or file is read when its task starts, not when it is added. Do not
  change it, or reuse its name for another task, while it waits.
- A task must not add another task and wait for it. The second one cannot start
  before the first ends, so both wait for ever.

### Tasks that wait for another

```powershell
rtq submit --after 7 -- cmake --build build
```

This adds a task that starts only once task 7 has succeeded. So all the steps of
a chain can be added at once, without waiting for any of them:

```powershell
$configure = rtq submit -- cmake -S . -B build
```

```powershell
$build = rtq submit --after $configure -- cmake --build build
```

```powershell
rtq run --after $build -- ctest --test-dir build
```

A task waits for one task; several may wait for the same one. It is listed behind
the one it waits for, whatever the order of the queue, so it is never guessed to
start before that one has ended. `list`, `status` and the web page say which that
is, also once the task has started or ended.

Tasks tied this way are a chain. On the web page a line beside the cards joins
those that are running or waiting, one color for each chain. No line goes to a
finished task. Point at a card or a line, or move to it with the keyboard, to
highlight the whole chain. Each card names the task it comes after and those
that come after it. Point at one of those numbers, or move to it with the
keyboard, to make the card of that task stand out, when it is on the page. The
`after` tag shows how that task is doing: blue while it runs, green with a check
mark once it has succeeded, and marked with a cross when it failed, was cancelled
or was interrupted. A narrow window has no lines, only the numbers.

When the task it waits for fails, is cancelled or is interrupted, the waiting task
ends as `cancelled` without running, and so do those that wait for it. Its note
says why. This also happens to one added after the other had already failed.

While a task of a chain waits or runs, `keep_logs_gb` does not delete the tasks
it waits for.

### Asking a program for the estimate

A project may know better than history how long its build will take, for example
from a Ninja dry run. Give a command line that works it out:

```powershell
rtq run --estimator-shell ".\tools\estimate.cmd" -- cmake --build build
```

The line runs through the shell, as one given to `--shell` does:

```powershell
rtq run --estimator-shell "python tools/estimate.py --fast" -- cmake --build build
```

- It runs as written, in the task's folder with the task's environment. It is
  shown and saved as typed, so pass a secret with `--secret-env` instead.
- The task's program and arguments, or with `--shell` the whole line, are in the
  variable `RTQ_TASK_COMMAND`, joined with spaces. In `cmd`,
  `%RTQ_TASK_COMMAND%` is read as part of the line, so an `&` in it starts
  another command; read the variable from a script instead.
- It must print the number of seconds and nothing else, such as `90`. There is no
  unit. A fraction is rounded up, so `90.2` counts as 91.
- On Linux, a script named in the line needs a first line such as `#!/bin/sh`
  and the right to be run.
- `rtq` runs it once, as the task is added, and `submit` waits until it ends,
  however long that takes. `rtq` says that it is still waiting after 10
  seconds, after a minute and then every minute. The `--timeout` of `rtq run`
  does not count this time.
- When it prints nothing, it does not know, and history is used. When it fails
  or prints something else, `rtq` says so and the task is added all the same.

`--estimator-shell` cannot be given together with `--estimate`. No file in a
project makes `rtq` run a line to ask: only this option does.

When the line names a script, such as `.\tools\estimate.cmd` or
`python tools/estimate.py`, the task's view shows it under `Estimator script`,
with the scripts it calls. It is found and read as
[the script of a task](#the-script-of-a-task) is, but copied when the task is
added, just before the line runs. It is not part of the script graph, the sum of
scripts, the list of variables or what `resubmit` compares.

### Running a task again

```powershell
rtq resubmit 7 --estimate 20m
```

This adds task 7 again with a new estimate, and prints the new number. It first
cancels task 7 if it is waiting or running. The new task joins the queue as a new
one: it does not keep the time the old one had waited.

The web page marks the new task `resubmit of #7`. Its view links to task 7, and
the view of task 7 links to every task resubmitted from it. When `keep_logs_gb`
has removed task 7, its number stays, without a link. Tasks resubmitted with an
older version of `rtq` are not marked.

Beside the link to task 7, `show what differs` compares the two: the command,
folder, branch, title, needs, estimate, variables and scripts, and how each went.
Only what differs is shown, until you ask for all.

- Of inherited variables only the names are compared.
- A hidden value stays `****`. It is marked as changed only when task 7 had not
  ended when it was resubmitted; otherwise the page says that this is not known.
- A script is the copy from when a task started, or the file as it is now for a
  task that waits. A task that was cancelled before it started has neither, so
  its scripts cannot be compared.

`resubmit` takes the options of `submit`. One you give replaces the old value,
and the rest are kept, as are the command and the folder. A new program after
`--`, or `--shell`, replaces the old command. A history key that `rtq` made itself
is made again, so it follows a new command or folder. `--estimate` and
`--estimator-shell` replace each other, and a kept estimator is asked again. If an
option is wrong,
such as a folder that does not exist, task 7 is left as it was.

A task that [waits for another](#tasks-that-wait-for-another), or is waited for,
is not added alone: its whole chain is, with the new tasks waiting for each other
as the old ones did. Those that have not ended are cancelled, and `resubmit` names
the old and new number of each. The number it prints is that of the task you
named, and the options change only that task. The other ended tasks do take the
hidden values they lack from your `--secret-env`, `--env` or `--env-file`, and
`--force` and `--deny-file` count for all. `--after` cannot be used on a chain. If
a task that the chain waited for has been deleted, nothing is added.

The new task is checked against the [refusal file](#refusing-commands) like any
other, and if it is refused, task 7 is left as it was. `--force` and
`--deny-file` are not kept from the old task, so give them again if needed.

The environment depends on whether the task has ended:

- **Waiting or running:** the new task gets the same variables.
- **Ended:** only the names were kept. The new task gets the variables of the
  terminal or agent that runs `resubmit`, and the values given with `--env` to the
  old one. Hidden values were not saved: give them again with `--secret-env`, or
  `resubmit` names them and adds nothing.

So an ended task does not keep the `PATH` it inherited. If a later `resubmit` may
come from a shell that lacks your tools, give `PATH` with `--env` when you add the
task, here in PowerShell:

```powershell
rtq run --env "PATH=$env:PATH" -- cargo test
```

This is then the task's whole `PATH`: folders that an env file
[adds](#adding-folders-to-path) are left out, unless your shell has them too. For
folders that every build in a project needs, add them in its env file instead.

An [env file](#env-files) is not looked for again, as its variables are already
among the old ones. With `--env-file <path>`, that file is read and its variables
are added over the old ones, also over those the old task got from `--env`. The new
task's view then shows that file, and otherwise the old task's. It can
give hidden values of an ended task again. Variables of the earlier file that are
not in the new one stay.

## Refusing commands

An expensive command, such as a build of every target, is easy to add by mistake,
and then it holds the queue for a long time. A refusal file lists such commands.
Put a file called `.rtq-deny` in the project's folder:

```text
# Lines that start with # are comments.
--all-targets
^cargo build$
```

Each line is a regular expression. It may match anywhere in the command, so use
`^` and `$` for its start and end: above, `cargo build` is refused and
`cargo build -p app` is not. A task that matches is not added, and the message
names the pattern, the file and `--force`, which adds it anyway:

```powershell
rtq run --force -- cargo build
```

A task takes one file, the first of these. Files are never merged.

1. The file given with `--deny-file <path>`, relative to where you are.
2. Else the first `.rtq-deny` found in the task's folder (`--cwd`) or a folder
   above it.
3. Else the file named in the setting `deny_file`, which is a full path.

- The text matched is the program and its arguments joined by spaces, without the
  quotes you typed, or the line given to `--shell`.
- Matching is case-sensitive. Start a pattern with `(?i)` to ignore case.
- The syntax is that of the Rust crate
  [`regex`](https://docs.rs/regex/latest/regex/#syntax). Write `\.` for a real
  dot. `\w`, `\b`, `(?i)` and the like know all letters, such as `ö`, and not
  only English ones.
- If the chosen file cannot be read, or has a bad pattern, the task is not added,
  also with `--force`.

The web page shows the file in the view of the task, as it was when the task was
added. For a task added with `--force`, it says so and marks the first pattern
that matched. A copy larger than 256 KB is not kept.

This guards against mistakes. It is not a security boundary: what a script does is
not seen, and anyone who adds tasks can use `--force` or another file.

## Waiting for a task

A task belongs to `rtq`, not to the terminal or agent that added it. Closing the
terminal, pressing Ctrl+C on `wait` or losing the agent does not stop it.

```powershell
rtq wait 7 --timeout 9m
```

The number printed when a task is added is all you need to pick it up again, also
from another terminal. `run` prints it before it starts waiting. If you lost it,
`rtq list` shows it.

| Option of `run` and `wait` | Meaning |
| --- | --- |
| `--timeout <time>` | Give up waiting after this long, with exit code 124. The task goes on |
| `--follow` | Print the output while the task runs |
| `--tail <lines>` | How many lines of output to print at the end. Default 20, `0` for none |

When a task ends, `run` and `wait` say how it went, print the end of its output
and where the full log is, and say how it went once more:

```text
rtq: task 7 failed (exit 8) after 40s
The following tests FAILED:
        2999 - example_test (Exit code 0xc0000409)
Errors while running CTest
rtq: full log: C:\Users\you\.rtq\tasks\7\output.log
rtq: task 7 failed (exit 8) after 40s
```

So the last line is enough, also with `--tail 0`. These lines go to stderr and
the output of the task to stdout, so join the two before cutting, as with
`rtq wait 7 2>&1 | tail -n 1`. The exit code of that pipeline is the one of
`tail`; the line has the one of the task.

When `--timeout` passes, `rtq` says how far the task has got. For a running task
that is how long it has run, how long it is expected to take, and the last two
lines of its output that are not blank (none with `--tail 0`, and `--follow` has
printed them already). For a waiting task it is its place in the queue, when it
should start, how long it is expected to run and how long it has waited.

```text
rtq: task 7 running for 9m 00s of 12m 00s (history)
   Compiling rtq-web v0.1.0
   Compiling rtq-cli v0.1.0
rtq: still not finished; continue with `rtq wait 7`
```

An agent whose commands are cut off after some minutes should use `--timeout` a
little below that limit, and call `rtq wait` again after exit code 124.

### Several tasks at once

```powershell
rtq wait 7 8 9 --any
```

With `--any`, `wait` ends as soon as one of the tasks has finished. The line
`rtq: task 8 failed (exit 1) ...` says which, the end of its output follows, the
line is repeated last, and the exit code is the one `rtq wait 8` would give. If several have finished
already, it takes the first one given. Leave that number out to wait for the
next one.

Without `--any`, `wait` ends when all of them have finished, and prints each as
it does. It exits 0 only if all succeeded, and else with the code of the first
one given that did not. After exit code 124, run the command that `rtq` prints,
which has all the numbers.

## All commands

| Command | What it does |
| --- | --- |
| `rtq submit [options] -- <program> [args]` | Add a task and print its number |
| `rtq run [options] -- <program> [args]` | Add a task and wait for it |
| `rtq resubmit <number> [options]` | [Add a task again](#running-a-task-again) with some options changed |
| `rtq wait <number>... [--any] [--timeout 9m] [--follow] [--tail 20]` | [Wait for tasks](#several-tasks-at-once): all of them, or with `--any` the first to finish |
| `rtq list [--finished 5] [--json]` | Running, waiting and recently finished tasks. `rtq queue` is the same |
| `rtq status <number> [--json]` | One task |
| `rtq logs <number> [--tail 50]` | A task's output, all of it unless `--tail` is given |
| `rtq cancel <number>...` | Remove waiting tasks, or stop the running one |
| `rtq events` | [Print what happens to the queue](#events), as it happens |
| `rtq web [--print]` | Open the queue page, or only print its address |
| `rtq start [--end-update]` | Start the background process |
| `rtq update [--dev]` | [Install the latest release](#updating-rtq), or the newest code on `main`, once the running task has ended |
| `rtq check [--json]` | [List what `rtq` cannot read](#checking-the-queue-folder) of its folder |
| `rtq stop [--force] [--clear] [--yes] [--for-update]` | [Stop the background process](#stopping-restarting-and-crashes) once the running task has ended |
| `rtq config` | Show the settings, each with a description |
| `rtq config set <key> <value> [--yes]` | Change a setting |
| `rtq --version` | The version |

`rtq help <command>` lists the options of a command.

`list`, `status`, `logs`, `wait` and `config` do not start `rtq`. When it is not
running they read what is on disk. `events` does not start it either, and waits
for it. `submit`, `run`, `resubmit`, `web` and `start` start it, except
[during an update](#updating-rtq).

`--json` gives the same information for programs to read. There, `command` is
what ran and `rtq_command` is the `rtq` command that added the task.

## Exit codes

`run` and `wait` end with these:

| Code | Meaning |
| --- | --- |
| 0 | The task succeeded |
| 121 | `rtq` could not do it, or is not running |
| 124 | `--timeout` passed. The task is still waiting or running |
| 125 | The task was cancelled or interrupted |
| 127 | There is no task with that number |
| other | The task failed; this is its own exit code, or 1 if it could not start |

A task's own exit code may be one of these numbers. The line `rtq` prints says
which it was. A mistake in the `rtq` command itself, such as an unknown option,
gives 2.

A task ends as one of: `succeeded`, `failed`, `cancelled`, or `interrupted`
(`rtq` stopped while it ran). A task that ended is not started again by itself;
[`rtq resubmit`](#running-a-task-again) adds it anew. The one task that runs
again by itself has not ended: the one that [`rtq stop --force`](#stopping-restarting-and-crashes)
killed.

## Which task runs next

Only one task runs at a time. The running one is never paused or pushed aside.
The setting `order` decides which waiting task is next:

- `shortest` (default): the one with the shortest expected time. So that long
  tasks also get their turn, waiting counts: each minute a task has waited takes
  `aging` minutes off its expected time. A task with no expected time is placed
  in the middle of the known ones.
- `fifo`: first in, first out.

For example, with `aging` at 1, a 10 minute task that has waited 8 minutes goes
before a new 3 minute task.

A task that can wait, such as a long loop that repeats a test, is added with
`--priority low`. It starts only when no normal task is waiting, in either order.
Waiting does not raise it, however long it has waited, so it can wait for as long
as normal tasks keep arriving. Among themselves, low tasks are ordered by their
expected time alone in the `shortest` order, without `aging`, and by arrival in
`fifo`. A running low task is not stopped or paused when a normal one is added.
`rtq resubmit <number> --priority normal` moves a low task up, at the cost of the
time it has waited.

## Time estimates

The expected time of a task is, in this order:

1. your `--estimate`;
2. else what your [`--estimator-shell`](#asking-a-program-for-the-estimate) printed;
3. else what the task's scripts add up to, when every part of them is known;
4. else the median of the last five successful runs with the same key;
5. else unknown.

The key is by default made of the repository, the folder inside it and the
command. All worktrees of one repository therefore share history. Outside a git
repository it is the folder and the command. If the command differs each time,
for example because it names a temporary file, give a `--key`.

`rtq` also saves what it would have expected when the task was added, from
history, whether or not that was used. `rtq status` and the task's view on the
web page show it as `rtq's estimate`, or `unknown` when there were no earlier
runs. Once the task has finished, it and your `--estimate` or what the estimator
printed can be compared with how long it ran. With `--json`, `rtq`'s figure and
the estimator's are in `own_estimates`.

### Scripts

When the command names a script, `rtq` estimates it and every script it calls
when the task is added:

- A script that calls no other script and ran before takes the median of its
  last five successful runs. It is recognised by its name and contents, with long
  numbers left out, so a generated `job-20261226-152449.cmd` is the same script
  every time.
- Any other script, so also one that calls others however often it ran, takes what the programs it runs and the scripts it calls
  take, one after the other. A program is recognised by its command line and the
  folder of the task, and counts as often as the script names it. A script
  counts as often as it usually runs in a task, or once if it never ran.
- A script with a part that was never timed, or that cannot be read off it, such
  as a command with a variable or a `for` loop in a batch file, is only known to
  take `at least` so long. The task is then ordered by its history instead.

`rtq status` shows the total as `sum of scripts`, and the script graph on the web
page shows the estimate of each script beside the time it took. Scripts that run
at the same time are added up when a script has not run before, so such a new
script is expected to take longer than it will.

A task that runs longer than expected is marked late. Nothing is stopped for you.
The times shown for when a waiting task starts are guesses, and say "at least"
when a task ahead has no estimate or is late.

## Settings

Change them on the web page (tab `Settings`) or with `rtq config set`.

Only `web_port` needs a restart to apply. The Settings page marks it next to its
name. While a changed value waits for a restart, the page says so, and `rtq
config` and `rtq config set` end with a line that says it.

| Key | Default | Meaning |
| --- | --- | --- |
| `order` | `shortest` | `shortest` or `fifo`, see [above](#which-task-runs-next) |
| `aging` | `1` | How much waiting counts in the `shortest` order. `0` turns it off. Not used with `fifo` or for low priority tasks |
| `web_port` | `7878` | The port of the web page. If it is taken, or `0`, a free port is used. Applies after a restart |
| `web_refresh_secs` | `30` | Seconds between the web page's full refreshes, besides the updates when something happens. `0` turns the timed one off; otherwise at least `2`. Open pages follow a change without a restart |
| `web_log_mb` | `5` | How many MB from the end of a task's log the web page shows, such as `0.5` or `20`. `0` shows the whole log. A long log makes the browser use much more memory than the log's size. *Open the log on its own* and `rtq logs` always give all of it |
| `keep_logs_gb` | `0` | How many GB of finished tasks and logs to keep, such as `0.5`. `0` keeps all |
| `keep_history` | `0` | How many kinds of task, and how many scripts and programs, keep their run times. `0` keeps all |
| `env_file` | empty | The full path of an [env file](#env-files) for tasks that have no other |
| `deny_file` | empty | The full path of a [refusal file](#refusing-commands) for tasks that have no other |
| `rtq_log_mb` | `1` | The size in MB at which rtq starts a new [log of its own](#rtqs-own-log). `0` keeps one log that only grows |
| `rtq_log_keep` | `0` | How many older logs of its own rtq keeps. `0` keeps all |

```powershell
rtq config set keep_logs_gb 2
```

The two limits delete for good:

- Over `keep_logs_gb`, the tasks that finished longest ago are removed with their
  logs until the rest fit, also a single one that is larger than the limit.
  Waiting and running tasks are not counted or removed, nor are the tasks that
  they [wait for](#tasks-that-wait-for-another). A task is kept for at least 10
  seconds after it ends.
- Over `keep_history`, the kind of task whose last successful run is oldest is
  forgotten, so it has no estimate next time. Removing logs does not remove run
  times.

A change that would delete something asks first. Where nobody can answer, such as
when an agent runs it, `rtq config set` changes nothing unless given `--yes`.

The settings are kept in `config.toml` in the [`rtq` folder](#logs-history-and-files).

### The version of the config file

The file starts with `version = 1`, the version of its format. It is not a
setting, so `rtq config set` cannot change it. A file without the line is version
1, and gets it the next time `rtq` writes the file.

- A version that this `rtq` does not support is not read. Commands that need the
  settings stop with a message that says so: update `rtq`, or restore a backup.
  `stop`, `cancel`, `logs`, `--help` and `--version` still work.
- A file of an older version is migrated when `rtq` starts, and before `rtq
  config set` saves. The old file is kept beside it as `config.toml.v1.bak`,
  named after its version; a later backup is `config.toml.v1.2.bak` and so on,
  so none is overwritten. Comments are not carried over to the new file. To go
  back to an older `rtq`, restore the backup by hand.
- `rtq config set` is refused while an older `rtq` is running, as it could not
  read the result. Run `rtq stop` and then `rtq start` first.

If the file turns unreadable while `rtq` runs, no task is touched: it goes on
with the settings it read last, and the web page shows why.

`rtq` versions from before the line reject it as an unknown setting.

## Events

`rtq events` prints one line of JSON for each thing that happens to the queue,
until you stop it, so that another program can react:

```json
{"event":"finished","at_ms":1767000000000,"id":7,"state":"failed"}
```

`at_ms` is the time in milliseconds since 1970 (UTC). `id` and `state` are there
when the event is about one task. An event holds nothing else, so ask
`rtq status <id> --json` or `rtq list --json` for the rest.

| `event` | When |
| --- | --- |
| `added` | A task joined the waiting list |
| `started` | A task started running |
| `finished` | A task succeeded or failed, which `state` says. Also when it could not start |
| `cancelled` | A waiting or running task was cancelled, or a task it waited for did not succeed |
| `interrupted` | A task was cut off. `state` is `queued` when `rtq stop --force` put it back in the queue, and `interrupted` when `rtq` had ended without cleaning up |
| `late` | A running task passed its expected time |
| `reordered` | Waiting tasks changed places |
| `deleted` | A finished task was deleted to stay within `keep_logs_gb` |
| `settings_changed` | A setting changed |
| `rtq_started`, `rtq_stopping`, `rtq_restarting` | `rtq` itself |
| `stop_pending`, `stop_withdrawn` | A stop or restart waits for the running task, or was taken back |
| `queue_empty` | Nothing runs and nothing waits any more |
| `missed` | The reader was too slow and events were left out. Read the queue again |

`late`, `reordered` and a change to `config.toml` are noticed within a few
seconds; the rest are sent at once.

Listening does not start `rtq`. While it is not running, `rtq events` waits for
it, and it goes on listening after a stop or a restart, though not
[during an update](#updating-rtq). When it was waiting, it
also prints what happened between the start of `rtq` and the moment it connected.
Otherwise nothing from before it started listening is sent. Cancelling a task
while `rtq` is stopped sends no event. A reader that falls behind never slows the queue: it gets `missed`,
and `rtq events` then carries on.

## The web page

Open it with `rtq web` or from the tray icon. It is normally at
<http://127.0.0.1:7878/>. It is only reachable from your own computer.

- **Queue** shows what is running, what is waiting and everything finished.
  Click a task to see its details: state, the command that ran, the `rtq` command
  that added it, folder, branch,
  [environment variables](#environment-variables), times, output,
  [the script it runs](#the-script-of-a-task) and
  [the one its estimator ran](#asking-a-program-for-the-estimate),
  [how far its scripts have got](#how-far-the-scripts-have-got),
  [the processes it started](#the-processes-of-a-task) and
  [what it used of the computer](#what-a-task-used).
- **Settings** changes the settings. Under a setting about files, it shows their
  full path on this computer.
- **Restart** and **Stop** act on `rtq` itself, once the running task has ended.
  Waiting tasks stay. After a restart the page reconnects by itself. After a
  stop, start `rtq` again with `rtq start`.

Next to the heading is the version of the `rtq` that serves the page, followed by
the git commit it was built from, as in `0.1.0 (a1b2c3d)`. The commit shows
whether an update took effect. A build from sources without git information shows
the version alone.

The page updates as soon as a task is added, starts or ends, and reads everything
again every 30 seconds, or as often as `web_refresh_secs` says. Times and progress bars move in between. A tab that is
hidden reads nothing, and catches up when you return to it.

The page cannot add, cancel or reorder tasks.

The `rtq` command of a task is put together from what `rtq` received, so quotes
can differ from what you typed. Tasks added with an older version say
`Not recorded`.

### The script of a task

When a task runs a script file, its view has a `Script graph`, below the
resource use and always shown. The script is a box in it: select the box to read the script. The box of a graph
with no other is selected from the start. Each line of a script has a number,
which copying from it leaves out.
The file is one of `.cmd`, `.bat`, `.ps1`, `.sh`, `.bash`, `.py` or `.js`, and
is either run directly or given to `cmd /c`, PowerShell, `sh`, `bash`, `python`,
`py` or `node`, with or without `--shell`.

- While the task waits, the page shows the file as it is now.
- When the task starts, `rtq` keeps a copy, so the page shows what ran even if
  the file has changed or is gone.
- A relative path is relative to the task's folder.
- Instead of a file that is missing, larger than 256 KB or not text, there is a
  short note.
- In the command, `rtq` does not expand variables or follow `cd`. With
  `%TEMP%\x.cmd` it looks for a file of that literal name, and after `cd sub &&`
  only a full path is shown.

#### Scripts that it calls

The scripts that a `.cmd`, `.bat`, `.ps1`, `.sh` or `.bash` script calls, and
the ones those call, have boxes of their own in the graph. The copies are taken when the task starts, like the first one.

- A call is found in the forms above, such as `call x.cmd`,
  `powershell -File x.ps1`, `sh x.sh` or `. ./x.sh`. `rtq` reads the scripts and
  does not run them, so a call in a branch that is not taken is shown too.
- It is found behind `if`, `start`, `%ComSpec% /c`, `Start-Process`,
  `Invoke-Expression`, `Invoke-Command -FilePath`, `eval`, `nohup`, `time`,
  `env`, `timeout`, `sudo`, `nice`, `command` and `xargs` too. When the
  arguments of `Start-Process` are in an array or a variable, the call is listed
  with a note.
- A script can be named without its extension, as in `call x` or `& .\x`, and a
  file without one, as in `./x`, when it starts with `#!`. The file has to be
  there when the task starts.
- A relative path is relative to the task's folder, not to the folder of the
  script that calls.
- `%~dp0`, `$PSScriptRoot` and `$(dirname "$0")` are understood as the folder of
  the script that uses them.
- A call that uses another variable, or a relative path after a `cd`, is listed
  with a note that the file cannot be told.
- A `cd` in a called script counts for the caller too after `call` in a batch
  file, after `.` or `source` in `sh`, and after any call of a `.ps1` file within
  PowerShell. It does not after a `setlocal`, or from a script run as a process
  of its own.
- A script that another one writes while the task runs does not exist at the
  start, so it has a note and no text.
- Calls inside Python and JavaScript are not looked for.
- A script is shown once. A graph shows at most 32 scripts, 5 levels deep and
  1024 KB of text in all, with a note where it stops.

Scripts can hold passwords. The copies are kept on disk and shown on the web
page.

### How far the scripts have got

In the `Script graph`, each script is a box, with a line to each script it
calls; one that is called from several places is one box with several lines.
Select a box to read the script. Above it is each script that calls it, with the
lines that do highlighted.
Below a script are [the programs it runs](#the-programs-of-a-script).

| State | What it means |
| --- | --- |
| `○ not started` | Not seen to run yet. |
| `▶ running` | It, or a script it calls, is taken to be running. |
| `✓ done` | It was seen to run. |
| `– skipped` | The task ended and it was never seen. |
| `? unknown` | `rtq` cannot tell. |

The task's own script is as far as the task is. For the others, `rtq` can only
go by [the processes of the task](#the-processes-of-a-task):

- A script that is started as a process of its own, such as with
  `powershell -File x.ps1`, `cmd /c x.cmd` or `sh x.sh`, is seen itself, and
  its time and number of runs are those of the process.
- A script that runs in the shell of its caller, as with `call x.cmd` or
  `. ./x.sh`, cannot be seen. It is recognised by a program it runs, such as
  `cargo test`, when no other script runs the same. Its time is marked `~`, as it
  only covers what those programs took, and the number of runs is a guess.
- So a script that only uses commands built into the shell, or commands with
  variables, stays `unknown`. A script also stays `unknown` rather than
  `skipped` when processes of the task could not be read.
- A program that runs very briefly can be missed, so a script can be shown as
  `skipped` or `running` when it is not. This is more likely on Linux.
- A script that is called from several scripts does not count towards any of
  them, as `rtq` cannot tell which one called it.

What no script names is drawn from the processes alone, in italics: a batch file
that a script writes while the task runs and then starts, say, with the programs
it runs and the scripts it calls in turn. Only what has run is there, and no
text of it can be shown.

The graph fills in while the task runs. A call that names its script by a
variable, or by a path relative to a folder the script changed to, is `unknown`
or `not started` until a process shows which file it is. Its box then has that
file's name, in italics, unless two calls could be meant. A box that is selected
stays selected and in view as boxes are added.

Once the task has ended, `rtq` also looks on disk for the file of such a script
that was seen to start, in the task's folder and in those that `cd` or
`Set-Location` with a fixed path lead to. If just one file can be meant, it is
read then, and can be opened from its box, marked as found afterwards, as it may
have changed since it ran. It cannot be opened when two files fit, or when a
folder changes to one that the text does not say.

Each box also shows what its script or program was
[expected to take](#time-estimates) when the task was added, as `est. 2m 10s`.
`est. ≥2m 10s` means that a part of it was unknown, and `est. unknown` that
nothing of it was known: a program is known once the same command line has run in
a successful task. The commands of a line joined with `&&`, and what only the
processes show, have no estimate.

### The programs of a script

Each line of a script that runs a program has a box of its own below the
script's, whatever the program is, with its state and how long it ran. Select it
to see the command line that was seen to run, and below that the whole script,
with the line of the box highlighted. A program that no script names has no line
to mark. Clear `Show programs` to see the scripts alone.

- Commands built into the shell, such as `echo`, `cd` or `Remove-Item`, and the
  functions of the scripts get no box. Neither do the processes that a program
  starts itself, which [the process tree](#the-processes-of-a-task) shows.
- A variable stands for whatever was there, so `cargo mutants @extra @args` is
  found whatever it was given. Where the line says nothing but the program's name
  apart from variables, or several lines fit, the box is a guess and its time is
  marked `~`.
- A line with a variable for the program's name, such as `& $tool -n 20`, is
  matched by the arguments it does name, and is then in italics.
- A program seen to run that is no line, such as one a batch file starts that was
  written while the task ran, gets a box in italics below the script that
  started it.
- A box is `unknown` when `rtq` cannot tell: a variable says which program it is
  and nothing seen fits it, the program ran with other words than the line has, two scripts have the same
  line, or processes of the task could not be read.
- A script has at most 20 boxes of programs. The last one then stands for the
  others, which are those that ran for the shortest time.
- A program that runs very briefly can be missed, and is then shown as
  `skipped`.

### Commands joined with `&&`

A line such as `cargo clippy --all-targets && cargo test` has a `Command graph`,
with a box for each command, in order. It is drawn for a `--shell` line and for
the line given to `cmd /c` or `sh -c`. A command that calls a script has that
script, with what it calls and runs, to the right of its box. Selecting a box
shows the line with one command to each line, the one of the box marked.

As each command runs only when the one before it succeeded, a command that is
seen to run shows that all before it are `done`, even one that could not be seen.

- A command that is built into the shell, such as `echo` or `cd`, is never seen.
  It has no time, and is `unknown` when `rtq` cannot tell whether it ran.
- When the task fails, the commands after the one that failed are `skipped`.
  One that failed very quickly can be missed, and is then shown as `skipped`
  too.
- Commands that run the same program are told apart by their arguments. Where
  those do not tell them apart, they are taken to run in order, and the boxes
  are guesses, with times marked `~`.
- A pipeline, such as `cargo test 2>&1 | findstr FAIL`, is one command, with one
  box.
- A line joined with `||`, `;` or `&`, or with parentheses or blocks, gets no
  boxes for its commands, and the page says why.
- `cmd` does not quote with `'`, so a `|` between single quotes is a pipe there.
  The page says so. Use double quotes.

A task with one command, and no script, has a `Command graph` with that command
as its only box. It runs as long as the task does.

### The processes of a task

Once a task has started, its view has a `Processes` drop-down with the tree of
processes: the one `rtq` started, what that one started, and so on. Each has its
name, process id, command line and how long it has run or ran. The tree is kept
with the task.

The tree starts closed where it splits. Opening a process shows the processes it
started, closed. Where there is only one, that one is open as well, and so on down
to where there are more. A branch stays as it is while the tree grows.

Where one process started more than 200, they are shown 200 at a time, with
buttons for the earlier and later ones.

On Windows, the system tells `rtq` of each process as it starts, so short-lived
ones are caught too. On Linux, `rtq` looks at the processes often in the first
second and then once a second. Either way **the tree may not be complete**:

- On Linux, a process that lives very briefly can be missing. What it started is
  then shown without a parent.
- Windows does not promise to report every process, and one can be gone before
  its command line is read. The view says how many ended before anything could be
  read about them.
- A time is to the moment `rtq` learnt of the end. On Linux that can be up to a
  second too long.
- On Linux, a process that leaves the task's process group is missed if its
  parent ends before `rtq` has seen it.
- Only the first 100,000 processes are kept. Shells started after that are kept
  too, up to 110,000 processes in all, so that the graph still counts the runs of
  scripts. The view says when some were left out.
- Of each command line 2000 characters are kept. Once a task's command lines take
  32 MB, later ones are cut to 300, and the view says so.
- If `rtq` ends unexpectedly, the tree of the running task is lost.

A helper that a task leaves running, such as a compiler server, is marked
`still running when the task finished`.

A command line can hold passwords or tokens. It is kept on disk and shown on the
web page. `rtq` hides the values of the task's secret environment variables, if
they are four characters or longer, and cannot recognise any other secret.

### What a task used

The view of a task has graphs of the CPU, memory, GPU and VRAM that its processes
used together, each with its average and maximum. They grow while the task runs
and are kept with it. Point at a graph to read one moment.

| Graph | What it shows |
| --- | --- |
| CPU | How much of all the computer's processors together was in use, in percent. Cores in use, if their number could not be read |
| Memory | RAM that the processes have to themselves. Memory they share is left out |
| GPU | How busy the busiest engine of the GPU was (3D, compute, video and so on), as Task Manager shows for a process |
| VRAM | The GPU's own memory. RAM that the GPU shares is left out |

A computer with several GPUs gets a GPU and a VRAM graph for each one the task
used, numbered in the order it began to use them.

- `rtq` looks once a second, first after half a second, so a shorter peak can be
  missed and a task of less than a quarter of a second has no graphs. The average
  and maximum are of these looks. A task with more than 600 has its older ones
  merged in the graph; that changes neither number.
- On Windows the CPU time includes that of processes that have ended. On Linux,
  time is lost when a process ends and something outside the task collects it,
  and what a task used after the last look is missing when it ends.
- On Windows before 10 version 22H2, the memory is all that each process has in
  RAM, so shared memory is counted once for each.
- On Windows, GPU and VRAM come from the same counters as Task Manager's, for any
  brand of GPU with a driver of WDDM 2.0 or later. On Linux, they are read for
  drivers that report them in `/proc`, such as those of AMD and Intel GPUs.
  **NVIDIA's own driver does not, so its GPUs are not measured on Linux.** What
  cannot be measured says `Not available`.

### The variables in the task view

The `Environment variables` drop-down of a task's view lists the variables that
`rtq` itself, the line given with `--shell`, or a [script](#the-script-of-a-task)
that `rtq` reads, changes or uses. A variable with several changes can be opened to see them in order, each
with where it is made and the value as written there.

- **`rtq`:** the env file, the folders it adds to lists such as `PATH`, `--env`
  and `--secret-env`. These come first.
- **The `--shell` line:** read like a script, with what the script it runs
  changes placed where the line runs it.
- **Changes in scripts:** assignments such as `set NAME=`, `export NAME=`,
  `$env:NAME =`, `os.environ["NAME"] =` or `process.env.NAME =`, and removals
  such as `unset NAME`. A plain `NAME=value` of `sh` counts when the name is an
  environment variable.
- **Uses in scripts:** mentions such as `%NAME%`, `$NAME` or `$env:NAME`. In
  batch and `sh` scripts only names that the task was given or that are changed
  are listed, as other names are often the script's own.

The order is that of the text, with the changes of a called script placed where
it is first called. **It does not prove what ran:** a line in a branch that was
not taken, or in a comment, may count, a loop shows once, and a name that a
script builds while running is missed. A change in a script run as its own
process, such as with `cmd /c`, is marked: it does not reach the caller.
`setlocal` and subshells are not followed.

What processes do by themselves is left out, as are the variables that programs
such as `cargo` or `git` read without being told to. So is a command given after
`--`, unless it runs a script.

## The tray icon

On Windows, `rtq` shows an icon in the notification area. It is green while a
task runs. Its menu shows how many tasks run and wait, opens the queue page
(as does a double-click) and has `Exit`, which stops `rtq` once the running task
has ended.

Set the environment variable `RTQ_NO_TRAY` before `rtq` starts to have no icon.

## Stopping, restarting and crashes

`rtq stop` lets the running task finish. No other task starts, and `rtq` then
stops. The waiting tasks stay, and run in the same order when `rtq` runs again.
With nothing running it stops at once. `Exit` in the tray and `Stop` on the web
page do the same, and `Restart` waits in the same way before it starts again.

| Command | Running task | Waiting tasks |
| --- | --- | --- |
| `rtq stop` | runs to its end | stay queued |
| `rtq stop --force` | killed, back at the top of the queue | stay queued |
| `rtq stop --clear` | runs to its end | removed |
| `rtq stop --force --clear` | killed, removed | removed |

While it waits, `rtq list` and the web page say so. New tasks are still added,
and wait. `rtq start` takes the stop back. Pressing Ctrl+C on `rtq stop` does
not: `rtq` still stops once the task has ended.

`--force` does not ask, and also ends a stop that is waiting. The killed task
runs first when `rtq` starts again, from the beginning, with the same command and
environment, so only use it for a task that can safely run twice. A task that
waits for it with `--after` runs or is cancelled according to how that new run
ends.

`--clear` cannot be undone, so it asks first. Where nobody can answer, it changes
nothing without `--yes`. With `--force` it does not ask. The removed tasks end as
`cancelled`, and stay removed if the stop is taken back. Finished tasks and their
logs are kept.

Cancel one task with `rtq cancel <number>`. This also ends the programs that task
started.

`rtq` does not start by itself after you restart the computer. The next
`rtq start`, `submit`, `run`, `resubmit` or `web` starts it, and the waiting tasks
run.

If `rtq` ends unexpectedly, the task that was running is marked `interrupted` the
next time. On Windows its programs end with `rtq`. On Linux they may keep
running, so look for them before you add the task again.

## Updating rtq

`rtq update` installs the latest
[release](https://github.com/GabbeHags/RustyTaskQueue/releases) and starts it:

```powershell
rtq update
```

`rtq update --dev` installs the newest code on `main` instead, released or not:

```powershell
rtq update --dev
```

While there is no release, `rtq update` says so and changes nothing. Drafts and
prereleases do not count. It installs the latest release also when what you run is
newer, such as an earlier `--dev` update.

`rtq update` runs no other program: it needs no `curl`, `git`, Rust or linker. It
uses the proxy that `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` name, and trusts
the certificates that your system trusts.

An update prints a line as each of its six steps starts, such as
`rtq: [3/6] Checking that the new rtq can read the queue`, so that a long step is
not silent. An error is printed below the step that failed. With `--dev`, what
`cargo` says while it builds is shown too. The program that updates is the one you
have, so a change to these lines shows from the next update.

Both update in the same way, after getting the new version:

1. `rtq update` downloads the program that the release has for your system, and
   checks it against its SHA-256 checksum. `--dev` builds the newest code with
   `cargo install --git`, so it needs
   [Rust and a linker](install.md#build-from-source) but no copy of the
   repository. The queue keeps running meanwhile, and a download or build that
   fails changes nothing.
2. The new program [checks](#checking-the-queue-folder) a copy of the queue, so
   that one that cannot read it is refused while `rtq` still runs.
3. It waits for the running task to finish. No other task starts, and `rtq` then
   stops.
4. It tries the new program on a copy of the queue, which checks it again and
   shows that it starts.
5. It puts the new program in place of the one you ran, and starts it. Once it
   answers as the new version, the waiting tasks run.

When the program is already built from the commit of the release, or with `--dev`
from the newest one, nothing is downloaded or built. A
replacement that fails leaves the old version in place and running. The old
program is left beside the new one, as `rtq.old.exe` on Windows and `rtq.old`
elsewhere, and the next update removes it.

The new version is not installed when there is something that the old one can
read and it cannot, such as a task or the run time history. The message names each
such thing, and the old version stays and runs on. What the old version cannot
read either does not stop an update, so one damaged file does not block updates
for good. The settings are the exception: no `rtq` starts with a `config.toml`
that it cannot read, so fix that first.

While `rtq` waits for the running task, the update is
[recorded as below](#while-rtq-is-being-updated). To give it up, press Ctrl+C and
run `rtq start --end-update`. Do not run `rtq update` from inside a task: it
would wait for itself.

### What an update writes to the log

[rtq's own log](#rtqs-own-log) says what each update did: the version it started
from, the release and commit it was to install, the download or build and how long
it took,
the tasks it waited for, stopping, trying the new program, putting it in place,
and starting it. The last line of an update says that it `succeeded`, was
`not needed`, or `failed` and why. When the old version had to be put back, the
lines before say so.

The lines quote versions, commits, task numbers, the program's path and error
messages. What `cargo` says while it builds is only on the screen. An update that
was killed, or given up with Ctrl+C, has no last line: its last one shows how far
it got. Stopping for an update by hand and ending it are noted too.

### When the new version does not start

The update goes back to the old version when the new one cannot be run, ends or
crashes while starting, does not answer within 15 seconds, or answers as another
version than the one that was downloaded or built. It then starts the old version, says what
went wrong and ends with exit code 1. This also starts an `rtq` that was stopped
before the update.

Nothing is lost by it. A new version runs no task and changes no file of the
queue until its start is confirmed, so the settings are as they were, and every
waiting task is still queued, those added during the update too.

An update that is killed, or cut off by a restart of the computer, before it has
tried the new program leaves the old one installed. Cut off later, it leaves the
new program, which has started once on a copy of the queue. In both cases
`rtq start --end-update` starts what is installed. If that does not run, rename
`rtq.old.exe` (`rtq.old` elsewhere) beside it back to `rtq.exe`.

### While rtq is being updated

To replace the program by hand, `rtq` has to be stopped, and it must stay stopped:
others may add a task at any time, which would start it again.
`rtq stop --for-update` stops it like `rtq stop` does, and records that it is
being updated until `rtq start --end-update` starts it again.

While the record stands, from the moment `rtq` is asked to stop:

| Command | What it does |
| --- | --- |
| `submit`, `resubmit` | Add the task, say that it runs after the update, and do not start `rtq` |
| `run` | Adds the task in the same way. Once `rtq` has stopped it ends with exit code 124 |
| `wait` | Waits while `rtq` still runs, then ends with exit code 124 |
| `events` | Listens while `rtq` still runs, then ends with exit code 121 |
| `start`, `web` | Start nothing and say why |
| `list`, `status`, `logs`, `cancel`, `config` | Work as they do when `rtq` is not running |

`wait`, `run` and `events` end so that no command keeps the program file in use.
`rtq stop --for-update` returns once those that were running have ended.

If the update fails or you give it up, run `rtq start --end-update` too. A
forgotten one runs out an hour after `rtq` stopped, and the next command that
starts `rtq` then does.

## Checking the queue folder

```powershell
rtq check
```

`rtq check` reads the settings, every task with the files that belong to it, and
the run time history. It lists each thing that it cannot read and why, and then
ends with exit code 121. Elsewhere `rtq` leaves such a thing out and carries on,
with a warning in [its own log](#rtqs-own-log), so this is how to find out what
is missing. It changes nothing, starts nothing, works while `rtq` is running, and
shows no command line, variable or task output. A task's `output.log` is not
read, as any content is fine for it.

`--json` prints the same as `{"problems":[...]}`, each with its `file` in the
queue folder, the `line` in a file of one entry a line, and `why`.

## Logs, history and files

Everything is in the folder `.rtq` in your home folder:

| Path | Contents |
| --- | --- |
| `config.toml` | The settings |
| `history.jsonl` | Run times of successful tasks |
| `parts.jsonl` | Run times of their scripts and programs, under hashes rather than command lines |
| `tasks/<number>/output.log` | A task's output, normal and error output together |
| `tasks/<number>/task.json` | What was asked and how it went |
| `tasks/<number>/env_file.json` | The variables of [its env file](#env-files), if it had one, hidden values left out |
| `tasks/<number>/refusal.json` | A copy of the [refusal file](#refusing-commands) it was checked against, if there was one |
| `tasks/<number>/script.json` | A copy of [the script it ran](#the-script-of-a-task), if it named one, and of those it calls |
| `tasks/<number>/processes.json` | [The processes it started](#the-processes-of-a-task) |
| `tasks/<number>/usage.json` | [What it used of the computer](#what-a-task-used) |

Nothing is deleted unless you set a [limit](#settings).

**Secrets:** the values of a task's environment variables are saved in
`task.json` until it finishes, and can be read in its view on the web page. Its
command, its output, the copies of its scripts and the command lines of its
processes are kept for as long as the task is. Do not put passwords or tokens in
the command itself or in a script; see
[environment variables](#environment-variables).

Set `RTQ_HOME` to use another folder. Each folder is a separate queue with its
own background process, and separate queues do not wait for each other.

## rtq's own log

rtq writes what it did and what went wrong in it to `logs/rtq.log` in its
folder: starting and stopping, tasks added, started and ended, changed settings,
deletions made to stay within a limit, and warnings such as a file that could not
be saved or a tray icon that could not be shown. Tasks are named by their number.
Command lines, variables and task output are left out. The times are local, as
`2026-12-29 14:30:00`.

An update writes there too, in lines that start with `update:`, described under
[what an update writes to the log](#what-an-update-writes-to-the-log).

The `Logs` tab of the web page shows it, in local time, with new lines as they
come, and says which folder it is in. The old and new logs are read as one. The
tab opens at the end, and `Show older` goes further back.

At `rtq_log_mb` the log is renamed to `rtq.1.log`, then `rtq.2.log` and so on,
so the highest number is the newest of the older ones. Over `rtq_log_keep` the
lowest numbers are deleted.

## Windows and Linux

| | Windows | Linux |
| --- | --- | --- |
| Queue, commands and web page | Yes | Yes |
| Tray icon | Yes | No; use `rtq stop` or the web page |
| `--shell` runs in | `cmd` | `sh` |
| Tasks end if `rtq` crashes | Yes | No |

Windows and Linux are supported. macOS is not tested.

## Tell your agents

Add this to your agents' instruction file, for example `AGENTS.md`:

```markdown
## Heavy tasks go through rtq

Run builds, test suites, benchmarks and other heavy work through `rtq`, never
directly, so they take turns across all agents and worktrees.

- `rtq run --name "<short title>" --estimate <time> --timeout 2m -- <program> <args>`
- Exit code 124 means it is not finished. Run `rtq wait <number> --timeout 2m`
  again. Do not add the task a second time.
- If you can run commands in the background, the wait can run there.
- `--estimate` is optional. Leave it out when you have no idea.
- When a script has a temporary name, add `--key <stable name>`.
- Do not queue a task from inside another task: it would wait for itself.
```

## Common problems

**`unexpected argument ... found`.** The `--` before the program is missing. A
PowerShell function or script that passes arguments on can remove it; write it as
`'--'` there.

**A task never starts.** Look at `rtq list`. Another task is running, perhaps one
that hangs or waits for input it cannot get. `rtq cancel <number>` stops it.

**`cannot find the program`.** The program is not on the `PATH` of the terminal
that added the task. Commands built into a shell, such as `echo` or `dir`, need
`--shell`.

**`rtq is not running, so task <number> cannot progress`.** It was stopped while
you waited. `rtq start` starts it again.

**`rtq is being updated, so it is not started`.** Someone is
[updating it](#updating-rtq). The tasks you add are kept. If the update was given
up, run `rtq start --end-update`.

**`rtq stop` does not return.** It waits for the running task. `rtq stop --force`
stops at once, and `rtq start` takes the stop back.

**The page is not at port 7878.** Another program uses the port. `rtq web --print`
gives the right address.

**A task has no estimate although it ran before.** Only successful runs count,
and the key must be the same: same repository, folder and command.
