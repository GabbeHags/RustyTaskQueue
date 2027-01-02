# Working on Rusty Task Queue

`rtq` makes heavy tasks take turns. It is used mostly by AI agents working in many
worktrees at once, and by the person watching them. Read [README.md](README.md)
for what it does.

## How to work

Follow [CONTRIBUTING.md](CONTRIBUTING.md): branches and pull requests, their
titles, the checks that must pass, and how to try a change by hand. As an agent,
also:

- Credit no AI assistant or tool in anything you commit or post.
- Name every pull request `<type>(<scope>): <what it does>`, with the types and
  scopes under "Pull request titles" in CONTRIBUTING.md. Put `!` before the
  colon when something that worked stops working.
- Do not merge a pull request unless the user asks. Ask before every merge: the
  owner's account can merge without an approval, so nothing else stops you.
- Do not change the repository's rulesets unless the user asks.
- Do not stop or update the user's `rtq` without asking: others may have tasks in
  it. Never try your changes by hand against their queue.

## Builds and tests go through rtq

When `rtq` is installed, run builds, clippy and tests through it, so they take
turns with other work on the machine:

```powershell
rtq run --name "rtq: checks" --estimate 2m --timeout 9m --shell "cargo clippy --all-targets -- -D warnings && cargo test"
```

- Exit code 124 means it is not finished. Run `rtq wait <id> --timeout 9m`
  again; do not add the task a second time.
- The end of the output is printed. Add `--tail 200` to see more.
- Do not queue a task from inside another task: it would wait for itself. The
  tests are safe, as each uses a queue of its own.
- Keep `cargo install` outside `rtq`: it replaces the program that is running.

Without `rtq`, run the same commands directly.

## Layout

The project is a Cargo workspace. The front ends use `rtq-core` and not each
other, and the core knows nothing about them. `rtq-cli` puts them together, and
the package at the root builds that into the one program, `rtq`. The tests that
run the real program are in `tests/cli.rs`.

| Crate in `crates/` | What is in it |
| --- | --- |
| `rtq-core` | The queue: everything below |
| `rtq-cli` | The command line: arguments and what is printed |
| `rtq-web` | The web page and its server |
| `rtq-tray` | The tray icon |
| `rtq-sys` | The system calls, behind a safe interface. The only unsafe code |

| File in `rtq-core/src` | What is in it |
| --- | --- |
| `check.rs` | What of the queue folder cannot be read, for `rtq check` and an update. No changes |
| `client.rs` | What a front end can ask for: submit, resubmit, cancel, stop, the queue. While rtq is not running, the queue of the files gets the same inputs |
| `daemon.rs` | The background process: turns requests into inputs of the queue and carries out their effects |
| `daemon/run.rs` | One run as the daemon drives it: a type for each stage, from starting to recorded |
| `queue.rs` | The tasks by state and the one run. `apply` is the only way it changes. No side effects |
| `events.rs` | What happens to the queue, sent to whoever listens |
| `journal.rs` | rtq's own log: writing, rotating and reading it |
| `update.rs` | The record that rtq is being updated, and who still runs its program |
| `release.rs` | Which release is the latest one, asked of GitHub, and downloading its program |
| `upgrade.rs` | `rtq update`: the new program, trying the new program, putting it in place of the installed one and going back |
| `sched.rs` | Which task goes next, and the queue as shown. No side effects |
| `store.rs` | Files under `~/.rtq`, settings and run time history |
| `config_version.rs` | Reading a config file of an older version, and its backup |
| `formats.rs` | The version of each stored file, the steps between versions and why one cannot be read |
| `lookup.rs` | Which env file or other such file a task takes |
| `estimator.rs` | Asking the line given with `--estimator-shell` |
| `repeat.rs` | What the runs of a task given with `--repeat` add up to. No side effects |
| `launch.rs` | Starting a task or an estimator: the one way to run what the user named |
| `envfile.rs` | The format of an env file |
| `deny.rs` | The patterns of commands that are refused |
| `script.rs` | Which script a command runs, and reading it |
| `calls.rs` | The scripts that a script calls |
| `wrappers.rs` | What `start`, `nohup` and the like run, and where an `if` ends |
| `processes.rs` | The tree of processes a task has started |
| `search.rs` | Finding tasks by anything known about them, by words that may be misspelled or a regular expression. No side effects |
| `variables.rs` | Which variables `rtq` and a task's scripts change or use. No side effects |
| `usage.rs` | What a task used of the CPU, memory and GPUs over time |
| `graph.rs` | How far a task has got through its scripts. No side effects |
| `programs.rs` | The programs that the scripts of a task run, for the graph. No side effects |
| `chain.rs` | The commands of a line joined with `&&`, for the graph. No side effects |
| `compare.rs` | What differs between a resubmitted task and the old one. No side effects |
| `estimate.rs` | What scripts are expected to take, and what a run teaches. No side effects |
| `ipc.rs` | Messages to and from the background process |
| `platform.rs` | What differs between systems, with a file for each under `platform/` |
| `testing.rs` | What tests of several modules share: a temporary folder and its queue, tasks, generated input |

