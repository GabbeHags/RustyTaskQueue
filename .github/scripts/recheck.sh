#!/usr/bin/env bash
# For every open pull request into main, after a push to main changed a file that
# current.sh names: cancels the run that is going on, as its result will not count, and runs the
# job `checks` again where it had passed. A re-run uses the workflow and the commit of
# the run it repeats, so the job fails until the pull request gets a new run: by
# a push to it, or by updating its branch.
#
# Needs GH_TOKEN and REPO, as the `recheck` job in ci.yml sets them.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

failed=0
# A run made after the push that brought us here already has the new files.
pushed=$("$retry" gh api "repos/$REPO/actions/runs/$GITHUB_RUN_ID" --jq .created_at)
heads=$("$retry" gh pr list --repo "$REPO" --base main --state open --limit 500 \
  --json number,headRefOid --jq '.[] | "\(.number) \(.headRefOid)"')
while read -r number head; do
  [ -n "$number" ] || continue
  run=$("$retry" gh api "repos/$REPO/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$head&per_page=1" \
    --jq ".workflow_runs[] | select(.created_at < \"$pushed\") | .id")
  [ -n "$run" ] || continue
  if [ "$("$retry" gh api "repos/$REPO/actions/runs/$run" --jq .status)" != completed ]; then
    echo "#$number: cancelling its run."
    # It may have ended since it was asked.
    "$retry" gh api --silent --method POST "repos/$REPO/actions/runs/$run/cancel" || true
    # A job can be run again only once its run has ended. One that does not end is
    # given up on, so that the other pull requests are still looked at.
    waited=0
    while [ "$("$retry" gh api "repos/$REPO/actions/runs/$run" --jq .status)" != completed ]; do
      if [ "$waited" -ge 300 ]; then
        echo "::error::#$number: its cancelled run has not ended. Rebase it."
        failed=1
        continue 2
      fi
      sleep 10
      waited=$((waited + 10))
    done
  fi
  # Only a check that passed lets a pull request merge.
  job=$("$retry" gh api "repos/$REPO/actions/runs/$run/jobs?filter=latest&per_page=100" \
    --jq '.jobs[] | select(.name == "checks" and .conclusion == "success") | .id')
  [ -n "$job" ] || continue
  # GitHub refuses to repeat a run older than 30 days.
  if "$retry" gh api --silent --method POST "repos/$REPO/actions/jobs/$job/rerun"; then
    echo "#$number is being checked again."
  else
    echo "::error::#$number still passes with the old CI files. Rebase it."
    failed=1
  fi
done <<< "$heads"
exit "$failed"
