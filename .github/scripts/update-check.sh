#!/usr/bin/env bash
# Usage: update-check.sh <old program> <new program> [seed]
#
# Uses the old rtq, updates it to the new one with its own `rtq update`, uses the
# new one, and fails when anything is wrong. A server on this computer offers the
# new program as the latest release; nothing else is replaced.
#
# The steps are a fixed set and random ones made from the seed, which is printed.
# Without a seed, the fixed seeds run and then a new one. Everything is in a
# temporary folder, so the queue, settings and tray icon of whoever runs it are
# left alone. Needs Python 3.
#
# OLD_RELEASE is the tag of the release that the old program is, if it is one:
# the faults in ../update-known-faults are for that release.
set -euo pipefail

# Seeds that found a bug, added with its fix.
fixed_seeds=()

if [ $# -lt 2 ]; then
  echo "usage: update-check.sh <old program> <new program> [seed]" >&2
  exit 2
fi
if [ $# -lt 3 ]; then
  for seed in "${fixed_seeds[@]}" $((RANDOM * 32768 + RANDOM)); do
    "$BASH" "$0" "$1" "$2" "$seed"
  done
  exit 0
fi
seed=$3
[[ $seed =~ ^[0-9]+$ ]] || { echo "the seed has to be a number" >&2; exit 2; }
echo "seed $seed"

python=python3
"$python" -c '' 2> /dev/null || python=python
here=$(cd "$(dirname "$0")" && pwd)

# A path as both this shell and a Windows program read it.
native() {
  if command -v cygpath > /dev/null; then cygpath -m "$1"; else echo "$1"; fi
}

suffix=
asset=rtq-x86_64-linux
if [[ $(uname -s) != Linux ]]; then
  suffix=.exe
  asset=rtq-x86_64-windows.exe
fi

work=$(native "$(mktemp -d)")
export RTQ_HOME=$work/home RTQ_NO_TRAY=1
rtq=$work/bin/rtq$suffix
events=$work/events
shell=$(native "$BASH")
mkdir -p "$RTQ_HOME" "$work/bin" "$work/site/releases" "$work/site/commits"
cp "$1" "$rtq"
cp "$2" "$work/site/$asset"
cp "$2" "$work/new$suffix"
chmod +x "$rtq" "$work/new$suffix"
: > "$events"

server=
updating=
cleanup() {
  local gates
  for gates in "$work"/gate*.wanted; do
    if [ -e "$gates" ]; then touch "${gates%.wanted}"; fi
  done
  if [ -n "$updating" ]; then kill "$updating" 2> /dev/null || true; fi
  timeout 30 "$rtq" stop --force --clear --yes > /dev/null 2>&1 || true
  if [ -n "$server" ]; then kill "$server" 2> /dev/null || true; fi
  # On Windows a program that just ended can hold its file a moment longer.
  rm -rf "$work" 2> /dev/null || { sleep 2; rm -rf "$work" || true; }
}
trap cleanup EXIT

# --- what went wrong ---------------------------------------------------------

steps=()
step() {
  # Without the temporary folder, so that a seed gives the same lines.
  local text=$*
  steps+=("${text//"$work"\//}")
  echo "- ${steps[-1]}"
}

# rtq's logs, oldest first.
logs() {
  local n
  for n in $(ls "$RTQ_HOME/logs" 2> /dev/null | sed -n 's/^rtq\.\([0-9]*\)\.log$/\1/p' | sort -n); do
    cat "$RTQ_HOME/logs/rtq.$n.log"
  done
  if [ -e "$RTQ_HOME/logs/rtq.log" ]; then cat "$RTQ_HOME/logs/rtq.log"; fi
}

# The faults that the latest release is known to have.
known=()
known_release=
while IFS= read -r line; do
  case $line in
    '' | '#'*) ;;
    'release '*) known_release=${line#release } ;;
    *) known+=("$line") ;;
  esac
done < <(tr -d '\r' < "$here/../update-known-faults")

