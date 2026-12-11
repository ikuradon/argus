#!/usr/bin/env bash
# Weekly maintenance step (D46): graceful stop of ingest, the full metadata integrity check on a
# copy of the stopped store, then ingest started again. Meant for the host scheduler (a systemd
# timer, see docs/runbook.md, "The weekly maintenance step"); it can also be run by hand.
#
# The step runs inside the night window of the monthly reconcile (17:00-20:00 UTC by default, which
# is 02:00-05:00 JST) and only early enough in it that the restarted ingest still has
# ARGUS_MAINTENANCE_MARGIN_SECONDS of the window left. Outside that it does nothing and exits 75.
#
# `--restore-metrics` only rewrites the metrics file from the persistent state, without touching
# ingest. Run it at boot (argus-meta-check-metrics.service): /run is cleared by a reboot, and a
# missing series would otherwise hide a missed step. An install without any state starts the
# missed-run grace period (the "last success" is the install time).
#
# Exit status: 0 the check passed and ingest is running again; 1 the check failed, or ingest did
# not come back; 75 skipped (outside the window, ingest not running, another step running).
#
# Metrics are written, atomically, to $ARGUS_METRICS_DIR/argus-maintenance.prom (the directory
# Alloy's textfile collector reads, see deploy/alloy/README.md). The counters live in
# $ARGUS_MAINTENANCE_DIR/meta-check.state so that they survive a reboot of /run.
set -euo pipefail
umask 027

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
dir=${ARGUS_COMPOSE_DIR:-$(cd -- "$here/.." && pwd)}
compose=${ARGUS_COMPOSE_FILE:-compose.yaml}
metrics_dir=${ARGUS_METRICS_DIR:-/run/argus-metrics}
work=${ARGUS_MAINTENANCE_DIR:-$dir/maintenance}
window_start=${ARGUS_MAINTENANCE_WINDOW_UTC_START:-17}
window_end=${ARGUS_MAINTENANCE_WINDOW_UTC_END:-20}
margin=${ARGUS_MAINTENANCE_MARGIN_SECONDS:-5400}
stop_grace=${ARGUS_MAINTENANCE_STOP_GRACE:-60}
ready_wait=${ARGUS_MAINTENANCE_READY_SECONDS:-300}
force=0
restore=0
case ${1:-} in
--force) force=1 ;;
--restore-metrics) restore=1 ;;
'') ;;
*)
  echo "usage: $0 [--force | --restore-metrics]" >&2
  exit 2
  ;;
esac

cd -- "$dir"
mkdir -p -- "$work" "$metrics_dir"
exec 9>"$work/lock"
flock -n 9 || {
  echo 'another maintenance step is running' >&2
  exit 75
}

dc() { docker compose -f "$compose" "$@"; }

# --- persistent state: counters and the last results -------------------------------------------
runs=0 failures=0 skipped=0 last_success=0 last_run=0 last_result=1 last_seconds=0 last_down=0 last_started=0
state=$work/meta-check.state
# shellcheck disable=SC1090
[[ ! -f $state ]] || . "$state"

started=$last_started
in_progress=0
if [[ ! -f $state ]]; then
  last_success=$(date +%s)
fi
write_metrics() {
  local tmp
  tmp=$(mktemp -- "$metrics_dir/.argus-maintenance.XXXXXX")
  cat >"$tmp" <<METRICS
# HELP argus_maintenance_meta_check_runs_total Weekly stopped-store metadata checks that ran to a result.
# TYPE argus_maintenance_meta_check_runs_total counter
argus_maintenance_meta_check_runs_total $runs
# HELP argus_maintenance_meta_check_failures_total Weekly checks that failed (check failed, or ingest did not come back).
# TYPE argus_maintenance_meta_check_failures_total counter
argus_maintenance_meta_check_failures_total $failures
# HELP argus_maintenance_meta_check_skipped_total Weekly steps that were skipped without touching ingest.
# TYPE argus_maintenance_meta_check_skipped_total counter
argus_maintenance_meta_check_skipped_total $skipped
# HELP argus_maintenance_meta_check_last_success_timestamp_seconds UNIX time of the last weekly step that passed and restarted ingest.
# TYPE argus_maintenance_meta_check_last_success_timestamp_seconds gauge
argus_maintenance_meta_check_last_success_timestamp_seconds $last_success
# HELP argus_maintenance_meta_check_last_run_timestamp_seconds UNIX time the last weekly step finished (any result).
# TYPE argus_maintenance_meta_check_last_run_timestamp_seconds gauge
argus_maintenance_meta_check_last_run_timestamp_seconds $last_run
# HELP argus_maintenance_meta_check_last_result 1 if the last weekly step passed, 0 if it failed.
# TYPE argus_maintenance_meta_check_last_result gauge
argus_maintenance_meta_check_last_result $last_result
# HELP argus_maintenance_meta_check_last_duration_seconds Seconds the last check on the copy took.
# TYPE argus_maintenance_meta_check_last_duration_seconds gauge
argus_maintenance_meta_check_last_duration_seconds $last_seconds
# HELP argus_maintenance_ingest_down_seconds Seconds ingest was down in the last weekly step (stop until ready again).
# TYPE argus_maintenance_ingest_down_seconds gauge
argus_maintenance_ingest_down_seconds $last_down
# HELP argus_maintenance_meta_check_in_progress 1 while a weekly step has ingest stopped.
# TYPE argus_maintenance_meta_check_in_progress gauge
argus_maintenance_meta_check_in_progress $in_progress
# HELP argus_maintenance_meta_check_started_timestamp_seconds UNIX time the current or last weekly step started.
# TYPE argus_maintenance_meta_check_started_timestamp_seconds gauge
argus_maintenance_meta_check_started_timestamp_seconds $started
METRICS
  chmod 0644 "$tmp"
  mv -f -- "$tmp" "$metrics_dir/argus-maintenance.prom"
}
write_state() {
  local tmp
  tmp=$(mktemp -- "$work/.state.XXXXXX")
  printf 'runs=%s failures=%s skipped=%s last_success=%s last_run=%s last_result=%s last_seconds=%s last_down=%s last_started=%s\n' \
    "$runs" "$failures" "$skipped" "$last_success" "$last_run" "$last_result" "$last_seconds" "$last_down" "$started" >"$tmp"
  mv -f -- "$tmp" "$state"
}

