#!/usr/bin/env bash
# Measurement backfill run.
#   ./night.sh SINCE UNTIL [window_seconds]
#     Starts only during 02:00–04:59 JST; the time budget ends at 05:00 JST.
#   ./night.sh --stop-at EPOCH SINCE UNTIL [window_seconds]
#     Starts at any time of day; the time budget ends at EPOCH (at most 24 h ahead).
#   ./night.sh day
#     Starts ingest only, after the night run has finished the kind 5 bootstrap.
# window_seconds (default 86400) is the base window width. Sparse history is walked faster: after a
# window with fewer than 2000 events the next one is twice as wide, up to 16384 times the base.
# A run (not `day`) stops itself with exit status 76, after the normal cleanup, when the production
# relay container restarts or stops, or when the host stays short of CPU (load guard below). Each
# stop is recorded in control/guard-stops.log. INT or TERM stops a run cleanly (exit status 130).
set -euo pipefail
umask 027
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

dc() { docker compose -p argus-bench "$@"; }
meta_identity() { stat -c '%d:%i' state/meta.redb; }

exec 9>control/operation.lock
flock -n 9 || {
  echo 'An Argus measurement operation is already running' >&2
  exit 1
}

if [[ ${1:-} == day ]]; then
  [[ $# == 1 && -s control/bootstrap ]] &&
    [[ $(meta_identity) == "$(<control/bootstrap)" ]] ||
    {
      echo 'Start ingest during the night to finish kind 5 bootstrap' >&2
      exit 1
    }
  dc up -d ingest
  exit
fi

usage() {
  echo 'Usage: ./night.sh [--stop-at EPOCH] SINCE UNTIL [window_seconds] or ./night.sh day' >&2
  exit 2
}
# The furthest --stop-at may be ahead of now.
max_stop_seconds=86400
stop_at=
if [[ ${1:-} == --stop-at ]]; then
  (($# >= 2)) || usage
  stop_at=$2
  [[ $stop_at =~ ^[1-9][0-9]{0,9}$ ]] || {
    echo '--stop-at takes a decimal epoch in seconds' >&2
    exit 2
  }
  shift 2
fi
[[ $# -ge 2 && $# -le 3 ]] || usage
since=$1
until=$2
width=${3:-86400}
for number in "$since" "$until" "$width"; do
  [[ $number =~ ^(0|[1-9][0-9]{0,9})$ ]] || exit 2
done
now=$(date +%s)
# ingest gets this long to stop cleanly (docker stop -t). The time budget ends this much earlier
# so that ingest has exited by the cutoff; a kill would force a full-file repair on the next start.
stop_grace=60
if [[ -n $stop_at ]]; then
  cutoff=$stop_at
  ((now < cutoff - 10 - stop_grace && cutoff - now <= max_stop_seconds)) || {
    echo "--stop-at must be more than $((10 + stop_grace)) s and at most $max_stop_seconds s after now ($now)" >&2
    exit 2
  }
  ((since <= until && until <= now && width > 0)) || {
    echo 'Use a valid epoch interval (SINCE <= UNTIL <= now, window_seconds > 0)' >&2
    exit 2
  }
else
  day_start=$((now / 86400 * 86400))
  cutoff=$((day_start + 20 * 3600))
  ((since <= until && until <= now && width > 0 && \
  now >= day_start + 17 * 3600 && now < cutoff - 10 - stop_grace)) ||
    {
      echo 'Use a valid epoch interval during 02:00–04:59 JST (the last minute is kept for the ingest stop)' >&2
      exit 2
    }
fi

# Load guard: the host also serves users and runs the production relay.
strfry=${ARGUS_STRFRY_CONTAINER:-relay-strfry-1}
psi_file=${ARGUS_GUARD_PSI_FILE:-/proc/pressure/cpu}
guard_sample_seconds=5
# Stop when "some avg10" of the CPU pressure stays above this percentage for this long.
psi_limit_percent=40
psi_trip_seconds=60
guard_log=control/guard-stops.log
# Bounded, so that a hung daemon trips the guard instead of blocking the run.
strfry_state() {
  timeout 10 docker container inspect --format '{{.Id}} {{.State.StartedAt}} {{.RestartCount}} {{.State.Running}}' "$strfry" 2>/dev/null
}
# Sets psi to "some avg10" in hundredths of a percent.
read_psi() {
  local kind avg10 rest
  { read -r kind avg10 rest <"$psi_file"; } 2>/dev/null || return 1
  [[ $kind == some && $avg10 =~ ^avg10=([0-9]{1,3})\.([0-9]{2})$ ]] || return 1
  psi=$((10#${BASH_REMATCH[1]}${BASH_REMATCH[2]}))
}
state=$(strfry_state) && [[ $state == *' true' ]] || {
  echo "Cannot start: the relay container $strfry is missing or not running" >&2
  exit 2
}
strfry_identity=${state% true}
read_psi || {
  echo "Cannot start: the CPU pressure file $psi_file cannot be read" >&2
  exit 2
}
trip() { # reason observed
  printf '%s\t%s\t%s\n' "$(date -u +%FT%TZ)" "$1" "$2" >>"$guard_log"
  echo "Load guard stopped the run: $1 ($2)" >&2
  exit 76
}
guard_checked_at=0
psi_high_since=
# Sampled at most every guard_sample_seconds. Call it from the main shell only: a trip exits.
guard_check() {
  local now state
  now=$(date +%s)
  ((now - guard_checked_at >= guard_sample_seconds)) || return 0
  guard_checked_at=$now
  # One failed inspect may be a slow daemon; a removed or hung relay fails the second one too.
  state=$(strfry_state) || {
    sleep 1
    state=$(strfry_state) || trip strfry_restart inspect-failed
  }
  [[ $state == *' true' ]] || trip strfry_restart not-running
  [[ ${state% true} == "$strfry_identity" ]] || trip strfry_restart identity-changed
  read_psi || trip cpu_psi unreadable
  if ((psi <= psi_limit_percent * 100)); then
    psi_high_since=
    return 0
  fi
  psi_high_since=${psi_high_since:-$now}
  ((now - psi_high_since < psi_trip_seconds)) ||
    trip cpu_psi "$(printf 'some_avg10=%d.%02d above %d for %ss' \
      $((psi / 100)) $((psi % 100)) "$psi_limit_percent" $((now - psi_high_since)))"
}

plan="$since $until"
if [[ -f control/plan ]]; then
  [[ $(<control/plan) == "$plan" ]] ||
    {
      echo 'Use the existing plan bounds when resuming' >&2
      exit 2
    }
else
  printf '%s\n' "$plan" >control/plan
fi
ledger=results/windows.tsv
end=$until
if [[ -s $ledger ]]; then
  read -r last_since _ < <(tail -n 1 "$ledger")
  end=$((last_since - 1))
fi

# A window that wrote fewer events than this doubles the next one, up to this many base widths.
sparse_written=2000
max_width_factor=16384
window_seconds=$width

job=argus-bench-window
log=control/window.log
started=$(date +%s)
remaining() { printf '%s\n' "$((cutoff - $(date +%s) - 10 - stop_grace))"; }
stop_job() {
  if [[ $(docker inspect --format '{{index .Config.Labels "com.docker.compose.project"}}/{{index .Config.Labels "com.docker.compose.service"}}' "$job" 2>/dev/null) == argus-bench/backfill ]]; then
    # The window container removes itself (--rm) when it exits, so it can vanish between the
    # inspect and this stop. That must not end the cleanup before ingest is stopped.
    docker stop -t 0 "$job" >/dev/null || true
  fi
}
# A long step runs in the background while the main shell polls, so that the load guard and
# INT/TERM act while it runs. job_pid is the step still running; job_status is its exit status.
job_pid=
job_status=0
await_job() {
  while kill -0 "$job_pid" 2>/dev/null; do
    guard_check
    sleep 1
  done
  job_status=0
  wait "$job_pid" || job_status=$?
  job_pid=
}
# Ends the compose client of a step that is still running. timeout(1) leads its own process group, so
# the last KILL goes to the group and also reaches a client that timeout would leave behind.
end_job() {
  local waited=0
  kill -TERM "$job_pid" 2>/dev/null || true
  while kill -0 "$job_pid" 2>/dev/null && ((waited++ < 5)); do sleep 1; done
  kill -KILL -- -"$job_pid" 2>/dev/null || true
  kill -KILL "$job_pid" 2>/dev/null || true
  wait "$job_pid" 2>/dev/null || true
  job_pid=
}
guarded_sleep() {
  local wake=$(($(date +%s) + $1))
  while (($(date +%s) < wake)); do
    guard_check
    sleep 1
  done
}
complete=0
ingest_start_epoch=
cleanup() {
  code=$?
  # A second INT or TERM must not cut the ingest stop or the night record short.
  trap '' INT TERM
  trap - EXIT
  stop_job
  if [[ -n $job_pid ]]; then
    end_job
    # The client may have created the window container while it was being ended.
    stop_job
  fi
  dc stop -t "$stop_grace" ingest >&2
  elapsed=$(($(date +%s) - started))
  dc --profile tools run --rm --no-deps -T observer night "$elapsed" "$complete" "$code" "$ingest_start_epoch" \
    >"results/.night-$started.next"
  mv -T -- "results/.night-$started.next" "results/night-$started.json"
  dc --profile tools run --rm --no-deps -T observer summary >results/.summary.next
  mv -T -- results/.summary.next results/summary.json
  exit "$code"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
dc stop -t 0 serve
timeout --kill-after=2s "$(remaining)s" docker compose -p argus-bench up -d ingest &
job_pid=$!
await_job
((job_status == 0)) || exit "$job_status"
ingester=$(dc ps -q ingest)
since_start=$(docker inspect --format '{{.State.StartedAt}}' "$ingester")
ingest_start_epoch=$(date --date="$since_start" +%s)
if [[ ! -s control/bootstrap || $(meta_identity 2>/dev/null || true) != "$(<control/bootstrap)" ]]; then
  waited=0
  while (($(remaining) > 0)); do
    guard_check
    # This source's listener starts only after the kind 5 startup barrier.
    if dc logs --since "$since_start" --no-log-prefix ingest |
      awk '/"phase":"relay_connected"/ {ready=1} END {exit !ready}'; then
      meta_identity >control/bootstrap.next
      mv -T -- control/bootstrap.next control/bootstrap
      break
    fi
    # A long metadata open logs meta_open_* phases; show the latest one instead of staying silent.
    if ((++waited % 30 == 0)); then
      dc logs --since "$since_start" --no-log-prefix --tail 1 ingest 2>&1 |
        sed -n 's/^.*"phase":"\([a-z_]*\)".*$/ingest still starting, last phase: \1/p' >&2 || true
    fi
    sleep 1
  done
  (($(remaining) > 0)) || exit 75
fi

drain() {
  while [[ -n $(find state/spool -maxdepth 1 -type f -name '*.jsonl' -print -quit) ]]; do
    (($(remaining) > 0)) || return 75
    guard_check
    [[ -n $(dc ps --status running -q ingest) ]] || return 1
    sleep 1
  done
  grep -qx 'argus_ingest_safe_mode 0' state/ingest.prom
}

# A failed window is tried again, up to this many attempts in all, this many seconds apart.
# A stall of the relay fails one connection and with it the whole window. A failed backfill run normally publishes nothing (its spool is a temporary
# file until the end), and a spool published twice is harmless (ingest skips duplicates), so a
# retry is safe.
attempts=3
retry_seconds=60
attempt=1
retries=control/window-retries.log
drain
while ((end >= since)); do
  # The check can take seconds (a retried inspect), so the window's budget is taken after it.
  guard_check
  left=$(remaining)
  ((left > 0)) || exit 75
  lower=$((end - window_seconds + 1))
  ((lower >= since)) || lower=$since
  window_started=$(date +%s)
  timeout --kill-after=2s "${left}s" docker compose -p argus-bench --profile night \
    run --rm --no-deps -T --name "$job" backfill backfill --source yabu-me \
    --since "$lower" --until "$end" >"$log" 2>&1 &
  job_pid=$!
  await_job
  if ((job_status == 0)); then
    counts=$(sed -n -E 's/^.*"message":"backfill spool published","written":([0-9]+),"rejected":([0-9]+).*$/\1 \2/p' "$log")
    [[ $counts =~ ^[0-9]+\ [0-9]+$ ]] || {
      echo 'Backfill counts unavailable' >&2
      exit 1
    }
    read -r written rejected <<<"$counts"
    elapsed=$(($(date +%s) - window_started))
    {
      [[ ! -f $ledger ]] || cat "$ledger"
      printf '%s\t%s\t%s\t%s\t%s\n' "$lower" "$end" "$written" "$rejected" "$elapsed"
    } >"${ledger}.next"
    mv -T -- "${ledger}.next" "$ledger"
    end=$((lower - 1))
    attempt=1
    if ((written >= sparse_written)); then
      window_seconds=$width
    elif ((window_seconds < width * max_width_factor)); then
      window_seconds=$((window_seconds * 2))
    fi
  else
    code=$job_status
    ((code != 124 && code != 137)) || exit 75
    # A failed window is tried again at the base width.
    window_seconds=$width
    # Keep the failed attempt's log; the next attempt overwrites $log. Only the error field of
    # the ERROR line goes to the retry record (it carries no event content).
    failed_log=control/window-failed-$(date -u +%Y%m%dT%H%M%SZ)-$lower-$attempt.log
    cp -- "$log" "$failed_log"
    error=$(sed -n -E 's/^.*"level":"ERROR".*"error":"([^"]*)".*$/\1/p' "$log" | tail -n 1)
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(date -u +%FT%TZ)" "$lower" "$end" "$attempt" "$code" \
      "${error:-unknown}" >>"$retries"
    # A relay restart also fails the window: check now, so that it ends the run as a guard stop.
    guard_checked_at=0
    guard_check
    if ((attempt < attempts && $(remaining) > retry_seconds)); then
      echo "Window $lower..$end failed (attempt $attempt of $attempts: ${error:-exit $code}); retrying in ${retry_seconds}s." >&2
      attempt=$((attempt + 1))
      # A window container left running (the compose client failed, not the job) would block the
      # next attempt on its name.
      stop_job
      guarded_sleep "$retry_seconds"
      continue
    fi
    echo "Window $lower..$end failed after $attempt attempt(s). Inspect $log, $retries and control/window-failed-*.log, then retry the window." >&2
    exit "$code"
  fi
  drain
done
complete=1
