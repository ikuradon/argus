#!/usr/bin/env bash
# Usage: tests/e2e/run.sh [test name filters...] (no filter: the whole suite).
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
  bash tests/strfry/build.sh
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
# Serve searches OpenSearch and ingest mirrors into it: one disposable node for the run, unless
# ARGUS_E2E_OS_URL names one (the tests delete every argus-* index on it).
opensearch=
if [[ -z ${ARGUS_E2E_OS_URL:-} ]]; then
  opensearch="argus-e2e-os-$ARGUS_E2E_RUN_ID"
  docker run -d --rm --name "$opensearch" -p 127.0.0.1::9200 \
    --cpus 4 --memory 2560m --memory-swap 2560m --ulimit nofile=65536:65536 --init \
    -e OPENSEARCH_JAVA_OPTS="-Xms1g -Xmx1g -XX:-HeapDumpOnOutOfMemoryError" -e DISABLE_SECURITY_PLUGIN=true \
    -v "$PWD/deploy/opensearch/opensearch.yml:/usr/share/opensearch/config/opensearch.yml:ro" \
    "${ARGUS_OPENSEARCH_IMAGE:-argus-opensearch:3.10.1-sudachi-security}" >/dev/null
  trap 'docker rm -f "$opensearch" >/dev/null; rm -r -- "$ARGUS_E2E_NOSTR_CLIENT"; rmdir "$run_dir"' EXIT
  ARGUS_E2E_OS_URL="http://$(docker port "$opensearch" 9200/tcp | head -n 1)"
  export ARGUS_E2E_OS_URL
  for _ in $(seq 120); do
    curl --silent --fail --noproxy '*' "$ARGUS_E2E_OS_URL/_cluster/health?wait_for_status=yellow&timeout=1s" >/dev/null && break
    sleep 1
  done
  curl --silent --show-error --fail --noproxy '*' "$ARGUS_E2E_OS_URL/_cluster/health?wait_for_status=yellow&timeout=1s" >/dev/null
fi
status=0
cargo test --locked -p argus --features docker-e2e --test s2b -- --nocapture \
  --test-threads "${ARGUS_E2E_TEST_THREADS:-4}" "$@" || status=$?
remaining=$(docker ps -a --filter "label=org.argus.e2e.run=$ARGUS_E2E_RUN_ID" --format '{{.Names}}')
if [[ -n $remaining ]]; then
  printf 'Leaked containers for %s:\n%s\n' "$ARGUS_E2E_RUN_ID" "$remaining" >&2
  exit 1
fi
exit "$status"
