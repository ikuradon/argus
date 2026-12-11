#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export CARGO_TARGET_DIR="$PWD/../tantivy/target"
deny=${CARGO_DENY_BIN:-cargo-deny}
deny_rc=0
"$deny" --locked --format json --manifest-path ./Cargo.toml --config deny.toml check --show-stats licenses \
  >/dev/null 2>"$scratch/deny.jsonl" || deny_rc=$?
cargo metadata --locked --all-features --filter-platform x86_64-unknown-linux-gnu --format-version 1 |
  jq '[.packages[] | select(.name | test("^(tantivy|lindera|lindera-ipadic|lindera-unidic|ort|ort-sys|negentropy|tokenizers|usearch|redb|secp256k1)$")) |
        {name,version,license}]' >"$scratch/main-crates.json"
ort_rc=0
cargo build --manifest-path ort/Cargo.toml --locked --release >/dev/null 2>"$scratch/ort.log" || ort_rc=$?
if ((ort_rc == 0)); then
  binary="$CARGO_TARGET_DIR/release/argus-spike-ort"
  "$binary" >"$scratch/runtime.txt"
  ldd "$binary" >"$scratch/dependencies.txt"
  shared=false
  if rg -qi onnxruntime "$scratch/dependencies.txt"; then shared=true; fi
  sed -E -i 's/ \(0x[0-9a-f]+\)//g' "$scratch/dependencies.txt"
  jq -n --argjson bytes "$(stat -c %s "$binary")" \
    --argjson shared "$shared" \
    --rawfile runtime "$scratch/runtime.txt" --rawfile linked "$scratch/dependencies.txt" \
    '{runtime:$runtime,binary_bytes:$bytes,dynamic_dependencies:($linked|split("\n")|map(select(length>0))),
          onnxruntime_shared_dependency:$shared}' >"$scratch/ort.json"
else
  jq -n --argjson exit "$ort_rc" --rawfile log "$scratch/ort.log" \
    '{build_exit:$exit,build_diagnostics:($log | split("\n") | map(select(length>0)) | .[-30:])}' >"$scratch/ort.json"
fi
jq -n --arg deny_version "$("$deny" --version)" --argjson deny_exit "$deny_rc" \
  --slurpfile main "$scratch/main-crates.json" --slurpfile ort "$scratch/ort.json" \
  --arg rust "$(rustc --version)" \
  --slurpfile diagnostics <(jq -Rc 'fromjson? | select(.type == "diagnostic" or .type == "summary")' "$scratch/deny.jsonl") \
  '{rust:$rust,ort:$ort[0],cargo_deny:{version:$deny_version,exit_code:$deny_exit,
      diagnostics:$diagnostics},main_crates:$main[0]}'
