#!/usr/bin/env bash
# Runtime prerequisites: Bash, Docker, python3, curl, jq, timeout.
# Estimated on the production host: 1–3 minutes with the rclone image already present.
set +x
set -euo pipefail
umask 077
bundle=$(cd "$(dirname "$0")" && pwd)
binary=${ARGUS_R2_BINARY:-"$bundle/argus-spike-r2"}
config=${ARGUS_RCLONE_CONFIG_DIR:-/root/.config/rclone}
image=${ARGUS_RCLONE_IMAGE:-rclone/rclone:latest}
[[ $# == 0 ]] || exit 2
if [[ ! -x "$binary" || "$config" != /* || ! -r "$config/rclone.conf" ]]; then
  printf '%s\n' 'Expected the bundled executable and a readable absolute rclone config directory.' >&2
  exit 1
fi

run_id=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
prefix="argus-spike/range-$run_id"
remote="r2:argus-backup/$prefix" # example remote and bucket
name="argus-r2-$run_id"
scratch=$(mktemp -d)
network=${ARGUS_R2_DOCKER_NETWORK:-"$name"}
owns_network=0
dirty=0
sandbox=(--network "$network" --log-driver none
  --mount "type=bind,src=$config,dst=/config/rclone,readonly")
config_flag=(--config /config/rclone/rclone.conf --log-level ERROR)
purge() {
  timeout 90 docker run --rm --name "$name-purge" "${sandbox[@]}" "$image" \
    "${config_flag[@]}" purge "$remote" >/dev/null 2>&1
}
cleanup() {
  local status=$?
  trap - EXIT
  docker rm -f "$name-gateway" "$name-copy" "$name-purge" "$name-version" >/dev/null 2>&1 || true
  if ((dirty)) && ! purge; then
    printf 'Trial prefix cleanup failed (%s).\n' "$prefix" >&2
    status=1
  fi
  docker rm -f "$name-purge" >/dev/null 2>&1 || true
  if ((owns_network)); then
    if ! docker network rm "$network" >/dev/null 2>&1; then
      printf 'Trial Docker network cleanup failed (%s).\n' "$network" >&2
      status=1
    fi
  fi
  rm -rf "$scratch"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ -z ${ARGUS_R2_DOCKER_NETWORK:-} ]]; then
  docker network create "$network" >/dev/null
  owns_network=1
fi
version=$(timeout 90 docker run --rm --name "$name-version" --network none --log-driver none "$image" version | sed -n '1p')
if ! python3 -c 'import re,sys; m=re.fullmatch(r"rclone v(\d+)\.(\d+)\.(\d+).*",sys.argv[1]); sys.exit(not(m and tuple(map(int,m.groups())) >= (1,72,1)))' "$version"; then
  printf '%s\n' 'The rclone Docker image must provide rclone 1.72.1 or later.' >&2
  exit 1
fi

"$binary" build "$scratch/index" 2000
dirty=1
if ! timeout 90 docker run --rm --name "$name-copy" "${sandbox[@]}" \
  --mount "type=bind,src=$scratch/index,dst=/index,readonly" "$image" \
  "${config_flag[@]}" copy /index "$remote" --exclude '/.*' >/dev/null 2>&1; then
  printf 'Trial index upload failed (%s).\n' "$prefix" >&2
  exit 1
fi
read -r port metrics_port < <(python3 -c 'import socket; a=socket.socket(); b=socket.socket(); a.bind(("127.0.0.1",0)); b.bind(("127.0.0.1",0)); print(a.getsockname()[1],b.getsockname()[1])')
if ! docker run -d --name "$name-gateway" "${sandbox[@]}" \
  -p "127.0.0.1:$port:8080" -p "127.0.0.1:$metrics_port:8686" "$image" \
  "${config_flag[@]}" serve http "$remote" --addr 0.0.0.0:8080 \
  --vfs-cache-mode off --vfs-read-chunk-size 16Ki --vfs-read-chunk-size-limit 16Ki \
  --metrics-addr 0.0.0.0:8686 --buffer-size 0 >/dev/null 2>&1; then
  printf 'Trial gateway startup failed (%s).\n' "$prefix" >&2
  exit 1
fi
endpoint="http://127.0.0.1:$port"
if ! timeout 30 bash -c 'until curl --noproxy "*" -fsS --max-time 1 "$1/objects.json" >/dev/null 2>&1; do sleep .1; done' _ "$endpoint"; then
  printf 'Trial gateway did not become ready (%s).\n' "$prefix" >&2
  exit 1
fi
"$binary" bench "$endpoint" "http://127.0.0.1:$metrics_port/metrics" >"$scratch/result.json"
docker rm -f "$name-gateway" >/dev/null 2>&1
if ! purge; then
  printf 'Trial prefix removal failed (%s).\n' "$prefix" >&2
  exit 1
fi
dirty=0
jq --arg version "$version" '. + {backend:"Docker rclone serve http",rclone:$version,
    request_counts_at:["client-to-gateway","rclone outbound HTTP transport"],
    test_prefix_removed:true}' "$scratch/result.json"
