#!/usr/bin/env bash
set -euo pipefail
umask 027
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
dc() { docker compose -p argus-bench --profile tools "$@"; }

case "${1:-}" in
search)
  [[ $# -le 2 ]] || exit 2
  export ARGUS_MEASURE_SERVE_CONFIG=./argus-search.toml
  ;;
fanout)
  [[ $# -ge 2 && $# -le 4 && ($2 == same || $2 == distinct) ]] || exit 2
  [[ ${4:-once} == once || $4 == plain ]] || exit 2
  [[ ${3:-10} =~ ^([1-9][0-9]?|100)$ ]] || exit 2
  export ARGUS_MEASURE_SERVE_CONFIG=./argus.toml
  ;;
*)
  echo 'Usage: ./measure.sh search [requests_per_client] | fanout same|distinct [events] [once|plain]' >&2
  exit 2
  ;;
esac

exec 9>control/operation.lock
flock -n 9 || {
  echo 'An Argus measurement operation is already running' >&2
  exit 1
}
dc stop -t 60 ingest
[[ -z $(find state/spool -maxdepth 1 -type f -name '*.jsonl' -print -quit) ]] ||
  {
    echo 'Drain the spool before measuring a fixed batch' >&2
    exit 1
  }
dc up -d opensearch serve
for ((attempt = 0; attempt < 30; attempt++)); do
  if dc exec -T serve python3 -c 'from urllib.request import urlopen; assert b"argus_serve_search_available 1\n" in urlopen("http://127.0.0.1:9090/metrics",timeout=1).read()' >/dev/null 2>&1; then
    break
  fi
  sleep 1
done
((attempt < 30)) || {
  echo 'serve found no searchable index' >&2
  exit 1
}

stamp=$(date +%s)
if [[ $1 == search ]]; then
  documents=$(dc run --rm --no-deps -T observer documents)
  dc run --rm --no-deps -T --entrypoint /usr/local/bin/loadtest client \
    http://127.0.0.1:8080 --documents "$documents" --connections 16 --server-cpus 4 \
    --requests "${2:-100}" >"results/search-$stamp.json"
  exit
fi

mode=$2
count=${3:-10}
marker=argusmeasure$(date +%s%N)
runner=argus-bench-fanout
http_runner=argus-bench-fanout-http
once=1
if [[ ${4:-once} == plain ]]; then once=0; fi
sync_file=control/fanout-ready
event_file=fixture/events.jsonl
runner_pid=
http_pid=
cleanup() {
  local client
  for client in "$runner" "$http_runner"; do
    if [[ $(docker inspect --format '{{index .Config.Labels "com.docker.compose.project"}}/{{index .Config.Labels "com.docker.compose.service"}}' "$client" 2>/dev/null) == argus-bench/client ]]; then
      docker stop -t 0 "$client" >/dev/null || true
    fi
  done
  if [[ -n $runner_pid ]]; then wait "$runner_pid" || true; fi
  if [[ -n $http_pid ]]; then wait "$http_pid" || true; fi
  [[ ! -e $event_file ]] || unlink "$event_file"
  [[ ! -e $sync_file ]] || unlink "$sync_file"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
dc run --rm --no-deps -T --entrypoint python3 fixture /opt/measure/fixture.py "$marker" "$count" >"$event_file"
chmod 0644 "$event_file"
ids=$(sed -n -E 's/^\{"id":"([a-f0-9]{64})".*$/\1/p' "$event_file" | paste -sd, -)
dc run --rm --no-deps -T --name "$runner" --entrypoint node -e "ARGUS_MEASURE_ONCE_LOAD=$once" client \
  /opt/measure/fanout.mjs "$mode" "$marker" "$ids" \
  9>&- >"results/fanout-$mode-$count-once$once-$stamp.json" 2>"$sync_file" &
runner_pid=$!
for ((attempt = 0; attempt < 90; attempt++)); do
  if grep -qx READY "$sync_file"; then break; fi
  kill -0 "$runner_pid" 2>/dev/null || {
    wait "$runner_pid"
    exit 1
  }
  sleep 1
done
((attempt < 90)) || {
  echo 'C10 live:true registration timed out' >&2
  exit 1
}
documents=$(dc run --rm --no-deps -T observer documents)
http_started() {
  dc exec -T serve python3 -c '
from urllib.request import urlopen
with urlopen("http://127.0.0.1:9090/metrics", timeout=2) as metrics:
    for line in metrics.read().splitlines():
        if line.startswith(b"argus_serve_http_search_started_total "):
            print(int(line.split()[1]))
            break
    else:
        raise SystemExit("HTTP started counter missing")
'
}
before_http=$(http_started)
dc run --rm --no-deps -T --name "$http_runner" --entrypoint /usr/local/bin/loadtest client \
  http://127.0.0.1:8080 --documents "$documents" --connections 16 --server-cpus 4 \
  --requests 400 --min-duration 15 --switches \
  9>&- >"results/fanout-http-$mode-$count-once$once-$stamp.json" &
http_pid=$!
for ((attempt = 0; attempt < 60; attempt++)); do
  started=$(http_started)
  if ((started >= before_http + 16)); then break; fi
  if ! kill -0 "$http_pid" 2>/dev/null; then
    wait "$http_pid"
    exit 1
  fi
  sleep .1
done
((attempt < 60)) || {
  echo 'C10 HTTP load did not start' >&2
  exit 1
}
dc run --rm --no-deps -T fixture backfill /fixture/events.jsonl
if ((once)); then
  dc exec -T serve python3 -c '
import socket
with socket.create_connection(("127.0.0.1", 9091), timeout=2) as trigger:
    with trigger.makefile("rb") as response:
        assert response.readline(32) == b"ready\n"
'
fi
dc run --rm --no-deps -T drain
result=0
wait "$runner_pid" || result=$?
wait "$http_pid" || result=$?
exit "$result"
