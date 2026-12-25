# Working on Rusty Task Queue

`rtq` makes heavy tasks take turns. It is used mostly by AI agents working in many
worktrees at once, and by the person watching them. Read [README.md](README.md)
for what it does.

## Commits

- The repository owner, GabbeHags, is the only author and committer. Never add an
  AI assistant or tool as author, co-author or contributor: no `Co-Authored-By`
  lines, session links or "generated with" footers, in commits, pull requests,
  comments or docs.
- One change per commit, with a subject that says what it does.
- The license is GPL-3.0. Add only dependencies whose licenses allow that.

## Build and check

Builds and tests are heavy tasks, so run them through `rtq`:

```powershell
rtq run --name "check rtq" --needs cpu -- cargo test
```

All of these must pass before a commit:

```powershell
cargo fmt --check
```

```powershell
cargo clippy --all-targets -- -D warnings
```

```powershell
cargo test
```

A running `rtq` locks its program file. Run `rtq stop` before
`cargo install --path .`, but first check with `rtq list` that no task is running,
because stopping ends it. Ask the user before stopping their `rtq`.

## Trying a change by hand

Never test against the user's own queue. Point `RTQ_HOME` at a temporary folder,
set a different `web_port` there, and set `RTQ_NO_TRAY=1` unless you are testing
the tray icon. Run `rtq stop` in that folder when you are done.

## Layout

| File | What is in it |
| --- | --- |
| `src/main.rs` | Command line |
| `src/client.rs` | What the commands do: submit, wait, cancel |
| `src/daemon.rs` | The background process and the scheduler |
| `src/sched.rs` | Which task goes next, and the queue as shown. No side effects |
| `src/store.rs` | Files under `~/.rtq`, settings and run time history |
| `src/platform.rs` | Everything that differs between operating systems |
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
- Windows comes first. Keep code for one system behind `cfg` so that others can
  be added.
- There is one lock for the whole machine. Tasks already say what they need, so
  that separate CPU, GPU and disk locks can come later.

## Style

Write comments that say why, not what. Keep the README and this file true when
behavior changes, and add a test for each fix or feature.
