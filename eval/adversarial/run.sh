#!/usr/bin/env bash
# Runs the hard cases in cases.toml through the engine with live models, as
# the LoCoMo smoke test does and with its config, then scores what was
# stored. It spends real money, within the budgets in
# ../locomo-smoke/core-memory.toml. See README.md.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/../results.sh"
smoke="$here/../locomo-smoke"

: "${CORE_MEMORY_DATABASE_URL:?set it to an empty PostgreSQL database the test may fill}"
if [ -z "${CORE_MEMORY_ANTHROPIC_KEY:-}" ]; then
  echo "run.sh: CORE_MEMORY_ANTHROPIC_KEY must hold an Anthropic API key" >&2
  exit 2
fi
bin=${CORE_MEMORY_BIN:-core-memory}
max_minutes=${MAX_MINUTES:-60}
# Independent runs of the cases, each in a scope and workspace of its own, so
# no run's beads are judged with another's. The judge's budget of a day holds
# five.
repeats=${REPEATS:-1}
case "$repeats" in
  [1-5]) ;;
  *) echo "run.sh: REPEATS must be 1 to 5" >&2; exit 2 ;;
esac
pause=${PAUSE_SECONDS:-30}
quiet_limit=${QUIET_RUNS:-20}

# The budgets are per UTC day; see ../locomo-smoke/run.sh.
left_in_day=$((86400 - $(date -u +%s) % 86400))
if [ "$left_in_day" -lt $(((max_minutes + 30) * 60)) ]; then
  echo "run.sh: less than $((max_minutes + 30)) minutes are left in the UTC day; start after midnight UTC" >&2
  exit 2
fi

if [ -n "${1:-}" ]; then
  out=$1
  mkdir -p "$out"
  out=$(cd "$out" && pwd)
  stage=
  confdir=
else
  results_refuse_unsafe_settings
  results_root
  results_new_run adversarial synthetic
  trap results_finish EXIT
fi

config="${confdir:-$out}/core-memory.toml"
cp "$smoke/core-memory.toml" "$config"
# READER_ONLY=1 reads the messages and judges nothing, for a few cents: to
# compare readers. READER_EFFORT sets the reader's reasoning_effort;
# JUDGE_MODEL and JUDGE_EFFORT set the judge's model and effort, to compare
# judges. See ../locomo-smoke/configure.py.
reader_only=${READER_ONLY:-0}
settings=()
[ "$reader_only" = "1" ] && settings+=(--reader-only)
[ -n "${READER_EFFORT:-}" ] && settings+=(--reader-effort "$READER_EFFORT")
[ -n "${JUDGE_MODEL:-}" ] && settings+=(--judge-model "$JUDGE_MODEL")
[ -n "${JUDGE_EFFORT:-}" ] && settings+=(--judge-effort "$JUDGE_EFFORT")
# The cases stand apart in time so that each thread is judged on its own:
# cases_to_events.py puts twenty days between threads. The engine shows a
# judge the nearest memories however old they are, unless `window_ms` says
# otherwise, so the judge here is given seven days. JUDGE_WINDOW_MS=none
# runs with the engine's default instead: every thread is then read beside
# the memories of the threads before it, which no arrow should join.
window=${JUDGE_WINDOW_MS:-604800000}
[ "$reader_only" != "1" ] && [ "$window" != "none" ] && settings+=(--judge-window-ms "$window")
# TRIAGE_MODEL puts a triage before the judge: that model sorts the new
# memories, and the judge reads those it keeps. TRIAGE_EFFORT sets its
# reasoning_effort. The run then also writes triage.md: what was passed
# over, and what became of the messages the cases mark for it.
triage=${TRIAGE_MODEL:-}
[ -n "$triage" ] && settings+=(--triage-model "$triage")
[ -n "${TRIAGE_EFFORT:-}" ] && settings+=(--triage-effort "$TRIAGE_EFFORT")
python3 -I "$smoke/configure.py" "$config" ${settings[@]+"${settings[@]}"}
if [ -n "${MODELS_CA_FILE:-}" ]; then
  printf '\n[models]\nca_file = "%s"\n' "$MODELS_CA_FILE" >>"$config"
fi
cm() { "$bin" --config "$config" "$@"; }

cm check >"$out/check.jsonl"
cm migrate
# The test's guarantees (what it keeps, what it sends to a model) hold only
# for a database that holds nothing else, so a used one is refused before any
# scope is made or any model is called.
scopes=$(cm scope list | wc -l)
if [ "$scopes" -ne 0 ]; then
  echo "run.sh: the database already holds $scopes scope(s); use an empty one, as CORE_MEMORY_DATABASE_URL says" >&2
  exit 2
