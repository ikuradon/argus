#!/usr/bin/env bash
set -euo pipefail
umask 027
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
mode=${1:-}
[[ $# == 1 && ($mode == smoke || $mode == full || $mode == full-no-nip05) ]] ||
  {
    printf '%s\n' 'Usage: ./capacity.sh smoke|full-no-nip05|full' >&2
    exit 2
  }

export ARGUS_MEASURE_SERVE_CONFIG=./argus-capacity.toml
compose=(docker compose -p argus-bench --profile tools -f compose.yaml)
workload_mode=$mode
nip05=
if [[ $mode == full-no-nip05 ]]; then
  # The v4 image selects the full-sized workload independently of NIP-05.
  workload_mode=full
fi
if [[ $mode == full ]]; then
  nip05=${ARGUS_CAPACITY_NIP05:?Set the approved NIP-05 template with a literal {n}}
  [[ $nip05 =~ ^[a-zA-Z0-9_.-]*\{n\}[a-zA-Z0-9_.-]*@[a-zA-Z0-9.-]+$ ]] || exit 2
  : "${ARGUS_CAPACITY_RESOLVER:?Set the approved resolver IPv4 address}"
  cmp capacity-resolver.conf <(printf 'nameserver %s\noptions timeout:1 attempts:1\n' "$ARGUS_CAPACITY_RESOLVER")
  compose+=(-f compose-capacity-nip05.yaml)
fi
dc() { "${compose[@]}" "$@"; }
exec 9>>control/operation.lock
flock -n 9
stamp=$(date +%s)
prefix="results/capacity-$mode-$stamp"
sync=$(mktemp -d control/capacity.XXXXXX)
runner=argus-bench-capacity
events=fixture/capacity-events.jsonl
monitor_pid=
serve_started=0
cleanup() {
  touch "$sync/done"
  if [[ $(docker inspect --format '{{index .Config.Labels "com.docker.compose.project"}}/{{index .Config.Labels "com.docker.compose.service"}}' "$runner" 2>/dev/null) == argus-bench/client ]]; then
    docker stop -t 0 "$runner" >/dev/null || true
  fi
  if ((serve_started)); then dc stop -t 0 serve >&2; fi
  if [[ -n $monitor_pid ]]; then wait "$monitor_pid" || true; fi
  [[ ! -f $events ]] || unlink "$events"
  find "$sync" -mindepth 1 -delete
  rmdir "$sync"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

dc config -q
dc stop -t 60 ingest serve
[[ -z $(find state/spool -maxdepth 1 -type f -name '*.jsonl' -print -quit) ]] ||
  {
    echo 'Drain the existing spool first' >&2
    exit 1
  }

marker=arguscapacity$(date +%s%N)
publish() {
  dc run --rm --no-deps -T --entrypoint python3 fixture /opt/measure/fixture.py "$marker" "$1" 65536 >"$events"
  chmod 0644 "$events"
  dc run --rm --no-deps -T fixture backfill /fixture/capacity-events.jsonl
  dc run --rm --no-deps -T drain
}
publish 3
serve_started=1
dc up -d opensearch
dc up -d --force-recreate serve
serve=$(dc ps -q serve)
if [[ -z $nip05 ]]; then
  [[ $(docker inspect --format '{{.HostConfig.NetworkMode}}' "$serve") == none ]] ||
    {
      echo 'The offline capacity test requires serve network_mode: none' >&2
      exit 1
    }
fi
for ((attempt = 0; attempt < 30; attempt++)); do
  if dc exec -T serve python3 -c 'from urllib.request import urlopen; assert b"argus_serve_search_available 1\n" in urlopen("http://127.0.0.1:9090/metrics", timeout=1).read()' >/dev/null 2>&1; then
    break
  fi
  sleep 1
done
((attempt < 30)) || {
  echo 'serve found no searchable index' >&2
  exit 1
}
(
  result=0
  dc exec -T serve python3 /opt/measure/capacity.py monitor >"$prefix-samples.jsonl" || result=$?
  if [[ ! -e $sync/done ]]; then
    printf '%s\n' "$result" >"$sync/failed"
    printf '%s\n' 'Capacity guard stopped serve. Preserve results and report to the operator.' >&2
    dc stop -t 0 serve >&2
  fi
) &
monitor_pid=$!
for ((attempt = 0; attempt < 20; attempt++)); do
  [[ ! -f $sync/failed ]] || exit 75
  if [[ -s $prefix-samples.jsonl ]]; then break; fi
  sleep .25
done
[[ -s $prefix-samples.jsonl ]] || exit 75

dc run --rm --no-deps -T --name "$runner" --entrypoint python3 client \
  /opt/measure/capacity.py "$workload_mode" "$marker" "$nip05" >"$prefix-workload.jsonl" 2>"$sync/ready" &
workload_pid=$!
for ((attempt = 0; attempt < 240; attempt++)); do
  [[ ! -f $sync/failed ]] || exit 75
  if grep -qx READY "$sync/ready"; then break; fi
  if ! kill -0 "$workload_pid" 2>/dev/null; then
    cat "$sync/ready" >&2
    wait "$workload_pid"
    exit 1
  fi
  sleep .5
done
((attempt < 240)) || exit 1
publish 1
result=0
wait "$workload_pid" || result=$?
[[ ! -f $sync/failed ]] || exit 75
if ((result)); then
  cat "$sync/ready" >&2
  exit "$result"
fi
sleep 1
[[ ! -f $sync/failed ]] || exit 75
test "$(dc ps -q serve)" = "$serve"
restart=$(docker inspect --format '{{.RestartCount}}' "$serve")
printf '{"restart_count":%s,"mode":"%s"}\n' "$restart" "$mode" >"$prefix-run.json"
test "$restart" = 0
