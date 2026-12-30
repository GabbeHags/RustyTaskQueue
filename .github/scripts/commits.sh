#!/usr/bin/env bash
# Usage: commits.sh <base> <head>
#
# Fails, saying which and why, when a commit of <head> that <base> does not have
# does not follow "Commits" in CONTRIBUTING.md. Merges are left out, as a rebase
# merge does not bring them to main.
set -euo pipefail

types='feat|fix|perf|refactor|build|revert|docs|test|ci|style|chore'
scopes='core|cli|web|tray|sys|deps'
subject_rule="^($types)(\(($scopes)\))?!?: [^[:space:]]"

commits=$(git rev-list --reverse --no-merges "$1..$2")
failed=0
for commit in $commits; do
  message=$(git log -1 --format=%B "$commit" | tr -d '\r')
  subject=${message%%$'\n'*}
  wrong=()
  [[ $subject =~ $subject_rule ]] ||
    wrong+=("the subject is not \`<type>(<scope>): <what it does>\`, with a type of $types and, if any, a scope of $scopes")
  [ -z "$(sed -n 2p <<< "$message")" ] ||
    wrong+=("an empty line goes between the subject and the body")
  # In lower case it would count for nothing, without a word.
  if grep -i '^breaking[ -]change:' <<< "$message" |
    grep -qvE '^BREAKING[ -]CHANGE: *[^ ]'; then
    wrong+=("write \`BREAKING CHANGE:\` in capitals, followed by what to do about it")
  fi
  if [[ $subject == revert* ]] && ! grep -qE '^Refs(:| #) *[^ ]' <<< "$message"; then
    wrong+=("a revert names the commit it takes back in a \`Refs:\` footer")
  fi
  for why in ${wrong[@]+"${wrong[@]}"}; do
    echo "::error::${commit:0:7} \`$subject\`: $why"
    failed=1
  done
done

if [ "$failed" = 1 ]; then
  echo 'The rules are in CONTRIBUTING.md, under "Commits".'
  exit 1
fi
echo "Every commit follows the rules."
