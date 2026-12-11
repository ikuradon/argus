#!/usr/bin/env bash
# Embedding QA pass 2: re-run runs that overlapped other tenants' load. Samples /proc/pressure/cpu every 2 s
# during the run; retries (up to 4 attempts) until the in-run max avg10 <= 10. Every attempt is kept.
set -uo pipefail
data=${1:?data dir}
shift
cd -- "$(dirname -- "$0")/../.."
export HF_HOME="$data/hf-cache" TORCH_HOME="$data/torch-cache"
export OPENBLAS_NUM_THREADS=1 TOKENIZERS_PARALLELISM=false OMP_NUM_THREADS=1 PYTHONDONTWRITEBYTECODE=1
py="$data/ml-venv/bin/python"
out=spike/ml/results/qa-embedding
log="$out/pressure-pass2.tsv"
psi() { awk '/^some/{print $2}' /proc/pressure/cpu | cut -d= -f2; }
run() { # size prec threads cap run
  local size=$1 prec=$2 th=$3 cap=$4 r=$5 file=model.onnx
  [[ $prec == int8 ]] && file=model_int8.onnx
  local base="${size}-${prec}-t${th}-cap${cap}-r${r}" f="$out/${size}-${prec}-t${th}-cap${cap}-r${r}.json"
  [[ -s $f ]] && return
  for attempt in 1 2 3 4; do
    for _ in $(seq 120); do
      (($(psi | cut -d. -f1) <= 3)) && break
      sleep 5
    done
    local b="$(psi) $(cut -d' ' -f1 /proc/loadavg)" tmp="$out/contended/$base-a$attempt.json"
    (while :; do
      psi
      sleep 2
    done >"$data/ml-runs/qa-embedding/psi-$base.txt") &
    local s=$!
    taskset -c 0-$((th - 1)) "$py" spike/ml/bench.py "$data/models/$size/onnx/$file" \
      "$data/models/$size/source/tokenizer.json" "$data/eval/sample-2000.jsonl" eval/queries.yaml "$tmp" \
      --threads "$th" --count 512 --max-tokens "$cap" --query-repeats 1 >/dev/null 2>&1
    kill $s 2>/dev/null
    wait $s 2>/dev/null
    local mx=$(sort -n "$data/ml-runs/qa-embedding/psi-$base.txt" | tail -1) a="$(psi) $(cut -d' ' -f1 /proc/loadavg)"
    printf '%s\tattempt %s\t%s\tbefore: %s\tafter: %s\tmax_in_run_avg10: %s\n' "$base" "$attempt" "$(date +%H:%M:%S)" "$b" "$a" "$mx" >>"$log"
    if (($(echo "$mx <= 10" | bc))) || [[ $attempt == 4 ]]; then
      cp "$tmp" "$f"
      return
    fi
  done
}
run 310m fp32 4 256 1
run 310m fp32 4 256 2
for cap in 128 256; do for r in 1 2; do run 310m int8 4 $cap $r; done; done
run 310m int8 8 128 1
echo DONE >>"$log"
