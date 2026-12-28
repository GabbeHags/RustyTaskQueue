# Contributing to Rusty Task Queue

Thank you for helping. This describes how to report a problem and how a change
gets into `main`, for people and agents alike.

## Report a bug

Open a [GitHub issue](https://github.com/GabbeHags/RustyTaskQueue/issues) from the
[bug report template](.github/ISSUE_TEMPLATE/bug.md) with:

- what you did, as the `rtq` commands you ran
- what you expected, and what happened instead
- your operating system and `rtq --version`
- the task's log (`rtq logs <id>`) if a task is involved

Logs and command lines can hold secrets and private paths. Read them before you
post them.

## Suggest a change

Open an issue from the [change template](.github/ISSUE_TEMPLATE/change.md) that says
what problem you want solved and how to tell that it is.
Do this before writing a larger change, so the idea is agreed on first. A small
fix does not need an issue.

## Set up

You need a stable Rust toolchain and git. Pull requests are built and tested on
Windows and Linux, so code for one system must not break the other.

```powershell
git clone https://github.com/GabbeHags/RustyTaskQueue.git
```

```powershell
cargo build
```

[AGENTS.md](AGENTS.md) says what is in each file and which rules the design
depends on.

## Make the change

Only the repository owner can create branches here. Everyone else forks the
repository on GitHub, works on a branch in the fork and opens a pull request from
it to `main`.

1. Start a branch from an up-to-date `main`, named for the change (`task-view`,
   `fix-cancel-race`). Use a separate git worktree when other work is going on in
   the repository.
2. Keep the branch to one thing.
3. Add a test for each fix or feature. Unit tests sit next to the code; tests
   that run the real program are in `tests/cli.rs`. Parsers and the queue logic
   also have property tests, in a `properties` module of the same file, which try
   generated input. When one fails, proptest saves the case under
   `proptest-regressions/`: commit that file with the fix.
4. Keep each part in its crate (see `AGENTS.md`), and keep the README and
   `AGENTS.md` true.
5. Write comments that say why, not what.
6. `unsafe` belongs in `crates/rtq-sys` alone, and is forbidden everywhere else.
   Put a system call there behind a function that is safe to call, with a
   `SAFETY:` comment on each unsafe block that says why it holds.

## Check it

Builds and tests are heavy tasks. If you have `rtq` installed, run them through
it, so they take turns:

```powershell
rtq run --name "check rtq" --needs cpu -- cargo test
```

All of these must pass:

```powershell
cargo fmt --all --check
```

```powershell
cargo clippy --all-targets -- -D warnings
```

```powershell
cargo test
```

To try a change by hand, never use the queue you work with. Point `RTQ_HOME` at a
temporary folder, set a different `web_port` there, and set `RTQ_NO_TRAY=1`
unless you are testing the tray icon. Run `rtq stop` in that folder when you are
done.

A running `rtq` locks its program file. Before `cargo install --path .`, check
with `rtq list` that no task is running, then run `rtq stop`, which would
otherwise end that task.

### Mutation testing

This is optional and no pull request has to pass it.
[cargo-mutants](https://mutants.rs/) changes the code on purpose, one place at a
time, and reports the changes that no test notices. Only unit tests are run for
this, without the property tests, and the command line, tray icon and web crates
are not changed. Install it once:

```powershell
cargo install cargo-mutants --locked
```

Run it through the script, not as plain `cargo mutants`: the script gives the
changed program a home folder of its own, so a change to it cannot reach your
queue or settings.

```powershell
powershell -ExecutionPolicy Bypass -File scripts/mutants.ps1 -j 4
```

A whole run takes hours and holds the queue if it is one task. Queue it in 100
parts instead, so that other tasks get in between:

```powershell
New-Item -ItemType Directory -Force ../mutants-results
```

```powershell
0..99 | ForEach-Object { rtq submit --priority low --name "mutants $_/100" -- powershell -ExecutionPolicy Bypass -File scripts/mutants.ps1 -j 4 --shard "$_/100" --output "../mutants-results/$_" }
```

The changes no test noticed are then listed by:

```powershell
Get-Content ../mutants-results/*/mutants.out/missed.txt
```

To run one part only, give the script `--shard 0/100`, or any part up to
`99/100`. `-j` sets how many changes are tried at once, and
`--file crates/rtq-core/src/sched.rs` tries one file only. The script is for
Windows.

## Open a pull request

Say what changed and why, what you tried by hand, and what you did not check.
Link the issue with `Closes #<number>`. The
[pull request template](.github/pull_request_template.md) has a place for each.

`main` takes changes through pull requests only. The same checks run on each
one and must pass, and it needs the repository owner's approval. The owner cannot
approve their own pull requests, so they may merge those without one.

A change to documentation alone (Markdown files, `LICENSE`, `.gitignore` and
`CODEOWNERS`) is not tested: `checks` passes without running them.

The repository owner reviews and decides. Changes are merged by rebase, so each commit
lands on `main` as it is: keep them few, with subjects that say what they do. The
branch is deleted after the merge. Do not force-push `main`.

## Use of AI

AI agents may write changes here. Whoever submits a change answers for it: read
it, run the checks and say what you did not verify.

- Never add an AI assistant or tool as author, co-author or contributor: no
  `Co-Authored-By` lines, session links or "generated with" footers, in commits,
  pull requests, issues, comments or docs.
- Agents do not merge unless the owner asks.

## Conduct

Everyone who takes part follows the [code of conduct](CODE_OF_CONDUCT.md).

## License

Contributions are under the [GPL-3.0](LICENSE), the license of the project. Add
only dependencies whose licenses allow that.
