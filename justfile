eval_data := env_var_or_default("ARGUS_EVAL_DATA", "data/eval")

check: check-format check-artemis-deps check-backfill-deps check-night check-maintenance check-serve-identity
  cargo fmt --all --check
  cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
  cargo test --locked --workspace
  cargo deny --locked check

# Non-Rust source formats with no Node dependency.
check-format:
  bash tools/format-extra.sh native

# Pre-upgrade gate for ingest (docs/operations.md §5.2): stop ingest gracefully, then run the full
# integrity check on a copy of state/meta.redb. The check takes the data directory lock
# (.ingest.lock) and refuses to run beside a writer. A failure stops here with a non-zero exit and
# the upgrade must not continue. Needs the usual compose environment, and the binary of the image
# that is selected now must have the `meta-check` command (docs/history/runbook.md covers the first
# upgrade to a release that has it).
meta-check compose="deploy/compose.yaml":
  docker compose -f {{compose}} stop -t 60 ingest
  docker compose -f {{compose}} run --rm --no-deps ingest meta-check

# The example R2 copy job (D49) against a stub rclone.
check-maintenance:
  bash tests/r2-meta-export.sh

# deploy/compose.yaml: every Argus service unprivileged, serve on its five networks only, and the
# identity a process gets with serve's options (UID 23102, no capability, no_new_privs), and the
# listeners of deploy/argus.toml. Skipped without Docker.
check-serve-identity:
  ARGUS_ALLOW_SKIP=1 bash tests/serve-identity.sh

# deploy/measure/night.sh stops ingest gracefully and before the cutoff (stub docker, fake clock).
check-night:
  bash tests/night-stop.sh

check-artemis-deps: (_check-storage-deps "argus-artemis")

check-backfill-deps: (_check-storage-deps "argus-backfill")

_check-storage-deps package:
  #!/usr/bin/env bash
  set -euo pipefail
  tree=$(cargo tree --locked -p "{{package}}" --all-features --target all --edges normal,build,dev --prefix none)
  if grep -E '^(tantivy|redb) v' <<< "$tree"; then
    exit 1
  else
    result=$?
    if (( result != 1 )); then exit "$result"; fi
  fi

check-data:
  ARGUS_EVAL_DATA="{{eval_data}}" ARGUS_REQUIRE_DATA=1 cargo test --locked --release -p argus-nostr --test protocol real_corpus_ids_and_signatures -- --exact --nocapture
  ARGUS_EVAL_DATA="{{eval_data}}" ARGUS_REQUIRE_DATA=1 cargo test --locked --release -p argus-index --test corpus corpus_standard_field_matches_word_and_q22_ground_truth -- --exact --nocapture
  ARGUS_EVAL_DATA="{{eval_data}}" ARGUS_REQUIRE_DATA=1 cargo test --locked --release -p argus --test s2a corpus_backfill_spool_ingest -- --ignored --exact --nocapture

check-strfry:
  bash tests/check-strfry.sh

# --- WebUI (web/): Node 24 is required for these recipes only. `just check` never needs Node. ---
_web-node:
  node -e 'if (process.versions.node.split(".")[0] !== "24") throw Error("Node.js 24 is required for WebUI and JavaScript/YAML checks")'

web-install: _web-node
  cd web && npm ci --ignore-scripts --no-audit --no-fund

web-build: _web-node
  cd web && npm run build

web-fmt: _web-node
  cd web && npm run fmt

web-test: _web-node
  cd web && npm test

# Formatting (oxfmt + prettier for .svelte), lint (oxlint + eslint), svelte-check, safety, licenses, budgets.
web-check: web-build
  cd web && npm run check

web-repro: _web-node
  cd web && npm run repro

# Needs network access to the npm registry (the offline-capable checks are web-check/web-test).
web-audit: _web-node
  cd web && npm audit --omit=dev && npm audit signatures

# Builds the UI and the binary that embeds it (ARGUS_REQUIRE_WEB=1), then drives it in Chromium
# against a disposable OpenSearch like a deployment with OpenSearch (`ingest --once` fills it through its mirror). The
# stack deletes the argus-* indices of that cluster.
web-e2e os_url: web-build
  ARGUS_REQUIRE_WEB=1 cargo build --locked -p argus
  cd web && ARGUS_E2E_OS_URL={{os_url}} npx playwright test

# The smoke subset in Firefox (needs `npx playwright install firefox`).
web-e2e-firefox os_url: web-build
  ARGUS_REQUIRE_WEB=1 cargo build --locked -p argus
  cd web && ARGUS_E2E_OS_URL={{os_url}} ARGUS_FIREFOX=1 npx playwright test --project=firefox

web-screens os_url: web-build
  ARGUS_REQUIRE_WEB=1 cargo build --locked -p argus
  cd web && ARGUS_E2E_OS_URL={{os_url}} ARGUS_SCREENS_DIR={{justfile_directory()}}/docs/screens npx playwright test e2e/screens.spec.ts

web-embed-check: web-build
  bash tests/web-embed.sh

web-traefik:
  python3 tests/traefik-listeners.py

check-node-format: _web-node
  bash tools/format-extra.sh node

# Everything, including the WebUI (against a disposable OpenSearch). `just check` stays Node-free.
check-all os_url: check check-node-format web-check web-test (web-e2e os_url) web-embed-check

check-s3r:
  node -e 'if (process.versions.node.split(".")[0] !== "24") throw Error("Node.js 24 is required")'
  cargo test --locked -p argus-serve s3r_ -- --nocapture --test-threads=1
  cargo test --locked -p argus-serve s3r_c10_rejects_delay_before_matching -- --ignored --nocapture
  node --test tests/s3r/c10-runner.test.mjs

e2e:
  bash tests/e2e/run.sh

# The tests that need OpenSearch, against a disposable cluster (the image of deploy/opensearch/):
# the client and mapping, the mirror, and serve's search and live paths (release: serve's live tests
# need it to prepare a step in time). They delete the argus-* indices of that cluster. `just check`
# runs none of them. `os_live_step_latency` is a measurement, not a test, and is left out.
check-os os_url:
  ARGUS_OS_URL={{os_url}} cargo test --locked --release -p argus-os --test container -- --ignored
  ARGUS_OS_URL={{os_url}} cargo test --locked --release -p argus-mirror container
  ARGUS_OS_URL={{os_url}} cargo test --locked --release -p argus-serve os_container -- --ignored --skip os_live_step_latency
