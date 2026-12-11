#!/usr/bin/env bash
set +x
set -euo pipefail
cd "$(dirname "$0")"
image=bitnamilegacy/minio:2025.4.22-debian-12-r0
toxi=ghcr.io/shopify/toxiproxy:2.12.0
name=argus-spike-r2-$$
scratch=$(mktemp -d)
rclone_bin=${RCLONE_BIN:-rclone}
cleanup() {
  docker rm -f "$name-proxy" "$name-minio" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
minio_port=$(free_port)
api_port=$(free_port)
proxy_port=$(free_port)
export CARGO_TARGET_DIR="$PWD/../tantivy/target"
cargo build --locked --release
binary="$CARGO_TARGET_DIR/release/argus-spike-r2"
docker network create "$name" >/dev/null
# Disposable local credentials. Port bindings allow only loopback access.
export MINIO_ROOT_USER=argus-local-fixture
export MINIO_ROOT_PASSWORD=argus-local-fixture-pass
docker run -d --name "$name-minio" --network "$name" -p "127.0.0.1:$minio_port:9000" \
  -e MINIO_ROOT_USER -e MINIO_ROOT_PASSWORD -e MINIO_BROWSER=off --log-driver none \
  --entrypoint /opt/bitnami/minio/bin/minio "$image" server /tmp/argus-fixture >/dev/null
minio=http://$(docker port "$name-minio" 9000/tcp)
timeout 45 bash -c 'until curl -fsS "$1/minio/health/ready" >/dev/null 2>&1; do sleep .2; done' _ "$minio"
export RCLONE_CONFIG="$scratch/rclone.conf"
touch "$RCLONE_CONFIG"
export RCLONE_CONFIG_MINIO_TYPE=s3 RCLONE_CONFIG_MINIO_PROVIDER=Minio
export RCLONE_CONFIG_MINIO_ACCESS_KEY_ID="$MINIO_ROOT_USER"
export RCLONE_CONFIG_MINIO_SECRET_ACCESS_KEY="$MINIO_ROOT_PASSWORD"
export RCLONE_CONFIG_MINIO_ENDPOINT="$minio"
"$rclone_bin" mkdir minio:argus-fixture
docker exec "$name-minio" sh -ec '
    export MC_HOST_local="http://${MINIO_ROOT_USER}:${MINIO_ROOT_PASSWORD}@127.0.0.1:9000"
    mc --config-dir /tmp/argus-mc anonymous set download local/argus-fixture/direct
' >/dev/null 2>&1
"$binary" build "$scratch/index" 200000
"$binary" local "$scratch/index" >"$scratch/mmap.json"
"$rclone_bin" copy "$scratch/index" minio:argus-fixture/direct --exclude '/.*'
docker run -d --name "$name-proxy" --network "$name" \
  -p "127.0.0.1:$api_port:8474" -p "127.0.0.1:$proxy_port:8666" "$toxi" -host 0.0.0.0 >/dev/null
api=http://$(docker port "$name-proxy" 8474/tcp)
proxy=http://$(docker port "$name-proxy" 8666/tcp)
timeout 45 bash -c 'until curl -fsS "$1/version" >/dev/null 2>&1; do sleep .2; done' _ "$api"
curl -fsS -X POST "$api/proxies" -H 'Content-Type: application/json' \
  -d '{"name":"minio","listen":"0.0.0.0:8666","upstream":"'"$name-minio"':9000"}' >/dev/null

for rep in 1 2; do
  for rtt in 0 20 50; do
    endpoint="$minio"
    if ((rtt)); then
      endpoint="$proxy"
      curl -fsS -X POST "$api/proxies/minio/toxics" -H 'Content-Type: application/json' \
        -d '{"name":"delay","type":"latency","stream":"downstream","attributes":{"latency":'"$rtt"',"jitter":0}}' >/dev/null
    fi
    "$binary" bench "$endpoint/argus-fixture/direct" |
      jq --argjson repeat "$rep" --argjson rtt "$rtt" \
        '. + {repeat:$repeat,injected_round_trip_ms:$rtt}' >"$scratch/direct-$rep-$rtt.json"
    if ((rtt)); then
      curl -fsS -X DELETE "$api/proxies/minio/toxics/delay" >/dev/null
    fi
  done
done
mkdir "$scratch/docker-config"
printf '%s\n' '[r2]' 'type = s3' 'provider = Minio' "endpoint = http://$name-minio:9000" \
  'no_check_bucket = true' >"$scratch/docker-config/rclone.conf"
docker exec "$name-minio" sh -ec '
    export MC_HOST_local="http://${MINIO_ROOT_USER}:${MINIO_ROOT_PASSWORD}@127.0.0.1:9000"
    mc --config-dir /tmp/argus-mc mb local/argus-backup
    mc --config-dir /tmp/argus-mc anonymous set public local/argus-backup
' >/dev/null 2>&1
ARGUS_RCLONE_CONFIG_DIR="$scratch/docker-config" ARGUS_R2_DOCKER_NETWORK="$name" \
  ARGUS_R2_BINARY="$binary" bash bench-r2.sh >"$scratch/gateway.json"
jq -e 'all(.queries[]; .startup.upstream_http_round_trips > 0 and
    .samples[0].upstream_http_round_trips > 0)' "$scratch/gateway.json" >/dev/null
remaining=$("$rclone_bin" lsf minio:argus-backup/argus-spike --recursive --files-only)
test -z "$remaining"
test "$("$rclone_bin" lsf minio:argus-fixture/direct --include 'objects.json')" = objects.json
jq -n --arg minio_image "$(docker image inspect "$image" --format '{{.Id}}')" \
  --arg toxi_image "$(docker image inspect "$toxi" --format '{{.Id}}')" \
  --slurpfile gateway "$scratch/gateway.json" \
  --slurpfile direct <(cat "$scratch"/direct-*.json) \
  --slurpfile mmap "$scratch/mmap.json" \
  '{minio_image:$minio_image,toxiproxy_image:$toxi_image,
      direct:$direct,local_mmap:$mmap[0],gateway_verification:$gateway[0],
      test_prefix_empty_after_cleanup:true}'
