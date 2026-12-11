#!/usr/bin/env bash
set -euo pipefail
umask 027
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
if [[ $# != 2 ]]; then
  echo 'Usage: ./observe.sh STRFRY_CONTAINER /path/in/container/data.mdb' >&2
  exit 2
fi
relay=$1
mdb=$2
dc() { docker compose -p argus-bench --profile tools "$@"; }

numeric() {
  local name=$1 value=${2:-}
  if [[ $value =~ ^[0-9]+([.][0-9]+)?$ ]]; then
    printf '%s %s\n' "$name" "$value"
  else
    printf '%s -\n' "$name"
  fi
}

sample() {
  local role=$1 container=$2 command=$3 pid cgroup rss
  [[ -n $container ]] || return 0
  pid=$(docker inspect --format '{{.State.Pid}}' "$container" 2>/dev/null) || return 0
  [[ $pid =~ ^[1-9][0-9]*$ ]] || return 0
  cgroup=$(awk -F: '$1 == 0 {print "/sys/fs/cgroup" $3}' "/proc/$pid/cgroup" 2>/dev/null || true)
  rss=$(
    docker top "$container" -eo pid,comm 2>/dev/null |
      awk -v name="$command" '$2==name { print "/proc/" $1 "/status" }' |
      while read -r file; do awk '$1=="VmRSS:" {print $2 * 1024}' "$file" 2>/dev/null || true; done |
      awk 'NF {s+=$1; found=1} END {if (found) printf "%.0f", s}'
  ) || rss=
  numeric "${role}_rss_bytes" "$rss"
  [[ -n $cgroup ]] || return 0
  for item in current peak max; do
    numeric "${role}_memory_${item}_bytes" "$(cat "$cgroup/memory.$item" 2>/dev/null || true)"
  done
  for item in anon file; do
    numeric "${role}_memory_${item}_bytes" "$(awk -v key="$item" '$1==key {print $2}' "$cgroup/memory.stat" 2>/dev/null || true)"
  done
  numeric "${role}_cpu_usage_usec" "$(awk '$1=="usage_usec" {print $2}' "$cgroup/cpu.stat" 2>/dev/null || true)"
  numeric "${role}_oom_kills" "$(awk '$1=="oom_kill" {print $2}' "$cgroup/memory.events" 2>/dev/null || true)"
}

stamp=$(date +%s)
{
  numeric sample_epoch "$stamp"
  for type in cpu memory io; do
    numeric "${type}_psi_some_avg10" "$(awk '$1=="some" {sub("avg10=", "", $2); print $2}' "/proc/pressure/$type" 2>/dev/null || true)"
  done
  sample ingest "$(dc ps -q ingest)" argus
  sample serve "$(dc ps -q serve)" argus
  sample backfill argus-bench-window argus
  sample strfry "$relay" strfry
  numeric strfry_data_mdb_bytes "$(docker exec "$relay" stat -c %s -- "$mdb" 2>/dev/null || true)"
} | dc run --rm --no-deps -T observer resources >"results/resources-$stamp.json"
