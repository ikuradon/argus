#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
image=argus-spike-strfry:4cd3cf6
repo=${STRFRY_SOURCE:-"$HOME/src/strfry"}
config=$(mktemp)
name="argus-spike-strfry-$$"
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; rm -f "$config"' EXIT
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
git -C "$repo" show 4cd3cf6:strfry.conf |
  sed -e 's/bind = "127.0.0.1"/bind = "0.0.0.0"/' \
    -e 's|maxSyncEvents = .*|maxSyncEvents = 520|' \
    -e 's|maxFilterLimitCount = .*|maxFilterLimitCount = 500|' \
    -e 's|db = "./strfry-db/"|db = "/tmp/strfry-db/"|' >"$config"
chmod 644 "$config"
docker run -d --name "$name" -p "127.0.0.1:$port:7777" --log-driver none \
  --mount "type=bind,src=$config,dst=/app/strfry.conf,readonly" \
  --entrypoint /bin/sh "$image" -ec 'mkdir /tmp/strfry-db; exec /app/strfry relay' >/dev/null
timeout 40 bash -c 'until curl -sS -o /dev/null --max-time 1 "http://127.0.0.1:$1"; do sleep .2; done' _ "$port" 2>/dev/null
export CARGO_TARGET_DIR="$PWD/../tantivy/target"
cargo build --release --locked
"$CARGO_TARGET_DIR/release/argus-spike-strfry" "$port"