fi
: >"$out/ingest.jsonl"
for i in $(seq 1 "$repeats"); do
  scope="adversarial-$i"
  python3 -I "$here/cases_to_events.py" "$here/cases.toml" "$scope" "$out/events-$i.jsonl"
  cm scope add "$scope" --workspace "$scope"
  # One allowance covers every binding: they send to the same destination.
  cm scope allow "$scope" --binding reader
  cm ingest --input "$out/events-$i.jsonl" >>"$out/ingest.jsonl"
done

: >"$out/rounds.jsonl"
: >"$out/runs.log"
deadline=$(($(date -u +%s) + max_minutes * 60))
quiet=0
why=""
while :; do
  if ! cm read run >"$out/last-rounds.jsonl" 2>"$out/last-run.log"; then
    echo "run.sh: read run failed; see last-run.log in the run's results" >&2
  fi
  cat "$out/last-rounds.jsonl" >>"$out/rounds.jsonl"
  cat "$out/last-run.log" >>"$out/runs.log"
  read -r calls owed rejected failed < <(python3 -I "$smoke/report.py" --left \
    "$out/last-run.log" "$out/last-rounds.jsonl")
  # An empty queue can hold work set aside as failed, and a run's last
  # attempt empties it too, so a fault is named before the queue is judged.
  if [ "$rejected" -eq 2 ]; then
    why="the model server's TLS certificate was not trusted, so nothing was sent: \
set MODELS_CA_FILE to the certificate authority of the proxy or gateway that re-signs it"
    break
  fi
  if [ "$rejected" -eq 1 ]; then
    why="the API turned the key or a model down; see runs.log"
    break
  fi
  if [ "$owed" -eq 0 ]; then
    if [ "$failed" -eq 0 ]; then
      why="everything was read and judged"
    elif [ "$failed" -eq 1 ]; then
      why="the queue is empty, but 1 item was set aside as failed; see report.md"
    else
      why="the queue is empty, but $failed items were set aside as failed; see report.md"
    fi
    break
  fi
  # An arrow that would end a memory is held, and its check waits a day so
  # that it can be shown what was said next. This run is its own
  # maintenance pass: once nothing else is left for the judge, it asks for
  # the checks, and the next round makes them.
  if [ "$calls" -eq 0 ]; then
    checks=$(cm read status | python3 -I -c '
import json, sys
work = {}
for line in sys.stdin:
    if line.strip():
        row = json.loads(line); work[row.get("work")] = row
judge = work.get("judge", {}); held = work.get("second_read", {})
waiting = held.get("ready", 0) and not (judge.get("ready", 0) or judge.get("leased", 0))
print(1 if waiting else 0)')
    if [ "$checks" -eq 1 ] && [ "$(cm read checks | python3 -I -c 'import json, sys; print(json.loads(sys.stdin.readline())["checks_due"])')" -gt 0 ]; then
      continue
    fi
  fi
  if [ "$calls" -eq 0 ]; then
    quiet=$((quiet + 1))
  else
    quiet=0
  fi
  if [ "$quiet" -ge "$quiet_limit" ]; then
    why="nothing was due for $((quiet_limit * pause)) seconds"
    break
  fi
  if [ "$(date -u +%s)" -ge "$deadline" ]; then
    why="the time limit of $max_minutes minutes"
    break
  fi
  if [ "$calls" -eq 0 ]; then
    sleep "$pause"
  fi
done

cm read status >"$out/status.jsonl"
: >"$out/export.jsonl"
for i in $(seq 1 "$repeats"); do
  cm export --scope "adversarial-$i" >>"$out/export.jsonl"
done
python3 -I "$smoke/report.py" "$out" "$why" >"$out/report.md"
only=()
if [ "$reader_only" = "1" ]; then
  only=(--reader-only)
fi
# ${only[@]+...}: an empty array is "unbound" to bash before 4.4 under set -u.
# A refusal (stderr) goes into score.md too, and set -e must not skip report.md.
status=0
python3 -I "$here/score.py" ${only[@]+"${only[@]}"} "$here/cases.toml" "$out/export.jsonl" >"$out/score.md" 2>&1 || status=$?
# What a triage passed over is not in an export: it is read from the
# database. A fault here is written into triage.md and does not fail the run.
if [ -n "$triage" ]; then
  if python3 -I "$here/triage.py" dump "$out/triage.jsonl" 2>"$out/triage.md"; then
    python3 -I "$here/triage.py" report "$here/cases.toml" "$out/export.jsonl" "$out/triage.jsonl" \
      >"$out/triage.md" 2>&1 || true
  fi
fi
# A default run is checked and kept before any of its files is printed.
if [ -n "$stage" ]; then
  rm -rf -- "$confdir"
  results_publish
fi
cat "$out/score.md"
if [ -n "$triage" ]; then
  echo
  cat "$out/triage.md"
fi
echo
cat "$out/report.md"
exit "$status"
