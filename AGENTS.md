# Working on Rusty Task Queue

`rtq` makes heavy tasks take turns. It is used mostly by AI agents working in many
worktrees at once, and by the person watching them. Read [README.md](README.md)
for what it does.

## How to work

Follow [CONTRIBUTING.md](CONTRIBUTING.md): branches and pull requests, commit
rules, the checks that must pass, and how to try a change by hand. As an agent,
also:

- Credit no AI assistant or tool in anything you commit or post.
- Do not merge a pull request unless the user asks. Ask before every merge: the
  owner's account can merge without an approval, so nothing else stops you.
- Do not change the repository's rulesets unless the user asks.
- Do not stop the user's `rtq` without asking, and never test against their queue.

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
| `client.rs` | What a front end can ask for: submit, cancel, stop, the queue |
| `daemon.rs` | The background process and the scheduler |
| `sched.rs` | Which task goes next, and the queue as shown. No side effects |
| `store.rs` | Files under `~/.rtq`, settings and run time history |
| `ipc.rs` | Messages to and from the background process |

## Rules the design depends on

- Only one background process runs per queue. Starting another by hand says where
  the running one is; the starts that other commands make stay silent.
- The page opens only when asked for: `rtq web` or the tray icon.
- Nothing stops, merges or replaces a task by itself. A late task is only marked.
- A task keeps running when whoever submitted it goes away.
- Stopping `rtq` while tasks run or wait needs a yes, or `--yes`. A command never
  waits for an answer when there is no terminal.
- The web page shows tasks, changes settings and stops or restarts rtq. It cannot
  add, cancel or reorder tasks. Every setting has a description, listed in `Config::settings`.
- The web server answers local host names only, and takes changes only from its
  own page. Task text and logs are always shown as text, never as HTML.
- A task's environment may hold secrets. It is never shown, and it is removed
  from disk when the task finishes.
- Logs and run times are deleted only over a limit the user set, both unlimited by
  default. A change that deletes anything needs a yes first.
- `unsafe` lives only in `crates/rtq-sys`, which offers safe functions. The rest
  of the project forbids it.
- Windows comes first. Keep code for one system behind `cfg` so that others can
  be added.
- There is one lock for the whole machine. Tasks already say what they need, so
  that separate CPU, GPU and disk locks can come later.

## Style

Write comments that say why, not what.
