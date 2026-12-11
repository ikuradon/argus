#!/usr/bin/env bash
# deploy/maintenance/weekly-meta-check.sh: the weekly stopped-store check (D46). The real script runs
# against stub docker/date/sleep commands on a fake clock.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo=$PWD
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-maintenance.XXXXXX")
trap 'rm -r -- "$work"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

mkdir -p "$work/bin" "$work/compose/maintenance" "$work/metrics"
cat >"$work/bin/date" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  +%s) cat "$FAKE_CLOCK" ;;
  *"-u +%Y"*) /usr/bin/date -u --date="@$(cat "$FAKE_CLOCK")" +%Y-%m-%dT%H:%M:%SZ ;;
  *) exec /usr/bin/date "$@" ;;
esac
STUB
cat >"$work/bin/sleep" <<'STUB'
#!/usr/bin/env bash
echo $(($(cat "$FAKE_CLOCK") + ${1%%.*})) >"$FAKE_CLOCK"
STUB
cat >"$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
now=$(cat "$FAKE_CLOCK")
echo "$now docker $*" >>"$FAKE_LOG"
advance() { echo $((now + $1)) >"$FAKE_CLOCK"; }
case " $* " in
  *" ps "*"-aq ingest"*) echo ingest-container ;;
  *" ps "*"-q ingest"*)
    [[ ! -e $FAKE_RUNNING ]] || echo ingest-container
    ;;
  *" stop "*)
    rm -f "$FAKE_RUNNING"
    advance 5
    ;;
  *" inspect "*)
    if [[ $* == *State.StartedAt* ]]; then
      # The new container's start, to the millisecond, like Docker reports it.
      started=$(<"$FAKE_STARTED_MS")
      /usr/bin/date -u --date="@${started%???}.${started: -3}" +%Y-%m-%dT%H:%M:%S.%3NZ
    else
      echo "${INGEST_EXIT:-0}"
    fi
    ;;
  *" run "*" meta-check"*)
    advance "${CHECK_SECONDS:-420}"
    # The check runs against a stopped store.
    [[ ! -e $FAKE_RUNNING ]] || { echo 'meta-check ran while ingest was running' >&2; exit 99; }
    exit "${CHECK_EXIT:-0}"
    ;;
  *" up -d ingest"*)
    if [[ ${START_FAILS:-0} != 1 ]]; then
      : >"$FAKE_RUNNING"
      # An earlier readiness line stamped in the same second as this start, but before it.
      [[ ${OLD_READY_SAME_SECOND:-0} != 1 ]] ||
        echo "$((now * 1000 + 100)) {\"fields\":{\"phase\":\"writer_ready\"}}" >>"$FAKE_CONTAINER_LOG"
      # The container starts START_MS milliseconds into the second. It logs its readiness
      # READY_AFTER seconds after that (0: at once), and `up` returns UP_TAKES seconds after the
      # start. READY_AFTER=none logs no readiness at all.
      start_ms=$((now * 1000 + ${START_MS:-0}))
      echo "$start_ms" >"$FAKE_STARTED_MS"
      [[ ${READY_AFTER:-3} == none ]] ||
        echo "$((start_ms + ${READY_AFTER:-3} * 1000)) {\"fields\":{\"phase\":\"writer_ready\"}}" >>"$FAKE_CONTAINER_LOG"
      advance "${UP_TAKES:-2}"
    fi
    ;;
  *" logs "*)
    # Honour --since like Compose does: only lines logged at or after the boundary.
    since=
    prev=
    for argument in "$@"; do
      [[ $prev != --since ]] || since=$argument
      prev=$argument
    done
    boundary=0
    [[ -z $since ]] || boundary=$(/usr/bin/date -u --date="$since" +%s%3N)
    while read -r at line; do
      ((at >= boundary)) || continue
      # A line stamped in the future has not been logged yet.
      ((at <= $(cat "$FAKE_CLOCK") * 1000)) || continue
      echo "$line"
      # Compose keeps writing after the readiness line: a lot of newer output follows it, so a
      # reader that closes the pipe early gets SIGPIPE.
      if [[ $line == *writer_ready* && -n ${LOG_NOISE:-} ]]; then
        for ((i = 0; i < LOG_NOISE; i++)); do
          echo '{"fields":{"phase":"relay_event","padding":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}}'
        done
      fi
    done <"$FAKE_CONTAINER_LOG"
    ;;
esac
exit 0
STUB
chmod +x "$work/bin/"*

