#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
data=${ARGUS_EVAL_DATA:-data/eval}
test -f "$data/READY"
# The known items are not published; they live beside the corpus.
export ARGUS_KNOWN_ITEMS=${ARGUS_KNOWN_ITEMS:-"$data/known-items.yaml"}
scratch_root=${ARGUS_SPIKE_SCRATCH:-"$(dirname "$data")/s0a-index"}
mkdir -p "$scratch_root"
scratch=$(mktemp -d "$scratch_root/eval.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT
export CARGO_TARGET_DIR="$PWD/../tantivy/target"
cargo build --locked --release
"$CARGO_TARGET_DIR/release/argus-spike-eval" "$data/events.jsonl.zst" "$scratch" "$@"
