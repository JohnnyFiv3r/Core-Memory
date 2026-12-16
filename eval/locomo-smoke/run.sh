#!/usr/bin/env bash
# Runs one LoCoMo conversation through the engine with live models, then
# writes report.md. It spends real money, within the budgets in
# core-memory.toml. See README.md.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/../results.sh"

: "${CORE_MEMORY_DATABASE_URL:?set it to an empty PostgreSQL database the test may fill}"
if [ -z "${CORE_MEMORY_ANTHROPIC_KEY:-}" ]; then
  echo "run.sh: CORE_MEMORY_ANTHROPIC_KEY must hold an Anthropic API key" >&2
  exit 2
fi
bin=${CORE_MEMORY_BIN:-core-memory}
sample=${LOCOMO_SAMPLE:-conv-26}
max_minutes=${MAX_MINUTES:-120}
# Seconds a run waits before it looks again when nothing was due, and how
# many such runs in a row end the test.
pause=${PAUSE_SECONDS:-30}
quiet_limit=${QUIET_RUNS:-20}

# The budgets are per UTC day. A test that crossed midnight could spend two
# days' worth, so it starts only with enough of the day left.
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
  results_new_run locomo-smoke public
  trap results_finish EXIT
fi

data="$out/locomo10.json"
# The file this test was written against. A changed upstream file stops it.
want=79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4
if [ ! -f "$data" ]; then
  # Downloaded outside the run and checked first, so a response that is not the
  # corpus is never among the files a default run keeps.
  download=$(mktemp "${TMPDIR:-/tmp}/core-memory-locomo.XXXXXX")
  rc=0
  curl -fsSL --retry 3 -o "$download" \
    https://raw.githubusercontent.com/snap-research/locomo/main/data/locomo10.json || rc=$?
  # curl's own status stays the runner's, as it was before the download moved.
  if [ "$rc" -ne 0 ]; then
    rm -f -- "$download"
    exit "$rc"
  fi
  if ! echo "$want  $download" | sha256sum -c --quiet -; then
    rm -f -- "$download"
    exit 1
  fi
  # A copy cut short must not leave part of the corpus in the run.
  if ! cp -- "$download" "$data"; then
    rm -f -- "$download" "$data"
    exit 1
  fi
  rm -f -- "$download"
else
  echo "$want  $data" | sha256sum -c --quiet -
fi
python3 -I "$here/locomo_to_events.py" "$data" "$sample" locomo "$out/events.jsonl"

config="${confdir:-$out}/core-memory.toml"
cp "$here/core-memory.toml" "$config"
# READER_EFFORT, JUDGE_MODEL and JUDGE_EFFORT change the bindings, to
# compare models on the same conversation. See configure.py.
settings=()
[ -n "${READER_EFFORT:-}" ] && settings+=(--reader-effort "$READER_EFFORT")
[ -n "${JUDGE_MODEL:-}" ] && settings+=(--judge-model "$JUDGE_MODEL")
[ -n "${JUDGE_EFFORT:-}" ] && settings+=(--judge-effort "$JUDGE_EFFORT")
python3 -I "$here/configure.py" "$config" ${settings[@]+"${settings[@]}"}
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
cm scope add locomo --workspace smoke
# One allowance covers both bindings: they send to the same destination.
cm scope allow locomo --binding reader
cm ingest --input "$out/events.jsonl" >"$out/ingest.jsonl"

: >"$out/rounds.jsonl"
: >"$out/runs.log"
deadline=$(($(date -u +%s) + max_minutes * 60))
quiet=0
asked=0
why=""
while :; do
  if ! cm read run >"$out/last-rounds.jsonl" 2>"$out/last-run.log"; then
    echo "run.sh: read run failed; see last-run.log in the run's results" >&2
  fi
  cat "$out/last-rounds.jsonl" >>"$out/rounds.jsonl"
  cat "$out/last-run.log" >>"$out/runs.log"
  # Calls made, work still to do (ready or leased), whether no call can
  # succeed (the API turned a binding down (1), or the server's certificate
  # was not trusted (2)), and how much was set aside as failed.
  read -r calls owed rejected failed < <(python3 -I "$here/report.py" --left \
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
  # the checks, and the next round makes them. It does not ask twice in a
  # row: checks that were brought forward and not made count as quiet.
  asked_last=$asked
  asked=0
  if [ "$calls" -eq 0 ] && [ "$asked_last" -eq 0 ]; then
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
      asked=1
    fi
  fi
  if [ "$calls" -gt 0 ]; then
    quiet=0
  elif [ "$asked" -eq 0 ]; then
    quiet=$((quiet + 1))
  fi
  if [ "$quiet" -ge "$quiet_limit" ]; then
    why="nothing was due for $((quiet_limit * pause)) seconds"
    break
  fi
  if [ "$(date -u +%s)" -ge "$deadline" ]; then
    why="the time limit of $max_minutes minutes"
    break
  fi
  if [ "$calls" -eq 0 ] && [ "$asked" -eq 0 ]; then
    sleep "$pause"
  fi
done

cm read status >"$out/status.jsonl"
# Only the test's own scope: a workspace export would also write out
# any other scope that shares the workspace.
cm export --scope locomo >"$out/export.jsonl"
python3 -I "$here/report.py" "$out" "$why" >"$out/report.md"
# A default run is checked and kept before any of its files is printed.
if [ -n "$stage" ]; then
  rm -rf -- "$confdir"
  results_publish
fi
cat "$out/report.md"