is_known() {
  local fault
  for fault in ${known[@]+"${known[@]}"}; do
    [ "$fault" = "$1" ] && return 0
  done
  return 1
}

fail() {
  if [ ${#steps[@]} -gt 0 ] && is_known "${steps[-1]}"; then
    echo "Known fault of the latest release, so not counted: $*"
    return 0
  fi
  echo "::error::update check failed with seed $seed: $*"
  echo "--- steps"
  printf '%s\n' "${steps[@]}"
  echo "--- rtq's log"
  logs
  echo "--- the same again: .github/scripts/update-check.sh <old program> <new program> $seed"
  exit 1
}

if [ -n "$known_release" ] && [ "$known_release" != "${OLD_RELEASE:-}" ]; then
  fail ".github/update-known-faults is for $known_release, and the old program is ${OLD_RELEASE:-no release}: empty the list"
fi
if [ ${#known[@]} -gt 0 ] && [ -z "$known_release" ]; then
  fail ".github/update-known-faults has to name the release that the faults are of"
fi

# --- rtq ---------------------------------------------------------------------

# Runs rtq with a time limit. Leaves what it printed in OUT and ERR and its exit
# code in CODE. Files, not pipes: a background process that rtq starts would hold
# a pipe open.
run() {
  CODE=0
  timeout 60 "$rtq" "$@" < /dev/null > "$work/out" 2> "$work/err" || CODE=$?
  OUT=$(tr -d '\r' < "$work/out")
  ERR=$(tr -d '\r' < "$work/err")
}

# The same, for a command that should work.
ok() {
  run "$@"
  [ "$CODE" = 0 ] || fail "rtq $* ended with $CODE: $OUT $ERR"
}

# Prints a field of the JSON in a file, nothing when it is null. A dot in the
# name goes into an object.
field() {
  "$python" -c '
import json, sys
value = json.load(open(sys.argv[1], encoding="utf-8"))
for name in sys.argv[2].split("."):
    value = (value or {}).get(name)
if value is not None:
    print(value)
' "$1" "$2" | tr -d '\r'
}

# Fails unless each of these fields of the first status is the same in the second.
same_task() {
  "$python" -c '
import json, sys
old, new = (json.load(open(path, encoding="utf-8")) for path in sys.argv[1:3])
fields = ["id", "title", "command", "rtq_command", "priority", "set_env", "cwd", "needs",
          "submitted_ms", "started_ms", "finished_ms", "exit_code", "note",
          "waited_secs", "run_secs"]
if old.get("state") not in ("queued", "running"):
    fields.append("state")
else:
    fields = [f for f in fields if f not in ("waited_secs", "run_secs", "note")]
for f in fields:
    if old.get(f) is not None and old[f] != new.get(f):
        sys.exit(f"{f} was {old[f]!r} and is {new.get(f)!r}")
' "$1" "$2"
}

# --- the record of what should be true ---------------------------------------

last=0        # the number of the newest task
gate=         # the task that holds the queue, if one does
normal=()     # waiting behind it
low=()        # waiting behind it, with low priority
expected=()   # the lines that the tasks write as they start and end
declare -A exit_of state_of

cat > "$work/task.sh" << END
#!/usr/bin/env bash
# Usage: task.sh <number> <exit code> <how long: -, sleep, or a file to wait for>
echo "start \$1" >> "$events"
echo "out \$1 \${CHECK:-}"
case \$3 in
  -) ;;
  sleep) sleep 2 ;;
  *)
    : > "\$3.wanted"
    for _ in {1..3000}; do
      [ -e "\$3" ] && break
      sleep 0.1
    done
    ;;
esac
echo "end \$1" >> "$events"
exit "\$2"
END

# Adds a task: add <exit code> <how long> [options of submit].
add() {
  local code=$1 how=$2
  shift 2
  last=$((last + 1))
  step "submit task $last, exit $code, $how $*"
  ok submit --name "task $last" "$@" -- "$shell" "$work/task.sh" "$last" "$code" "$how"
  [ "$OUT" = "$last" ] || fail "the new task should be $last, not '$OUT'"
  exit_of[$last]=$code
  state_of[$last]=waiting
}

# Where a task goes: behind the gate, or it runs at once.
queued() {
  if [ -z "$gate" ]; then
    expected+=("start $last" "end $last")
    finished "$last"
  elif [[ " $* " == *" --priority low "* ]]; then
    low+=("$last")
  else
    normal+=("$last")
  fi
}

# A task that runs or waits: task <exit code> <how long> [options].
task() {
  add "$@"
  shift 2
  queued "$@"
}

# Waits for a task and checks its exit code, state and output.
finished() {
  local id=$1 code=${exit_of[$1]}
  step "wait for task $id"
  run wait "$id"
  [ "$CODE" = "$code" ] || fail "waiting for task $id gave $CODE, not $code: $ERR"
  state_of[$id]=done
  ok status "$id" --json
  local state=succeeded
  [ "$code" = 0 ] || state=failed
  [ "$(field "$work/out" state)" = "$state" ] || fail "task $id is not $state: $OUT"
  [ "$(field "$work/out" exit_code)" = "$code" ] || fail "task $id has not exit code $code: $OUT"
  ok logs "$id"
  [[ $OUT == *"out $id "* ]] || fail "the output of task $id is wrong: $OUT"
}

wait_for_line() {
  for _ in {1..300}; do
    grep -qx "$1" "$events" && return 0
    sleep 0.1
  done
  fail "no '$1' within 30 seconds"
}

close_gate() {
  local file=$work/gate$((last + 1))
  add 0 "$file"
  gate=$last
  expected+=("start $gate")
  wait_for_line "start $gate"
}

# Everything that waited runs: in the order added, low priority ones last.
drain() {
  local id order=(${normal[@]+"${normal[@]}"} ${low[@]+"${low[@]}"})
  normal=()
  low=()
  for id in ${order[@]+"${order[@]}"}; do
    expected+=("start $id" "end $id")
  done
  for id in ${order[@]+"${order[@]}"}; do
    finished "$id"
  done
}

open_gate() {
  local id=$gate
  step "let task $id end"
  touch "$work/gate$id"
  expected+=("end $id")
  gate=
  finished "$id"
  drain
}

cancel() {
  local id=$1 kept waiting
  step "cancel task $id"
  ok cancel "$id"
  state_of[$id]=cancelled
  run wait "$id"
  [ "$CODE" = 125 ] || fail "waiting for the cancelled task $id gave $CODE: $ERR"
  if [ "$id" = "$gate" ]; then
    gate=
    drain
    return
  fi
  kept=()
  for waiting in ${normal[@]+"${normal[@]}"}; do
    [ "$waiting" = "$id" ] || kept+=("$waiting")
  done
  normal=(${kept[@]+"${kept[@]}"})
  kept=()
  for waiting in ${low[@]+"${low[@]}"}; do
    [ "$waiting" = "$id" ] || kept+=("$waiting")
  done
  low=(${kept[@]+"${kept[@]}"})
}

set_setting() {
  step "config set $1 $2"
  ok config set --yes "$1" "$2"
  ok config
  grep -q "^$1 = " <<< "$OUT" || fail "rtq config does not show $1"
}

restart() {
  step "stop and start"
  ok stop
  ok start
}

# --- random steps ------------------------------------------------------------

state=$seed
# Leaves a number below $1 in R. Not $RANDOM: its numbers differ between
# versions of bash.
pick() {
  state=$(((state * 1103515245 + 12345) % 2147483648))
  R=$(((state >> 16) % $1))
}

random_step() {
  local codes=(0 0 0 1 3) code options=() keys=(aging web_refresh_secs web_log_mb
    keep_logs_gb keep_history rtq_log_mb) values waiting id
  pick 12
  case $R in
    0 | 1 | 2 | 3)
      pick ${#codes[@]}
      code=${codes[$R]}
      pick 4
      [ "$R" != 0 ] || options+=(--priority low)
      pick 3
      [ "$R" != 0 ] || options+=(--key "key$R")
      pick 3
      [ "$R" != 0 ] || options+=(--env "CHECK=value$last")
      task "$code" - ${options[@]+"${options[@]}"}
      ;;
    4) [ -n "$gate" ] && open_gate || close_gate ;;
    5)
      if [ -n "$gate" ]; then
        waiting=("$gate" ${normal[@]+"${normal[@]}"} ${low[@]+"${low[@]}"})
        pick ${#waiting[@]}
        cancel "${waiting[$R]}"
      fi
      ;;
    6)
      if [ "$last" -gt 0 ]; then
        pick "$last"
        id=$((R + 1))
        [ "${state_of[$id]}" != done ] || finished "$id"
      fi
      ;;
    7 | 8)
      pick ${#keys[@]}
      id=${keys[$R]}
      case $id in
        aging) values=(0 0.5 2) ;;
        web_refresh_secs) values=(0 10 60) ;;
        web_log_mb) values=(0 1 10) ;;
        keep_logs_gb) values=(0 1.5) ;;
        keep_history) values=(0 1000) ;;
        # Small enough to start older logs.
        rtq_log_mb) values=(0 0.001 1) ;;
      esac
      pick ${#values[@]}
      set_setting "$id" "${values[$R]}"
      ;;
    9) [ -n "$gate" ] || restart ;;
    10)
      step "list and search"
      ok list
      ok list --json
      ok search task
      ;;
    11)
      if [ "$last" -gt 0 ]; then
        pick "$last"
        step "status of task $((R + 1))"
        ok status "$((R + 1))"
      fi
      ;;
  esac
}

