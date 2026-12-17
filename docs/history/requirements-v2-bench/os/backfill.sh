#!/usr/bin/env bash
# Step 1: `argus mirror --backfill` from a copied generation into the bench OpenSearch.
# backfill.sh <argus binary> <argus.toml> <out dir> <container name>
# Writes <out>/mirror.log (JSON log), <out>/mon.tsv (5 s samples), <out>/backfill.txt (summary).
set -euo pipefail
bin=$1 conf=$2 out=$3 ctr=$4
here=$(cd "$(dirname "$0")" && pwd)
os=${OS_URL:-http://127.0.0.1:19260}
mkdir -p "$out"
pid=$(docker inspect --format '{{.State.Pid}}' "$ctr")
cg=/sys/fs/cgroup$(cut -d: -f3 "/proc/$pid/cgroup")
start=$(date +%s.%N)
ARGUS_MIRROR_METRICS_ADDR=127.0.0.1:19191 "$bin" --config "$conf" mirror ${MIRROR_ARGS---backfill} >"$out/mirror.log" 2>&1 &
mpid=$!
echo "$mpid" >"$out/mirror.pid"
python3 -I "$here/mon.py" 5 --pid "$mpid" --cgroup "$cg" --os "$os" \
  --metrics http://127.0.0.1:19191/metrics >"$out/mon.tsv" &
monpid=$!
until grep -q -E "backfill complete" "$out/mirror.log"; do
  kill -0 "$mpid" 2>/dev/null || {
    echo "mirror exited" >&2
    kill "$monpid"
    exit 1
  }
  sleep 1
done
end=$(date +%s.%N)
sleep 6
kill "$monpid"
docs=$(curl -s "$os/argus-events/_count" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["count"])')
printf 'start\t%s\nend\t%s\nwall_s\t%s\nos_count\t%s\n' "$start" "$end" "$(echo "$end - $start" | bc)" "$docs" >"$out/backfill.txt"
cat "$out/backfill.txt"
