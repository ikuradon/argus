#!/usr/bin/env bash
set -euo pipefail
data=${1:?data directory}
shift
cpus_start=${ARGUS_CPU_START:-0}
export HF_HOME="$data/hf-cache" TORCH_HOME="$data/torch-cache"
export OPENBLAS_NUM_THREADS=1 TOKENIZERS_PARALLELISM=false OMP_NUM_THREADS=1 PYTHONDONTWRITEBYTECODE=1
py="$data/ml-venv/bin/python"
cd -- "$(dirname -- "$0")/../.."
if [[ ! -f "$data/eval/sample-2000.jsonl" ]]; then
  "$py" spike/ml/sample.py "$data/eval/events.jsonl.zst" "$data/eval/sample-2000.jsonl"
fi
for size in "$@"; do
  if [[ "${ARGUS_CPU_BASELINE:-1}" == 0 ]]; then continue; fi
  for precision in ${ARGUS_CPU_PRECISIONS:-fp32 int8}; do
    file=model.onnx
    if [[ "$precision" == int8 ]]; then file=model_int8.onnx; fi
    for threads in ${ARGUS_CPU_THREADS:-4 16}; do
      for run in 1 2; do
        out="spike/ml/results/${size}-${precision}-t${threads}-r${run}.json"
        if [[ -s "$out" ]]; then continue; fi
        printf '%s\n' "$out"
        start=$cpus_start
        if [[ "$threads" == 16 ]]; then start=0; fi
        taskset -c "$start-$((start + threads - 1))" "$py" spike/ml/bench.py \
          "$data/models/$size/onnx/$file" "$data/models/$size/source/tokenizer.json" \
          "$data/eval/sample-2000.jsonl" eval/queries.yaml "$out" --threads "$threads"
      done
    done
  done
done

if [[ " $* " == *" 310m "* && "${ARGUS_CPU_CAPS:-1}" == 1 ]]; then
  for precision in ${ARGUS_CPU_PRECISIONS:-fp32 int8}; do
    file=model.onnx
    if [[ "$precision" == int8 ]]; then file=model_int8.onnx; fi
    for threads in 4 8; do
      for tokens in 128 256 512; do
        if [[ "$threads" == 4 && "$tokens" == 128 ]]; then continue; fi
        for run in 1 2; do
          out="spike/ml/results/310m-${precision}-t${threads}-cap${tokens}-r${run}.json"
          if [[ -s "$out" ]]; then continue; fi
          printf '%s\n' "$out"
          taskset -c "$cpus_start-$((cpus_start + threads - 1))" "$py" spike/ml/bench.py \
            "$data/models/310m/onnx/$file" "$data/models/310m/source/tokenizer.json" \
            "$data/eval/sample-2000.jsonl" eval/queries.yaml "$out" \
            --threads "$threads" --max-tokens "$tokens"
        done
      done
    done
  done
fi
