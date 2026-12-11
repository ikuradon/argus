#!/usr/bin/env bash
set -euo pipefail
data=${1:?data directory}
input=${2:?input directory}
label=${3:?result label}
shift 3
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 PYTHONDONTWRITEBYTECODE=1
py="$data/ml-venv/bin/python"
cpus=${ARGUS_ANN_CPUS:-8-11}
cd -- "$(dirname -- "$0")/../.."
mkdir -p "$data/ml-runs/indices"
for dimension in "$@"; do
  for method in ${ARGUS_ANN_METHODS:-i8 f16 ivfpq}; do
    for run in 1 2; do
      prefix="spike/vectors/results/$label-$dimension-$method-r$run"
      if [[ -s "$prefix-search.json" ]]; then continue; fi
      index="$data/ml-runs/indices/$label-$dimension-$method-r$run.index"
      printf '%s\n' "$prefix"
      if [[ ! -s "$index" || ! -s "$prefix-build.json" ]]; then
        taskset -c "$cpus" "$py" spike/vectors/ann.py build "$method" \
          "$input/$dimension" "$index" "$prefix-build.json" --threads 4
      fi
      taskset -c "$cpus" "$py" spike/vectors/ann.py search "$method" \
        "$input/$dimension" "$index" "$prefix-search.json" --threads 4
      rm -- "$index"
    done
  done
done