random_steps() {
  pick 15
  local count=$((R + 15)) i
  for ((i = 0; i < count; i++)); do
    random_step
  done
  [ -z "$gate" ] || open_gate
}

# --- the check ---------------------------------------------------------------

version_of() { "$1" --version | tr -d '\r' | sed 's/^rtq //'; }
old_version=$(version_of "$rtq")
new_version=$(version_of "$work/new$suffix")
echo "from $old_version to $new_version"

step "set up the old rtq"
port=$("$python" -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])' | tr -d '\r')
set_setting web_port "$port"
# First in, first out, so that the order is known.
set_setting order fifo
set_setting aging 2.5
set_setting web_refresh_secs 10
: > "$work/env"
set_setting env_file "$work/env"
ok start

task 0 -
task 3 - --priority low
task 0 sleep --key hist
task 0 sleep --key hist
close_gate
task 0 -
task 0 -
cancel "$last"
open_gate
restart
random_steps
# The settings of the random steps are kept, apart from these.
set_setting aging 2.5
set_setting web_refresh_secs 10

step "leave one task running and some waiting"
close_gate
task 0 - --env CHECK=kept
env_task=$last
task 0 - --priority low
task 3 -
task 0 sleep --key hist
ok status "$last" --json
# What the runs of the key alone say. expected_secs is not that: it comes from
# the run times of the script's lines, which all the tasks here share.
history_before=$(field "$work/out" own_estimates.history_secs)
[ "${history_before:-0}" -gt 0 ] || fail "the old rtq has no run time for a key that has run: $OUT"
# It does not run, so that the key has the same runs after the update. A run
# would also hide a history that the update lost.
cancel "$last"

