#!/usr/bin/env bash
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

if [[ $# -lt 2 || $# -gt 3 ]]; then
  echo 'Usage: ./night.sh SINCE UNTIL [window_seconds] or ./night.sh day' >&2
  exit 2
fi
since=$1
until=$2
width=${3:-86400}
for number in "$since" "$until" "$width"; do
  [[ $number =~ ^(0|[1-9][0-9]{0,9})$ ]] || exit 2
done
now=$(date +%s)
day_start=$((now / 86400 * 86400))
cutoff=$((day_start + 20 * 3600))
# ingest gets this long to stop cleanly (docker stop -t). The night budget ends this much earlier
# so that ingest has exited by the cutoff; a kill would force a full-file repair on the next start.
stop_grace=60
((since <= until && until <= now && width > 0 && \
now >= day_start + 17 * 3600 && now < cutoff - 10 - stop_grace)) ||
  {
    echo 'Use a valid epoch interval during 02:00–04:59 JST (the last minute is kept for the ingest stop)' >&2
    exit 2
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

job=argus-bench-window
log=control/window.log
started=$(date +%s)
remaining() { printf '%s\n' "$((cutoff - $(date +%s) - 5 - stop_grace))"; }
stop_job() {
  if [[ $(docker inspect --format '{{index .Config.Labels "com.docker.compose.project"}}/{{index .Config.Labels "com.docker.compose.service"}}' "$job" 2>/dev/null) == argus-bench/backfill ]]; then
    # The window container removes itself (--rm) when it exits, so it can vanish between the
    # inspect and this stop. That must not end the cleanup before ingest is stopped.
    docker stop -t 0 "$job" >/dev/null || true
  fi
}
complete=0
ingest_start_epoch=
cleanup() {
  code=$?
  trap - EXIT
  stop_job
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
timeout "$(remaining)s" docker compose -p argus-bench up -d ingest
ingester=$(dc ps -q ingest)
since_start=$(docker inspect --format '{{.State.StartedAt}}' "$ingester")
ingest_start_epoch=$(date --date="$since_start" +%s)
if [[ ! -s control/bootstrap || $(meta_identity 2>/dev/null || true) != "$(<control/bootstrap)" ]]; then
  waited=0
  while (($(remaining) > 0)); do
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
    [[ -n $(dc ps --status running -q ingest) ]] || return 1
    sleep 1
  done
  grep -qx 'argus_ingest_safe_mode 0' state/ingest.prom
}

drain
while ((end >= since)); do
  left=$(remaining)
  ((left > 0)) || exit 75
  lower=$((end - width + 1))
  ((lower >= since)) || lower=$since
  window_started=$(date +%s)
  if timeout --kill-after=2s "${left}s" docker compose -p argus-bench --profile night \
    run --rm --no-deps -T --name "$job" backfill backfill --source yabu-me \
    --since "$lower" --until "$end" >"$log" 2>&1; then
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
  else
    code=$?
    ((code != 124 && code != 137)) || exit 75
    echo "Window $lower..$end failed. Inspect $log and retry the window." >&2
    exit "$code"
  fi
  drain
done
complete=1
