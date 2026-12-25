#!/usr/bin/env bash
# The Laya parity test (design §10): the Rust port against the official laya package on real posts.
# Usage: tools/laya-parity/run.sh EVENTS_JSONL_ZST MODEL_DIR LAYA_VENV OUT_DIR [CPUS]
# Needs the Hugging Face cache of the checkpoint (HF_HOME) and runs offline. CPUS (default 4) caps
# both halves with taskset; each half runs CPUS shards of one single-threaded session.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
events=$1 model=$2 venv=$3 out=$4 cpus=${5:-4}
mkdir -p "$out"
export HF_HUB_OFFLINE=1
python3 -I "$here/make_set.py" "$events" "$out/input.jsonl" | tee "$out/set.json"
cargo build --locked --release -p argus-scorer --example laya_parity
rust=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release/examples/laya_parity
split -n "r/$cpus" -d -a 2 "$out/input.jsonl" "$out/shard."
for precision in fp32 int8; do
  # One half at a time, so at most CPUS graphs are in memory.
  for half in py rs; do
    pids=()
    for shard in "$out"/shard.[0-9][0-9]; do
      n=${shard##*.}
      core=$((10#$n % cpus))
      if [[ $half == py ]]; then
        taskset -c "$core" "$venv/bin/python" -I "$here/reference.py" "$model" "$precision" 256 "$shard" "$shard.py.$precision" &
      else
        taskset -c "$core" "$rust" "$model" "$precision" 256 "$shard" "$shard.rs.$precision" &
      fi
      pids+=($!)
    done
    for pid in "${pids[@]}"; do wait "$pid"; done
  done
  cat "$out"/shard.[0-9][0-9].py.$precision >"$out/reference.$precision.jsonl"
  cat "$out"/shard.[0-9][0-9].rs.$precision >"$out/rust.$precision.jsonl"
  python3 -I "$here/compare.py" "$out/reference.$precision.jsonl" "$out/rust.$precision.jsonl" |
    tee "$out/result.$precision.json" || true
done
# fp32 decides (int8 is reported only: its flips are gate G3's business).
python3 -I "$here/compare.py" "$out/reference.fp32.jsonl" "$out/rust.fp32.jsonl" >/dev/null