ok config
grep '^[a-z_]* = ' <<< "$OUT" > "$work/config.before"
mkdir "$work/before"
for ((id = 1; id <= last; id++)); do
  ok status "$id" --json
  cp "$work/out" "$work/before/$id"
done

step "rtq update"
commit=$(sed -n 's/.*(\([0-9a-f]*\)).*/\1/p' <<< "$new_version")
"$python" -u -m http.server 0 --bind 127.0.0.1 --directory "$work/site" > "$work/server" 2>&1 &
server=$!
for _ in {1..300}; do
  served=$(sed -n 's/.* port \([0-9]*\) .*/\1/p' "$work/server")
  [ -n "$served" ] && break
  sleep 0.1
done
[ -n "$served" ] || fail "the server for the new program did not start: $(cat "$work/server")"
base=http://127.0.0.1:$served
# A tag that no release has, so that nothing of it is taken for granted.
tag=v999.0.0
printf '%s\n' "${commit:-0000000}" > "$work/site/commits/$tag"
(cd "$work/site" && { sha256sum "$asset" > "$asset.sha256"; })
cat > "$work/site/releases/latest" << END
{"tag_name":"$tag","assets":[
{"name":"$asset","browser_download_url":"$base/$asset"},
{"name":"$asset.sha256","browser_download_url":"$base/$asset.sha256"}]}
END
RTQ_RELEASES_URL=$base/releases/latest timeout 180 "$rtq" update \
  < /dev/null > "$work/update" 2>&1 &
