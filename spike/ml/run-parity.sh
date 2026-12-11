#!/usr/bin/env bash
set -euo pipefail
data=${1:?data directory}
shift
export HF_HOME="$data/hf-cache" TORCH_HOME="$data/torch-cache"
export OPENBLAS_NUM_THREADS=1 TOKENIZERS_PARALLELISM=false RAYON_NUM_THREADS=1
export OMP_NUM_THREADS=1 PYTHONDONTWRITEBYTECODE=1
py="$data/ml-venv/bin/python"
so="$data/ml-venv/lib/python3.12/site-packages/onnxruntime/capi/libonnxruntime.so.1.24.4"
cpus=${ARGUS_PARITY_CPUS:-12-15}
sample="$data/eval/sample-2000.jsonl"
cd -- "$(dirname -- "$0")/../.."
for size in "$@"; do
  model="$data/models/$size"
  work="$data/ml-runs/parity/$size"
  mkdir -p "$work"
  for key in fp32-t4 int8-t4 torch-t4 fp32-t16; do
    if [[ -s "$work/$key/run.json" ]]; then continue; fi
    cores="$cpus"
    threads=4
    if [[ "$key" == fp32-t16 ]]; then
      cores=0-15
      threads=16
    fi
    printf '%s %s\n' "$size" "$key"
    taskset -c "$cores" "$py" spike/ml/parity.py "$model" "$sample" eval/queries.yaml \
      "$work/$key" --backend "${key%-t*}" --threads "$threads"
  done
  taskset -c "$cpus" "$data/ml-cargo/release/argus-ort-parity" "$so" "$model/onnx/model.onnx" \
    "$model/source/tokenizer.json" "$work/fp32-t4/rust-input.json" 4 "$work/rust-t4.json"
  "$py" spike/ml/parity-report.py "$work" "spike/ml/results/$size-parity.json" \
    --top10 "spike/ml/results/$size-sample-top10.json"
done
