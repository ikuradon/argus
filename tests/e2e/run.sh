#!/usr/bin/env bash
set -euo pipefail

if ! command -v docker >/dev/null || ! timeout 10s docker info >/dev/null 2>&1; then
  if [[ ${ARGUS_E2E_ALLOW_NO_DOCKER:-0} == 1 ]]; then
    echo "SKIP: Docker unavailable (ARGUS_E2E_ALLOW_NO_DOCKER=1)" >&2
    exit 0
  fi
  echo "ERROR: a working Docker daemon is required by just e2e" >&2
  exit 1
fi

if ! docker image inspect argus-spike-strfry:4cd3cf6 >/dev/null 2>&1; then
  bash spike/strfry/build.sh
fi
docker build --tag argus-e2e-strfry:4cd3cf6 tests/e2e

run_dir=$(mktemp -d "${ARGUS_E2E_TMPDIR:-/var/tmp}/argus-e2e-run.XXXXXX")
export ARGUS_E2E_RUN_DIR="$run_dir"
export ARGUS_E2E_NOSTR_CLIENT="$run_dir/nostr-client"
mkdir "$ARGUS_E2E_NOSTR_CLIENT"
trap 'rm -r -- "$ARGUS_E2E_NOSTR_CLIENT"; rmdir "$run_dir"' EXIT
cp tests/e2e/nostr-client/package*.json "$ARGUS_E2E_NOSTR_CLIENT/"
npm ci --prefix "$ARGUS_E2E_NOSTR_CLIENT" --ignore-scripts --no-audit --no-fund
export ARGUS_E2E_RUN_ID=${run_dir##*/}
status=0
cargo test --locked -p argus --features docker-e2e --test s2b -- --nocapture \
  --test-threads "${ARGUS_E2E_TEST_THREADS:-4}" || status=$?
remaining=$(docker ps -a --filter "label=org.argus.e2e.run=$ARGUS_E2E_RUN_ID" --format '{{.Names}}')
if [[ -n $remaining ]]; then
  printf 'Leaked containers for %s:\n%s\n' "$ARGUS_E2E_RUN_ID" "$remaining" >&2
  exit 1
fi
exit "$status"