updating=$!
# Once it asks rtq to stop, a task added is kept for after the update.
for _ in {1..600}; do
  run list --json
  [ -n "$(field "$work/out" stopping)" ] && break
  kill -0 "$updating" 2> /dev/null || fail "rtq update ended early: $(cat "$work/update")"
  sleep 0.1
done
[ -n "$(field "$work/out" stopping)" ] || fail "rtq update did not ask rtq to stop: $(cat "$work/update")"
add 0 -
queued
step "let task $gate end"
touch "$work/gate$gate"
expected+=("end $gate")
CODE=0
wait "$updating" || CODE=$?
updating=
cat "$work/update"
[ "$CODE" = 0 ] || fail "rtq update ended with $CODE: $(cat "$work/update")"

step "check what the update left"
[ "$(version_of "$rtq")" = "$new_version" ] || fail "rtq --version is $(version_of "$rtq"), not $new_version"
running=$(field "$RTQ_HOME/daemon.json" version)
[ "$running" = "$new_version" ] || fail "the background process is $running, not $new_version"
finished "$gate"
gate=
drain
ok config
while IFS= read -r line; do
  grep -qxF -- "$line" <<< "$OUT" ||
    fail "a setting was '$line' and is now '$(grep "^${line%% = *} = " <<< "$OUT" || true)'"
done < "$work/config.before"
for before in "$work"/before/*; do
  id=${before##*/}
  ok status "$id" --json
  why=$(same_task "$before" "$work/out" 2>&1) || fail "task $id changed: $why"
  if [ "${state_of[$id]}" = done ]; then
    ok logs "$id"
    [[ $OUT == *"out $id "* ]] || fail "the output of task $id is lost: $OUT"
  fi
done
ok logs "$env_task"
[[ $OUT == *"out $env_task kept"* ]] || fail "task $env_task lost its variable: $OUT"

step "use the new rtq"
task 0 -
task 3 - --priority low
close_gate
task 0 sleep --key hist
ok status "$last" --json
history_after=$(field "$work/out" own_estimates.history_secs)
# No task of this key has run since, so it is the same to the second.
if [ "$history_after" != "$history_before" ]; then
  fail "the run time of a key was $history_before s and is ${history_after:-unknown}"
fi
task 0 -
cancel "$last"
open_gate
restart
random_steps

step "rtq check"
ok check
step "stop"
ok stop

step "compare what ran with what should have"
printf '%s\n' "${expected[@]}" > "$work/expected"
tr -d '\r' < "$events" > "$work/ran"
differs=$(diff "$work/expected" "$work/ran") || fail "the tasks did not run as they should (< expected, > ran):
$differs"

step "read rtq's log"
while IFS= read -r line; do
  is_known "$line" || fail "rtq's log has: $line"
done < <(logs | tr -d '\r' | sed -n 's/^[0-9-]* [0-9:]* \(\(warning\|error\) .*\)$/\1/p')
ended=$(logs | grep ' update: ' | tail -n 1)
[[ $ended == *" update: succeeded"* ]] || fail "the last line of the update is: $ended"

echo "The update from $old_version to $new_version worked. Seed $seed, ${#steps[@]} steps."
