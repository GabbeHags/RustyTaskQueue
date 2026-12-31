#!/usr/bin/env bash
# Usage: already-tested.sh
#
# After a push to main, says in the outputs of its step that the tests can be
# left out (`skip`) when the push holds files that its pull request already
# tested. A rebase merge of a branch that already contained main does that.
#
# Needs GH_TOKEN, REPO, and BEFORE and AFTER, what main was before and after the
# push.
set -euo pipefail

retry=$(dirname "$0")/retry.sh

pr=$("$retry" gh api "repos/$REPO/commits/$AFTER/pulls" \
  --jq '.[] | select(.merge_commit_sha == env.AFTER) | "\(.number) \(.head.sha)"')
read -r number head <<< "$pr" || true
[ -n "$head" ] || { echo "No merged pull request ends here."; exit 0; }

# The pull request was tested merged into its base. That equals its
# head only if the head contains the base, so it must contain the
# main of today, which is newer than any base it was tested on.
status=$("$retry" gh api "repos/$REPO/compare/$BEFORE...$head" --jq .status)
[ "$status" = ahead ] || { echo "#$number was behind main."; exit 0; }

landed=$("$retry" gh api "repos/$REPO/git/commits/$AFTER" --jq .tree.sha)
proposed=$("$retry" gh api "repos/$REPO/git/commits/$head" --jq .tree.sha)
[ "$landed" = "$proposed" ] || { echo "main differs from #$number."; exit 0; }

# When the newest run that passed was started. A run that is repeated keeps this
# time, and also the commit it tested.
tested=$("$retry" gh api "repos/$REPO/actions/workflows/ci.yml/runs?event=pull_request&status=success&head_sha=$head" \
  --jq '[.workflow_runs[].created_at] | max // empty')
[ -n "$tested" ] || { echo "#$number has no successful run."; exit 0; }

# A run started while the pull request had another base may have tested it with
# commits that are not on main.
changed=$("$retry" gh api --paginate "repos/$REPO/issues/$number/timeline" \
  --jq '.[] | select(.event == "base_ref_changed" or .event == "automatic_base_change_succeeded") | .created_at' |
  sort | tail -n 1)
[[ -z "$changed" || "$changed" < "$tested" ]] ||
  { echo "#$number changed its base after its last successful run started."; exit 0; }

echo "#$number already tested these files."
echo "skip=true" >> "$GITHUB_OUTPUT"
