#!/usr/bin/env bash
# Usage: rebase.sh <number> <head>
#
# In a checkout of main with its history, rebases the commit <head> of pull
# request <number> onto main and checks out the result merged into main, which is
# how a run for a pull request finds its checkout: HEAD^1 is main. Nothing is
# pushed. Fails when the rebase has a conflict.
#
# All in braces, so that bash has read it before the checkout changes the file.
{
  set -euo pipefail

  export GIT_AUTHOR_NAME=ci GIT_AUTHOR_EMAIL=ci@localhost
  export GIT_COMMITTER_NAME=ci GIT_COMMITTER_EMAIL=ci@localhost
  main=$(git rev-parse HEAD)
  git fetch --quiet origin "pull/$1/head"
  git checkout --quiet --detach "$2"
  if ! git rebase --quiet "$main"; then
    echo "::error::#$1 has a conflict when rebased on main. Rebase it by hand."
    exit 1
  fi
  merged=$(git commit-tree -p "$main" -p HEAD -m "#$1 on main" 'HEAD^{tree}')
  git checkout --quiet --detach "$merged"
  exit 0
}
