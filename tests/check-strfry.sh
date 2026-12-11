#!/usr/bin/env bash
set -euo pipefail
if ! command -v docker >/dev/null || ! docker info >/dev/null 2>&1; then
  if [[ ${ARGUS_ALLOW_SKIP:-0} == 1 ]]; then
    printf '%s\n' 'SKIP: Docker daemon unavailable'
    exit 0
  fi
  printf '%s\n' 'ERROR: Docker daemon unavailable (set ARGUS_ALLOW_SKIP=1 to skip)' >&2
  exit 1
fi

image=argus-spike-strfry:4cd3cf6
repo=${STRFRY_SOURCE:-"$HOME/src/strfry"}
if ! docker image inspect "$image" >/dev/null 2>&1; then
  bash spike/strfry/build.sh
fi

config=$(mktemp)
name="argus-s1-strfry-$$"
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; rm -f "$config"' EXIT
git -C "$repo" show 4cd3cf6:strfry.conf |
  sed -e 's/bind = "127.0.0.1"/bind = "0.0.0.0"/' \
    -e 's|db = "./strfry-db/"|db = "/tmp/strfry-db/"|' >"$config"
chmod 644 "$config"
docker run -d --name "$name" -p 127.0.0.1::7777 --log-driver none \
  --mount "type=bind,src=$config,dst=/app/strfry.conf,readonly" \
  --entrypoint /bin/sh "$image" -ec 'mkdir /tmp/strfry-db; exec /app/strfry relay' >/dev/null
address=$(docker port "$name" 7777/tcp)
timeout 40 bash -c 'until curl -sS -o /dev/null --max-time 1 "http://$1"; do sleep .2; done' _ "$address" 2>/dev/null
ARGUS_STRFRY_ADDRESS="$address" cargo test --locked -p argus-nostr --test protocol strfry_tao_canonical_id_round_trip -- --ignored --exact