## Rules the design depends on

- A normal `rtq update` runs no other program than the new `rtq`; only `--dev`
  builds, with cargo.
- Only one background process runs per queue. Starting another by hand says where
  the running one is; the starts that other commands make stay silent.
- The page opens only when asked for: `rtq web` or the tray icon.
- Nothing stops, merges or replaces a task by itself. A late task is only marked.
  The one exception was asked for by whoever added it: a task with `--after` ends
  without running when the task it waits for does not succeed.
- A task keeps running when whoever submitted it goes away.
- `rtq stop` loses no task: it waits for the running one. Removing waiting tasks
  with `--clear` needs a yes, or `--yes`, unless `--force` is given too. A command
  never waits for an answer when there is no terminal.
- A new program runs no task and changes no file of the queue until the update has
  confirmed its first start, so that going back to the old one is always possible.
- While rtq is being updated nothing else starts it, tasks are still taken, and no
  command goes on running, as that would keep the program file in use. A
  forgotten update runs out.
- The web page shows tasks, changes settings and stops or restarts rtq. It cannot
  add, cancel or reorder tasks. Every setting has a description, listed in `Config::settings`.
- The web server answers local host names only, and takes changes only from its
  own page. Task text, scripts and logs are always shown as
  text, never as HTML.
- A task's environment may hold secrets. Only the web page's view of one task
  shows it, with values hidden where the name marks them as secret, and the
  values are removed from disk when the task finishes; the names are kept. Values
  given with `--env` or an env file are kept and shown, unless `--secret-env` or the name marks
  them as secret; hide those before anything is saved. The same holds for the
  command lines of a task's processes.
- rtq's own log holds task ids and settings, and no command line, variable or
  task output. Lines about an update also quote versions, commits, the program's
  path and error messages, and why `rtq check` could not read a file, which for
  `config.toml` may quote a setting. A line about a stored file that is left out quotes its
  path, its version and the system's error, and nothing that the file holds. Say
  what a new line in it may quote before adding it.
- Logs and run times are deleted only over a limit the user set, both unlimited by
  default. So are the older logs of rtq itself. A change that deletes anything needs a yes first.
- `unsafe` lives only in `crates/rtq-sys`, which offers safe functions. The rest
  of the project forbids it.
- Windows comes first. Code for one system is in a file of its own, such as
  `windows.rs` or `unix.rs`, so that others can be added. `cfg` for the system
  only picks that file, and the rest of the program asks through what the files
  share. In `rtq-core` that is `platform.rs`.
- There is one lock for the whole machine. Tasks already say what they need, so
  that separate CPU, GPU and disk locks can come later.

## Stored files have versions

Every file that rtq stores information in has a version, kept in `formats.rs`.
The logs, the lock files and `last_id` have none. A new file or kind of line
goes through `formats.rs` too.

- Raise the version of a file when older ones need converting, or when an older
  rtq would misread the new ones: a field that is renamed, removed or means
  something else, a new field without a default, or a new value of a stored
  enum. A new field with a default needs no new version.
- With a new version comes one step from the version before it, in `formats.rs`
  (for `config.toml`, in `config_version.rs`). A file goes through each step in
  turn, as people can skip releases.
- `crates/rtq-core/stored-files/` holds an example of each file, as released
  versions of rtq wrote it. Never change one to make a test pass. When a release
  adds a version or a field, add a folder of examples for that release.
- `daemon.json`, `update.json` and the messages in `ipc.rs` are read by the old
  program during an update. What an update uses in them may be added to but
  never removed or changed. So is what `rtq check --json` prints, which the old
  program reads from the new one.
- `rtq check` reads each kind of stored file: add a new one to `check.rs`.
- A file of a newer rtq is never written over or deleted. Its version is read
  from its start, so `format_version` stays the first key.

## Style

Write comments that say why, not what.