export FAKE_CLOCK=$work/clock FAKE_LOG=$work/log FAKE_RUNNING=$work/running FAKE_CONTAINER_LOG=$work/container.log FAKE_STARTED_MS=$work/started-ms
export ARGUS_COMPOSE_DIR=$work/compose ARGUS_METRICS_DIR=$work/metrics ARGUS_MAINTENANCE_DIR=$work/compose/maintenance
export ARGUS_MAINTENANCE_READY_SECONDS=20
base=$(/usr/bin/date -u --date='2026-12-07 00:00:00' +%s)
prom=$work/metrics/argus-maintenance.prom

run_step() {
  # $1 seconds after 00:00 UTC, then environment assignments for the stubs
  echo $((base + $1)) >"$FAKE_CLOCK"
  : >"$FAKE_LOG"
  : >"$FAKE_RUNNING"
  # The container log already holds the readiness line of the start before this step.
  echo "$(((base + $1 - 86400) * 1000)) {\"fields\":{\"phase\":\"writer_ready\"}}" >"$FAKE_CONTAINER_LOG"
  set +e
  env "${@:2}" PATH="$work/bin:$PATH" bash deploy/maintenance/weekly-meta-check.sh >"$work/out" 2>&1
  status=$?
  set -e
}

metric() { awk -v name="$1" '$1 == name {print $2}' "$prom"; }
expect() { [[ $(metric "$1") == "$2" ]] || fail "$1 is $(metric "$1"), expected $2: $(<"$work/out")"; }

at=$((17 * 3600 + 5 * 60)) # 17:05 UTC = 02:05 JST

# 1. In the window: stop with the grace period, check on the stopped store, start, success metrics.
run_step "$at" INGEST_EXIT=0
[[ $status == 0 ]] || fail "a healthy step must exit 0, got $status: $(<"$work/out")"
stop=$(grep -nE ' stop ' "$FAKE_LOG" | head -n 1) || fail 'ingest was never stopped'
[[ $stop =~ ' -t 60 ' ]] || fail "ingest stop does not use -t 60: $stop"
order=$(grep -oE ' (stop|run|up) ' "$FAKE_LOG" | tr -d ' \n')
[[ $order == stoprunup ]] || fail "expected stop, check, start in this order, got $order"
expect argus_maintenance_meta_check_runs_total 1
expect argus_maintenance_meta_check_failures_total 0
expect argus_maintenance_meta_check_last_result 1
expect argus_maintenance_meta_check_in_progress 0
expect argus_maintenance_meta_check_last_success_timestamp_seconds "$(metric argus_maintenance_meta_check_last_run_timestamp_seconds)"
expect argus_maintenance_meta_check_last_duration_seconds 420
(($(metric argus_maintenance_ingest_down_seconds) >= 425)) || fail 'the downtime is not reported'

# 2. A failed check: exit 1, failure counted and visible, ingest started again anyway.
run_step "$at" CHECK_EXIT=1
[[ $status == 1 ]] || fail "a failed check must exit 1, got $status"
expect argus_maintenance_meta_check_runs_total 2
expect argus_maintenance_meta_check_failures_total 1
expect argus_maintenance_meta_check_last_result 0
expect argus_maintenance_meta_check_in_progress 0
grep -q ' up -d ingest' "$FAKE_LOG" || fail 'ingest is not started again after a failed check'
success_after_failure=$(metric argus_maintenance_meta_check_last_success_timestamp_seconds)

# 3. A step where ingest does not come back is a failure too.
run_step "$at" START_FAILS=1
[[ $status == 1 ]] || fail "ingest that does not come back must exit 1, got $status"
expect argus_maintenance_meta_check_failures_total 2
expect argus_maintenance_meta_check_last_success_timestamp_seconds "$success_after_failure"

# 4. A step is also recorded when the script is interrupted midway (the stop fails).
echo $((base + at)) >"$FAKE_CLOCK"
: >"$FAKE_LOG"
: >"$FAKE_RUNNING"
set +e
env DOCKER_STOP_FAILS=1 PATH="$work/bin:$PATH" bash -c '
  docker() { if [[ " $* " == *" stop "* ]]; then return 1; fi; command docker "$@"; }
  export -f docker
  bash deploy/maintenance/weekly-meta-check.sh' >"$work/out" 2>&1
