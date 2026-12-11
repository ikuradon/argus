#!/usr/bin/env bash
# Embedding QA: re-measure CPU embedding throughput with PSI/loadavg recorded around each run.
set -uo pipefail
data=${1:?data dir}
cd -- "$(dirname -- "$0")/../.."
export HF_HOME="$data/hf-cache" TORCH_HOME="$data/torch-cache"
export OPENBLAS_NUM_THREADS=1 TOKENIZERS_PARALLELISM=false OMP_NUM_THREADS=1 PYTHONDONTWRITEBYTECODE=1
py="$data/ml-venv/bin/python"
out=spike/ml/results/qa-embedding
log="$out/pressure.tsv"
psi() { awk '/^some/{print $2}' /proc/pressure/cpu | cut -d= -f2; }
run() { # size precision threads cap run
  local size=$1 prec=$2 th=$3 cap=$4 r=$5 file=model.onnx
  [[ $prec == int8 ]] && file=model_int8.onnx
  local f="$out/${size}-${prec}-t${th}-cap${cap}-r${r}.json"
  [[ -s $f ]] && return
  # wait until quiet (avg10<=10), up to 5 min
  for _ in $(seq 60); do
    (($(psi | cut -d. -f1) <= 10)) && break
    sleep 5
  done
  local b="$(psi) $(cut -d' ' -f1-3 /proc/loadavg)"
  taskset -c 0-$((th - 1)) "$py" spike/ml/bench.py "$data/models/$size/onnx/$file" \
    "$data/models/$size/source/tokenizer.json" "$data/eval/sample-2000.jsonl" eval/queries.yaml "$f" \
    --threads "$th" --count 512 --max-tokens "$cap" --query-repeats 1 >"$data/ml-runs/qa-embedding/$(basename "$f").stdout" 2>&1
  local a="$(psi) $(cut -d' ' -f1-3 /proc/loadavg)"
  printf '%s\t%s\t%s\t%s\n' "$(basename "$f")" "$(date +%H:%M:%S)" "before: $b" "after: $a" >>"$log"
}
for size in 30m 310m; do for prec in fp32 int8; do for cap in 128 256; do for r in 1 2; do
  run $size $prec 4 $cap $r
done; done; done; done
run 310m int8 8 128 1
echo DONE >>"$log"