skip() {
  echo "skipped: $1" >&2
  skipped=$((skipped + 1))
  last_run=$(date +%s)
  write_state
  write_metrics
  exit 75
}

if ((restore)); then
  write_state
  write_metrics
  exit 0
fi

# --- preconditions: inside the window, with room left for the monthly reconcile ------------------
now=$(date +%s)
if ((!force)); then
  second_of_day=$((now % 86400))
  ((second_of_day >= window_start * 3600 && second_of_day < window_end * 3600 - margin)) ||
    skip "outside the night window or too late in it (${window_start}:00-${window_end}:00 UTC, ${margin}s margin)"
fi
[[ -n $(dc ps --status running -q ingest) ]] || skip 'ingest is not running'

# --- the step ------------------------------------------------------------------------------------
started=$now
in_progress=1
write_metrics
result=1
restarted=0
finish() {
  local code=$?
  trap - EXIT
  # Whatever happened, a step that stopped ingest must start it again, and must not leave the
  # in-progress marker behind (it silences the ingest-stopped alerts).
  if ((!restarted)) && [[ -z $(dc ps --status running -q ingest 2>/dev/null) ]]; then
    dc up -d ingest || true
  fi
  in_progress=0
  runs=$((runs + 1))
  last_run=$(date +%s)
  last_down=$((last_run - started))
  if ((code == 0 && result == 0)); then
    last_success=$last_run
    last_result=1
  else
    failures=$((failures + 1))
    last_result=0
    code=1
  fi
  write_state
  write_metrics
  exit "$code"
}
trap finish EXIT
trap 'exit 130' INT TERM

echo "stopping ingest (grace ${stop_grace}s)"
dc stop -t "$stop_grace" ingest
ingest=$(dc ps -aq ingest | head -n 1)
exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$ingest" 2>/dev/null || echo unknown)
[[ $exit_code == 0 ]] ||
  echo "warning: ingest exited with $exit_code; the next start takes the full copy-and-check path" >&2

echo 'checking the stopped store on a copy'
check_started=$(date +%s)
check=0
dc run --rm --no-deps ingest meta-check || check=$?
last_seconds=$(($(date +%s) - check_started))

echo 'starting ingest'
# The readiness boundary is the new container's own StartedAt, to the nanosecond: a fast ingest can
# log writer_ready before `up` returns, and the log of the stopped container still holds the
# readiness line of the earlier start, which can fall in the same wall-clock second. Should
# inspect fail, the second before `up` is the fallback (it can only be earlier, never later).
since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
dc up -d ingest
restarted=1
ingest=$(dc ps -q ingest | head -n 1) || ingest=
started_at=$([[ -z $ingest ]] || docker inspect --format '{{.State.StartedAt}}' "$ingest" 2>/dev/null) || started_at=
[[ $started_at =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T ]] && since=$started_at
ready=0
deadline=$(($(date +%s) + ready_wait))
while (($(date +%s) < deadline)); do
  # Read the whole filtered log before matching: `grep -q` on a pipe exits at the first match, and
  # compose then dies of SIGPIPE, which `pipefail` turns into a failed poll for a healthy ingest.
  log=$(dc logs --since "$since" --no-log-prefix ingest 2>/dev/null || true)
  if grep -q '"phase":"writer_ready"' <<<"$log"; then
    ready=1
    break
  fi
  sleep 2
done

((check == 0)) || {
  echo "the integrity check failed (exit $check); follow docs/runbook.md, \"When the integrity check fails\"" >&2
  exit 1
}
((ready)) || {
  echo "ingest did not report writer_ready within ${ready_wait}s" >&2
  exit 1
}
result=0