status=$?
set -e
[[ $status == 1 ]] || fail "a failed stop must exit 1, got $status: $(<"$work/out")"
expect argus_maintenance_meta_check_in_progress 0
expect argus_maintenance_meta_check_failures_total 3

# 5. Outside the window, or too late in it, nothing is touched and the step exits 75.
for seconds in $((16 * 3600)) $((20 * 3600 + 60)) $((18 * 3600 + 31 * 60)); do
  run_step "$seconds"
  [[ $status == 75 ]] || fail "outside the window ($seconds) must exit 75, got $status"
  if grep -qE ' (stop|run|up) ' "$FAKE_LOG"; then fail "a skipped step touched ingest ($seconds)"; fi
done
expect argus_maintenance_meta_check_skipped_total 3
expect argus_maintenance_meta_check_in_progress 0

# 6. Ingest that is not running is left alone.
echo $((base + at)) >"$FAKE_CLOCK"
: >"$FAKE_LOG"
rm -f "$FAKE_RUNNING"
set +e
env PATH="$work/bin:$PATH" bash deploy/maintenance/weekly-meta-check.sh >"$work/out" 2>&1
status=$?
set -e
[[ $status == 75 ]] || fail "a stopped ingest must be skipped with 75, got $status"
if grep -qE ' (stop|run|up) ' "$FAKE_LOG"; then fail 'a step started or stopped ingest that was not running'; fi

# 6b. A fast ingest that logged writer_ready before `up` returned is a healthy restart. A readiness
# line from the start before the step (older than the stop) must not count, nor must a missing one.
run_step "$at" READY_AFTER=0 UP_TAKES=5
[[ $status == 0 ]] || fail "a fast writer_ready must count as ready, got $status: $(<"$work/out")"
expect argus_maintenance_meta_check_last_result 1

# 6b2. Compose keeps writing after the readiness line. A reader that stops at the first match and
# closes the pipe must not turn a healthy readiness into a failed poll (SIGPIPE under pipefail).
run_step "$at" READY_AFTER=0 LOG_NOISE=30000
[[ $status == 0 ]] || fail "readiness followed by a lot of output must count, got $status: $(<"$work/out")"
expect argus_maintenance_meta_check_last_result 1

# 6b3. A start within the same wall-clock second as an earlier readiness line: only a line logged
# by the new container counts, so the earlier line (same second, before the start) must not.
run_step "$at" OLD_READY_SAME_SECOND=1 START_MS=600 READY_AFTER=none
[[ $status == 1 ]] || fail "an earlier readiness line from the same second must not count, got $status"
expect argus_maintenance_meta_check_last_result 0
run_step "$at" OLD_READY_SAME_SECOND=1 START_MS=600 READY_AFTER=0
[[ $status == 0 ]] || fail "the new container's own readiness line must count, got $status: $(<"$work/out")"

# 6b4. Only an old writer_ready line, and no new one: not ready. This failed step is also the state
# the restore tests below start from.
run_step "$at" START_SILENT=1 READY_AFTER=100000
[[ $status == 1 ]] || fail "only an old writer_ready line must not count as ready, got $status"
expect argus_maintenance_meta_check_last_result 0

# 6c. Metrics are restored from the persistent state at boot (/run is cleared), and an install
# without any state starts its missed-run grace period instead of looking like an old success.
rm -f "$prom"
echo $((base + at)) >"$FAKE_CLOCK"
: >"$FAKE_LOG"
PATH="$work/bin:$PATH" bash deploy/maintenance/weekly-meta-check.sh --restore-metrics
[[ -f $prom ]] || fail 'the metrics were not restored'
expect argus_maintenance_meta_check_in_progress 0
expect argus_maintenance_meta_check_last_result 0
if [[ -s $FAKE_LOG ]]; then fail 'restoring metrics touched docker'; fi
last_success=$(metric argus_maintenance_meta_check_last_success_timestamp_seconds)
((last_success > 0)) || fail 'the restored last success is lost'
rm -f "$prom" "$work/compose/maintenance/meta-check.state"
PATH="$work/bin:$PATH" bash deploy/maintenance/weekly-meta-check.sh --restore-metrics
expect argus_maintenance_meta_check_last_success_timestamp_seconds $((base + at))
expect argus_maintenance_meta_check_runs_total 0

# 7. The late edge of the window: the last start that leaves the margin.
run_step $((20 * 3600 - 5400 - 1))
[[ $status == 0 ]] || fail "the last start in the window must run, got $status: $(<"$work/out")"
echo 'maintenance-meta-check: ok'
