#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$(dirname "$0")"
data=${ARGUS_SPIKE_DATA:-data}
archive=${1:-"$data/s0b-bench-bundle.tar.gz"}
parent=$(cd "$(dirname "$archive")" && pwd)
filename=$(basename "$archive")
scratch=$(mktemp -d "$parent/.s0b-build.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT
bundle="$scratch/s0b-bench-bundle"
mkdir -p "$bundle/reference"
image=argus-s0b-bench:ort1.24.4
docker build --platform linux/amd64 -t "$image" image
python3 prepare.py prepare "$data" "$bundle"

cpuset=$(python3 -c 'import os; ids=sorted(os.sched_getaffinity(0)); assert len(ids)>=4; print(",".join(map(str,ids[:4])))')
for precision in fp32 int8; do
  docker run --rm --network none --cpuset-cpus "$cpuset" --cpus 4 \
    --mount "type=bind,src=$bundle,dst=/input,readonly" \
    --mount "type=bind,src=$bundle/reference,dst=/output" \
    "$image" taskset -c "$cpuset" python /bench/bench.py vectors --size 310m \
    --precision "$precision" --docs 256 --queries 40 --threads 4 --label "dev-$precision"
done
python3 -c 'from pathlib import Path; import json,sys
lines=Path("/proc/cpuinfo").read_text().splitlines()
cpu=next(v.split(":",1)[1].strip() for v in lines if v.startswith("model name"))
flags=next(v.split(":",1)[1].split() for v in lines if v.startswith("flags"))
Path(sys.argv[1]).write_text(json.dumps({"cpu":cpu,"avx512_vnni":"avx512_vnni" in flags,"cpuset":sys.argv[2]})+"\n")
' "$bundle/reference/host.json" "$cpuset"
docker image save "$image" | gzip -6 >"$bundle/image.tar.gz"
cp run.py README.md "$bundle/"
python3 prepare.py manifest "$bundle" "$image"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$scratch" -cf - s0b-bench-bundle |
  gzip -1 >"$scratch/$filename"
(cd "$scratch" && sha256sum "$filename" >"$filename.sha256")
mv "$scratch/$filename" "$scratch/$filename.sha256" "$parent/"
