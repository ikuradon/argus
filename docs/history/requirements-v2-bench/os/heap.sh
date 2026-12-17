#!/usr/bin/env bash
# Step 2 for one heap: (re)create the bench OpenSearch container on the same volume with
# <heap> (memory limit heap + 1.5 GiB, 4 CPUs, runbook §10), restart serve, run the raw and the
# end-to-end runners, and record container memory, JVM heap/GC, page cache and host load.
# heap.sh <heap e.g. 2g> <mem limit e.g. 3584m> <argus binary> <argus.toml> <bodies.jsonl> <out dir> <runs>
set -euo pipefail
heap=$1 mem=$2 bin=$3 conf=$4 bodies=$5 out=$6 runs=$7
here=$(cd "$(dirname "$0")" && pwd)
os=${OS_URL:-http://127.0.0.1:19260}
serve=${SERVE_URL:-http://127.0.0.1:18480}
metrics=${SERVE_METRICS:-http://127.0.0.1:18490/metrics}
ctr=${OS_CONTAINER:-bench-os}
image=${OS_IMAGE:-argus-opensearch:bench}
mkdir -p "$out"

snap() { # label
  local pid cg
  pid=$(docker inspect --format '{{.State.Pid}}' "$ctr")
  cg=/sys/fs/cgroup$(cut -d: -f3 "/proc/$pid/cgroup")
  {
    printf '%s\ttime\t%s\n' "$1" "$(date -u +%FT%TZ)"
    printf '%s\tloadavg\t%s\n' "$1" "$(cut -d' ' -f1-3 /proc/loadavg)"
    printf '%s\tio_pressure_full\t%s\n' "$1" "$(sed -n 2p /proc/pressure/io)"
    printf '%s\tmem_pressure_full\t%s\n' "$1" "$(sed -n 2p /proc/pressure/memory)"
    printf '%s\tcg_memory_current_mib\t%s\n' "$1" "$(($(cat "$cg/memory.current") / 1048576))"
    printf '%s\tcg_memory_peak_mib\t%s\n' "$1" "$(($(cat "$cg/memory.peak") / 1048576))"
    awk -v l="$1" '$1=="anon"||$1=="file"{printf "%s\tcg_%s_mib\t%d\n", l, $1, $2/1048576}' "$cg/memory.stat"
    printf '%s\tcg_cpu_usage_usec\t%s\n' "$1" "$(awk '$1=="usage_usec"{print $2}' "$cg/cpu.stat")"
    curl -s "$os/_nodes/stats/jvm,indices" | python3 -I "$here/jvmstat.py" "$1"
    nsenter -U --preserve-credentials -t "$(cat "${DOCKER_PID_FILE:-$XDG_RUNTIME_DIR/docker.pid}")" -S 0 -G 0 \
      python3 -I "$here/pcache.py" "$(docker volume inspect "${ctr}-data" --format '{{.Mountpoint}}')" |
      sed "s/^/$1\tindex_pagecache_/"
  } >>"$out/state.tsv"
}

docker rm -f "$ctr" >/dev/null 2>&1 || true
docker run -d --name "$ctr" --cpus 4 --memory "$mem" --memory-swap "$mem" \
  --ulimit nofile=65536:65536 \
  -e OPENSEARCH_JAVA_OPTS="-Xms$heap -Xmx$heap -XX:-HeapDumpOnOutOfMemoryError" \
  -p 127.0.0.1:19260:9200 -v "${ctr}-data:/usr/share/opensearch/data" "$image" >/dev/null
until curl -fsS "$os/_cluster/health?wait_for_status=green&timeout=5s" >/dev/null 2>&1; do sleep 2; done
snap started

# serve, fresh against this container
if [[ -f "$out/../serve.pid" ]]; then
  kill "$(cat "$out/../serve.pid")" 2>/dev/null || true
  sleep 3
fi
"$bin" --config "$conf" serve >"$out/serve.log" 2>&1 &
echo $! >"$out/../serve.pid"
until curl -fsS -o /dev/null -X POST -H 'content-type: application/json' -d '{"q":"nostr","limit":1}' "$serve/api/search" 2>/dev/null; do sleep 1; done

python3 -I "$here/run.py" raw "$bodies" "$os" "$runs" "heap$heap" >"$out/raw.tsv"
snap after_raw
python3 -I "$here/run.py" e2e "$bodies" "$serve" "$runs" "heap$heap" >"$out/e2e.tsv"
snap after_e2e
curl -s "$metrics" | grep -E '^argus_serve_(os_|search_backend|http_search_stage_seconds_(sum|count))' >"$out/serve-metrics.txt" || true
