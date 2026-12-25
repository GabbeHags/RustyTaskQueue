# Contributing

This is how work on Rusty Task Queue is done, by people and by agents alike.

## From idea to main

1. **Issue.** Larger work starts as a GitHub issue that says what is wanted and
   how to tell that it is done. A small fix does not need one.
2. **Branch.** Start from an up-to-date `main`, with one branch per change, named
   for it (`task-view`, `fix-cancel-race`). Use a separate git worktree when
   other work is going on in the repository.
3. **Change.** Keep it to one thing. Add a test for each fix or feature, and keep
   the README and `AGENTS.md` true.
4. **Check.** All the checks below pass.
5. **Pull request.** Say what changed and why, what you tried by hand, and what
   you did not check. Link the issue with `Closes #<number>`.
6. **Merge.** The repository owner decides. Squash merge into `main`, then delete
   the branch and its worktree. Agents do not merge unless the owner asks.

Never force-push `main`.

## Commits

- The repository owner, GabbeHags, is the only author and committer of work done
  with agents. Never add an AI assistant or tool as author, co-author or
  contributor: no `Co-Authored-By` lines, session links or "generated with"
  footers, in commits, pull requests, issues, comments or docs.
- The subject says what the commit does ("Add a task view to the web page").
- Contributions are under the GPL-3.0. Add only dependencies whose licenses
  allow that.

## Checks

Builds and tests are heavy tasks. Run them through `rtq`, so they take turns:

```powershell
rtq run --name "check rtq" --needs cpu -- cargo test
```

All of these must pass:

```powershell
cargo fmt --check
```

```powershell
cargo clippy --all-targets -- -D warnings
```

```powershell
cargo test
```

## Trying a change by hand

Never test against the queue you use for real work. Point `RTQ_HOME` at a
temporary folder, set a different `web_port` there, and set `RTQ_NO_TRAY=1`
unless you are testing the tray icon. Run `rtq stop` in that folder when you are
done.

A running `rtq` locks its program file. Before installing a new version with
`cargo install --path .`, check with `rtq list` that no task is running, then run
`rtq stop`, which would otherwise end that task.
