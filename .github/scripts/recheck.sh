#!/usr/bin/env bash
# After a push to main changed a file that current.sh names, for every open pull
# request into main whose checks passed or are running:
#
# - cancels the run that is going on, as its result will not count,
# - starts a run of ci.yml on main that tests the pull request rebased on it,
# - runs the job `rerun point` again, and so `checks` and `mutants` after it.
#   They see that main moved on and take the results of the new run.
#
# A pull request with a failed job gets no new run. One that changes the
# workflows gets none either, as the new run would use those of main: its
# `checks` fails until it is rebased.
#
# A run made before `rerun point` existed cannot wait for another, so its job
# `checks` is run again where it had passed, and fails.
#
# Needs GH_TOKEN, REPO and GITHUB_RUN_ID, as the `recheck` job in
# ci.yml has them.
set -euo pipefail

failed=0
# The id of the job named $1 among $jobs, only when it ended as $2 if given.
job() {
  awk -F '\t' -v name="$1" -v conclusion="${2:-}" \
    '$3 == name && (conclusion == "" || $2 == conclusion) { print $1; exit }' <<< "$jobs"
}
status_of() { gh api "repos/$REPO/actions/runs/$1" --jq .status; }

# A run made after the push that brought us here already has the new files.
pushed=$(gh api "repos/$REPO/actions/runs/$GITHUB_RUN_ID" --jq .created_at)
heads=$(gh pr list --repo "$REPO" --base main --state open --limit 500 \
  --json number,headRefOid,isDraft \
  --jq '.[] | select(.isDraft | not) | "\(.number) \(.headRefOid)"')
while read -r number head; do
  [ -n "$number" ] || continue
  run=$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$head&per_page=1" \
    --jq ".workflow_runs[] | select(.created_at < \"$pushed\") | .id")
  [ -n "$run" ] || continue
  status=$(status_of "$run")
  # One job a line: its id, how it ended and its name.
  jobs=$(gh api "repos/$REPO/actions/runs/$run/jobs?filter=latest&per_page=100" \
    --jq '.jobs[] | [.id, .conclusion // "none", .name] | @tsv')
  red=$(awk -F '\t' '$2 == "failure" || $2 == "timed_out"' <<< "$jobs")
  passed=$(job checks success)
  if [ -n "$red" ]; then
    # Left alone, but a check that passed would still let it merge.
    [ -n "$passed" ] || continue
  elif [ "$status" = completed ] && [ -z "$passed" ]; then
    continue
  fi

  if [ "$status" != completed ]; then
    echo "#$number: cancelling its run."
    # It may have ended since it was asked.
    gh api --silent --method POST "repos/$REPO/actions/runs/$run/cancel" || true
    # A job can be run again only once its run has ended.
    while [ "$(status_of "$run")" != completed ]; do
      sleep 10
    done
    jobs=$(gh api "repos/$REPO/actions/runs/$run/jobs?filter=latest&per_page=100" \
      --jq '.jobs[] | [.id, .conclusion // "none", .name] | @tsv')
  fi

  again=$(job 'rerun point')
  if [ -z "$again" ]; then
    # Only a check that passed lets a pull request merge.
    again=$(job checks success)
  elif [ -z "$red" ]; then
    files=$(gh api --paginate "repos/$REPO/pulls/$number/files" \
      --jq '.[] | .filename, (.previous_filename // empty)')
    if grep -q '^\.github/workflows/' <<< "$files"; then
      echo "#$number changes the workflows, so it has to be rebased by hand."
    # The main of now, which another push may have moved since this one.
    elif main=$(gh api "repos/$REPO/commits/main" --jq .sha) &&
      gh workflow run ci.yml --repo "$REPO" --ref main \
        -f pr="$number" -f head="$head" -f main="$main"; then
      echo "#$number is being tested on the new main."
    else
      echo "::error::#$number could not be tested on the new main. Rebase it."
      failed=1
    fi
  fi
  [ -n "$again" ] || continue
  # GitHub refuses to repeat a run older than 30 days.
  if ! gh api --silent --method POST "repos/$REPO/actions/jobs/$again/rerun"; then
    echo "::error::#$number still passes with the old CI files. Rebase it."
    failed=1
  fi
done <<< "$heads"
exit "$failed"
