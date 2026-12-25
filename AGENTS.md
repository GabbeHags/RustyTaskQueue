# Working on Rusty Task Queue

`rtq` makes heavy tasks take turns. It is used mostly by AI agents working in many
worktrees at once, and by the person watching them. Read [README.md](README.md)
for what it does.

## How to work

Follow [CONTRIBUTING.md](CONTRIBUTING.md): branches and pull requests, commit
rules, the checks that must pass, and how to try a change by hand. As an agent,
also:

- Credit no AI assistant or tool in anything you commit or post.
- Do not merge a pull request unless the user asks.
- Do not stop the user's `rtq` without asking, and never test against their queue.

## Layout

| File | What is in it |
| --- | --- |
| `src/main.rs` | Command line |
| `src/client.rs` | What the commands do: submit, wait, cancel |
| `src/daemon.rs` | The background process and the scheduler |
| `src/sched.rs` | Which task goes next, and the queue as shown. No side effects |
| `src/store.rs` | Files under `~/.rtq`, settings and run time history |
| `crates/rtq-sys` | The system calls, behind a safe interface. The only unsafe code |
| `src/ipc.rs` | Messages between the command line and the background process |
| `src/web.rs`, `src/web/index.html` | The web page |
| `src/tray.rs` | The tray icon |
| `tests/cli.rs` | Tests that run the real program |

## Rules the design depends on

- Nothing stops, merges or replaces a task by itself. A late task is only marked.
- A task keeps running when whoever submitted it goes away.
- The web page shows tasks and changes settings. It cannot add, stop or reorder
  tasks. Every setting has a description, listed in `Config::settings`.
- The web server answers local host names only, and takes changes only from its
  own page. Task text and logs are always shown as text, never as HTML.
- A task's environment may hold secrets. It is never shown, and it is removed
  from disk when the task finishes.
- Logs are not deleted automatically.
- `unsafe` lives only in `crates/rtq-sys`, which offers safe functions. The rest
  of the project forbids it.
- Windows comes first. Keep code for one system behind `cfg` so that others can
  be added.
- There is one lock for the whole machine. Tasks already say what they need, so
  that separate CPU, GPU and disk locks can come later.

## Style

Write comments that say why, not what.
