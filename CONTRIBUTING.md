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

## Pull request titles

The title of every pull request follows [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/),
and versions follow [Semantic Versioning 2.0.0](https://semver.org/). The type
says which number of the version a pull request raises:

```text
<type>(<scope>): <what the pull request does>
```

| Type | For | Raises |
| --- | --- | --- |
| `feat` | something new for whoever uses rtq | minor |
| `fix` | something that was wrong | patch |
| `perf` | the same, but faster or with less memory | patch |
| `refactor` | code that is written differently and does the same | patch |
| `build` | dependencies, Cargo files and build profiles | patch |
| `revert` | taking back an earlier change, named in the description | patch |
| `docs` | documentation alone | nothing |
| `test` | tests alone | nothing |
| `ci` | workflows and their scripts | nothing |
| `style` | formatting alone | nothing |
| `chore` | anything else that is not in the program | nothing |

- No other type is allowed. Types are written in lower case.
- The scope may be left out. Else it is `core`, `cli`, `web`, `tray`, `sys` or
  `deps`.
- A pull request that makes something that worked stop working has `!` before
  the colon, whatever its type, and says in its description what to do about
  it. It raises the major number, or the minor one before 1.0.
- A pull request with two types is split in two.

```text
feat(cli): search tasks by words that may be misspelled
fix(core): go back to the old version when the new one fails to start
feat(cli)!: let rtq stop finish the running task
```

What can break is: commands, options and exit codes; output made for programs,
such as `rtq events`; settings and the format of the config file; and what is
stored in the queue folder. The text that people read, the look of the web page
and the Rust code of the crates are not part of it.

CI checks the title. After changing a title that failed, run the failed jobs
again. Commit messages are not checked. GitHub's "Revert" button writes a title
without a type, so change it.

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

CI runs the tests with [cargo-nextest](https://nexte.st/), which is faster and
runs each test in a process of its own. It ends a test that has run for 3
minutes and names it: see [.config/nextest.toml](.config/nextest.toml). `cargo
test` is enough before you open a pull request.

To try a change by hand, never use the queue you work with. Point `RTQ_HOME` at a
temporary folder, set a different `web_port` there, and set `RTQ_NO_TRAY=1`
unless you are testing the tray icon. Run `rtq stop` in that folder when you are
done.

A running `rtq` locks its program file. Before `cargo install --path .`, run
`rtq stop --for-update`, which waits for the running task, keeps the waiting ones
and keeps `rtq` stopped. Run `rtq start --end-update` afterwards.

### The update from the latest release

On every pull request CI updates the latest release to the program of the pull
request, on Windows and Linux, or on one of them when only its code changed, and
`checks` needs it. It is left out when only the tests in `tests/` changed, as the
program is then the same. The new program is the one the release build of that system
made, and the check starts only when that build and the tests of the system have
passed. The old program is used, updated with its own `rtq update`, and the new
one used, while the check keeps its own record of which tasks should run, in
which order and with what result. It fails when a task or setting is lost or
changed, a task runs twice, never or out of turn, a command fails, `rtq check`
finds a problem, or rtq's log has a warning or an error.

To run it by hand with any two programs, built from different commits, you need
bash (Git Bash on Windows) and Python 3:

```sh
.github/scripts/update-check.sh <old program> <new program>
```

It works in a temporary folder of its own, with no tray icon, and leaves your
queue and settings alone. Some steps are always the same and the rest are made
from a seed, which it prints. Give the seed as a third argument to run the same
steps again. Add a seed that found a bug to `fixed_seeds` in the script, with
the fix.

A fault of the latest release, which a pull request cannot fix, goes in
[.github/update-known-faults](.github/update-known-faults).

### Mutation testing

[cargo-mutants](https://mutants.rs/) changes the code on purpose, one place at a
time, and reports the changes that no test notices. Only unit tests are run for
this, without the property tests, and the command line, tray icon and web crates
are not changed.

CI runs it on the lines a pull request changes: on Linux, and on Windows too when
it changes code that only Windows compiles. A change that no test notices shows
as a note on those lines and fails the `mutants` check, which has to pass before
a merge. A maintainer may merge without it, for example when the change makes no
difference to what the program does. Code that both systems share needs a test
that runs on Linux.

The mutants are counted after the tests, when a `.rs` file changed and the tests
of at least one system passed, and each system tries its own only when its tests
passed. So `mutants` fails when the tests of a system that has mutants to try
did not pass, and when the tests of both fail. With no `.rs` file changed outside
`tests/` there is nothing to try, and it passes.

A second push to a pull request does not try the mutants again that were caught
or did not compile before. A mutant that was missed or timed out is tried again,
and so is one whose line or column moved. When the pull request itself changes or
removes a line of the unit tests or a stored file between two pushes, every mutant
is tried again, as after a change to `.cargo/`, `.config/` or `scripts/mutants.*`.
Such a change on `main` does not count, so a mutant that only a test changed there
caught can go unnoticed. A mutant is recognised by its file, line, column and
description, so a rewrite of the code around one that was caught can go unnoticed
too. To try everything again, delete the caches of the pull request
whose names start with `mutants-`, under Actions, and push.

To run it yourself, install it once:

```powershell
cargo install cargo-mutants --locked
```

Run it through a script, not as plain `cargo mutants`: the script gives the
changed program a home folder of its own, so a change to it cannot reach your
queue or settings. Before it changes anything it runs the whole test suite, and
stops if a test fails. It does that once for each state of the code, so the
shards of one run do not repeat it.

```powershell
powershell -ExecutionPolicy Bypass -File scripts/mutants.ps1 -j 4
```

On Linux and macOS:

```sh
scripts/mutants.sh -j 4
```

A whole run takes hours. `-j` sets how many changes are tried at once, and
`--file crates/rtq-core/src/sched.rs` tries one file only. A run can also be
split into shards, such as `--shard 0/8`. The results are in `mutants.out/`.

## Open a pull request

Say what changed and why, what you tried by hand, and what you did not check.
Link the issue with `Closes #<number>`. The
[pull request template](.github/pull_request_template.md) has a place for each.

`main` takes changes through pull requests only. The same checks run on each
one and must pass, among them that its title follows the rules above, and it
needs the repository owner's approval. The owner cannot approve their own pull
requests, so they may merge those without one.

A draft is not tested: `checks` and `mutants` fail on it without running
anything. Marking it ready for review starts the tests.

A change to documentation alone (Markdown files, `LICENSE`, `.gitignore` and
`CODEOWNERS`) is not tested: `checks` passes once its title does. The same goes
for the files that no build or test of a pull request uses: `release.yml`,
`release-version.sh`, `new-majors.yml`, `new-majors.sh`, `dependabot.yml`,
`title.sh`, `recheck.sh`, `already-tested.sh`, `before-passed.sh`, `caches.sh`,
`notices.sh` and `.github/about.*`. A change to the last two is still checked by "licence
notices". A change only to code that one system compiles (`unix.rs`, `unix/`, `windows.rs`, `windows/`),
with or without documentation, is checked with clippy on both systems. The
release build, the tests and the update check run on that one alone.
A change only to the tests in `tests/` at the top of the repository, besides
those files, is checked with clippy and the tests on both systems, with no
release build and no update check.

A push to `main` leaves tests out only when `checks` passed on what `main` was
before it. When that commit failed, or is still being tested, the new one is
tested in full on both systems. The release builds and tests still going on for
the older commit are then cancelled, or not started when `main` had moved on
before they could be, so `checks` fails on it and it cannot be released. Running
all its jobs again tests it, and cancels nothing.

When `main` changes the workflows, `.github/actions/`, `.github/scripts/`, `scripts/`, `.cargo/`, `.config/`, a `Cargo.toml` or
`Cargo.lock`, the runs
going on for open pull requests into it are cancelled, and `checks` is run again
where it had passed and fails. Rebase on `main` to test it with the new files.
`release.yml`, `release-version.sh`, `new-majors.yml`, `new-majors.sh`,
`recheck.sh`, `already-tested.sh`, `before-passed.sh` and `caches.sh` are the
exception: no pull request check runs them.

The repository owner reviews and decides. Changes are merged by rebase, so each commit
lands on `main` as it is: keep them few, with subjects that say what they do. The
branch is deleted after the merge. Do not force-push `main`.

## Publish a release

Only the repository owner publishes releases, and agents only when the owner
asks. `rtq update` installs the latest one.

Nobody types a version number. The workflow raises the highest version that has a
tag by the biggest change in the titles of the pull requests merged since it (see
[Pull request titles](#pull-request-titles)), and builds the programs with that
number. With no title that raises it, there is nothing to release. The number in
`Cargo.toml` on `main` is not raised for a release. Only 1.0.0 is set there by
hand: a number higher than the one from the titles is the one released.

1. When the checks on `main` are done, start the workflow "Release", with the
   "Run workflow" button under Actions or with:

   ```powershell
   gh workflow run release.yml
   ```

2. Check that `rtq update` installs it: `rtq --version` shows the commit of the
   tag.

The workflow is the only way a release is made. It releases the newest commit of
`main`, and only when the checks on `main` passed for it. It runs no tests of its
own: what a release needs tested, `main` needs too.

It builds the program for each system and attaches them, their checksums,
`LICENSE` and `THIRD-PARTY-LICENSES.txt`, the licence notices of the
dependencies, and makes the tag `v<version>` last. A run that fails leaves no
tag, draft or release. The changelog of a release is the one GitHub generates:
the pull requests merged since the previous release, by their titles.

If a bad release gets out anyway, mark the one before it as the latest, as
`rtq update` installs what GitHub calls the latest, also when that is older. Then
release a fix with a higher version. A tag is never moved.

A tag alone is not a release, and neither is a draft or a prerelease.

To try an update before publishing, set `RTQ_RELEASES_URL` to a server of your
own. It answers there as GitHub does for the latest release, with `tag_name` and
`assets` that each have a `name` and a `browser_download_url`, and at
`commits/<tag>` beside it with the commit of the tag, as text.

## Use of AI

AI agents may write changes here. Whoever submits a change answers for it: read
it, run the checks and say what you did not verify.

- Never add an AI assistant or tool as author, co-author or contributor: no
  `Co-Authored-By` lines, session links or "generated with" footers, in commits,
  pull requests, issues, comments or docs.
- Agents do not merge unless the owner asks.

## New major versions of dependencies

Every Monday a workflow opens an issue for each crate we depend on that has a new
major version, or a new minor one before 1.0. A crate has at most one open issue,
which moves on to a still newer version, and a new issue links the closed ones.
Closing an issue keeps it from being opened again for that version.

## Conduct

Everyone who takes part follows the [code of conduct](CODE_OF_CONDUCT.md).

## License

Contributions are under the [GPL-3.0](LICENSE), the license of the project. Add
only dependencies whose licenses allow that. A license that is new here goes in
`.github/about.toml`, or the check "licence notices" fails; the notices of a
release are made from it. It runs on a pull request that changes a `Cargo.toml`,
`Cargo.lock` or what the notices are made with.
