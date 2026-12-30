#!/usr/bin/env bash
# Usage: title.sh <title>
#
# Fails, saying why, when the title of a pull request does not follow "Pull
# request titles" in CONTRIBUTING.md.
set -euo pipefail

types='feat|fix|perf|refactor|build|revert|docs|test|ci|style|chore'
scopes='core|cli|web|tray|sys|deps'
title_rule="^($types)(\(($scopes)\))?!?: [^[:space:]]"

title=$1
if ! [[ $title =~ $title_rule ]]; then
  echo "::error::\`$title\` is not \`<type>(<scope>): <what it does>\`, with a type of $types and, if any, a scope of $scopes"
  echo 'The rules are in CONTRIBUTING.md, under "Pull request titles".'
  exit 1
fi
echo "The title follows the rules."
