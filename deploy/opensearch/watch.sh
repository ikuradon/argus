#!/usr/bin/env bash
# Read-only watch of the rollback triggers (docs/runbook-opensearch.md): one line per interval, and
# a TRIGGER line once a limit has been exceeded for CONSECUTIVE intervals in a row. Linux only.
#
#   RELAY_DEVICE=<device> BASELINE_AWAIT_MS=1.2 OPENSEARCH_CONTAINER=<id> ./watch.sh | tee watch.log
#
# RELAY_DEVICE is the block device (as in /proc/diskstats) holding the relay's database; without it
# the read columns are "-". OPENSEARCH_CONTAINER needs access to the Docker CLI.
set -euo pipefail

interval=${INTERVAL:-60}
samples=${SAMPLES:-0} # 0: until interrupted
consecutive=${CONSECUTIVE:-10}
psi_limit=${PSI_FULL_LIMIT:-10}
iowait_limit=${IOWAIT_LIMIT:-40}
device=${RELAY_DEVICE:-}
baseline=${BASELINE_AWAIT_MS:-}
# Below this the doubling rule is noise (a 0.3 ms baseline "doubles" on any busy minute).
min_await=${MIN_AWAIT_MS:-5}
container=${OPENSEARCH_CONTAINER:-}

exceeds() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a > b) }'; }

# total and iowait jiffies of all CPUs.
cpu_times() {
  awk '$1 == "cpu" { t = 0; for (i = 2; i <= 9; i++) t += $i; print t, $6; exit }' /proc/stat
}

# reads completed, sectors read, milliseconds spent reading.
disk_times() {
  awk -v d="$device" '$3 == d { print $4, $6, $7; found = 1 } END { exit !found }' /proc/diskstats
}

restarts() {
  docker inspect --format '{{.RestartCount}} {{.State.OOMKilled}}' "$container"
}

if [[ -n $device ]] && ! disk_times >/dev/null; then
  printf 'no such device in /proc/diskstats: %s\n' "$device" >&2
  exit 2
fi
initial_restarts=
if [[ -n $container ]]; then
  read -r initial_restarts _ <<<"$(restarts)"
fi

read -r total0 wait0 <<<"$(cpu_times)"
[[ -z $device ]] || read -r reads0 sectors0 ms0 <<<"$(disk_times)"
psi_run=0 iowait_run=0 await_run=0 count=0
printf 'time psi_full_avg60 iowait%% cached_MB relay_read_MB/s relay_await_ms opensearch_restarts\n'
while true; do
  sleep "$interval"
  psi=$(awk '$1 == "full" { split($3, a, "="); print a[2] }' /proc/pressure/memory)
  read -r total1 wait1 <<<"$(cpu_times)"
  iowait=$(awk -v w=$((wait1 - wait0)) -v t=$((total1 - total0)) 'BEGIN { printf "%.1f", t ? 100 * w / t : 0 }')
  total0=$total1 wait0=$wait1
  cached=$(awk '$1 == "Cached:" { printf "%d", $2 / 1024 }' /proc/meminfo)

  rate=- await=-
  if [[ -n $device ]]; then
    read -r reads1 sectors1 ms1 <<<"$(disk_times)"
    rate=$(awk -v s=$((sectors1 - sectors0)) -v i="$interval" 'BEGIN { printf "%.1f", s * 512 / 1048576 / i }')
    if ((reads1 > reads0)); then
      await=$(awk -v ms=$((ms1 - ms0)) -v n=$((reads1 - reads0)) 'BEGIN { printf "%.2f", ms / n }')
    fi
    reads0=$reads1 sectors0=$sectors1 ms0=$ms1
  fi

  restarted=-
  if [[ -n $container ]]; then
    read -r now_restarts oom <<<"$(restarts)"
    restarted=$((now_restarts - initial_restarts))
    if [[ $oom == true ]] || ((restarted > 0)); then
      printf 'TRIGGER opensearch: restarts since start=%s oom_killed=%s (check its log for OutOfMemoryError)\n' "$restarted" "$oom"
    fi
  fi

  printf '%s %s %s %s %s %s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$psi" "$iowait" "$cached" "$rate" "$await" "$restarted"

  if exceeds "$psi" "$psi_limit"; then psi_run=$((psi_run + 1)); else psi_run=0; fi
  if exceeds "$iowait" "$iowait_limit"; then iowait_run=$((iowait_run + 1)); else iowait_run=0; fi
  if [[ -n $baseline && $await != - ]] && exceeds "$await" "$min_await" &&
    exceeds "$await" "$(awk -v b="$baseline" 'BEGIN { print 2 * b }')"; then
    await_run=$((await_run + 1))
  else
    await_run=0
  fi
  if ((psi_run >= consecutive)); then
    printf 'TRIGGER memory: PSI full avg60 > %s%% for %s intervals\n' "$psi_limit" "$psi_run"
  fi
  if ((iowait_run >= consecutive)); then
    printf 'TRIGGER iowait: > %s%% for %s intervals\n' "$iowait_limit" "$iowait_run"
  fi
  if ((await_run >= consecutive)); then
    printf 'TRIGGER relay reads: await > 2x baseline %s ms for %s intervals\n' "$baseline" "$await_run"
  fi

  count=$((count + 1))
  if ((samples > 0 && count >= samples)); then break; fi
done
