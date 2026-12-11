#!/usr/bin/env bash
set +x
set -euo pipefail
umask 077
archive=$(realpath "${1:?path to r2-bench-bundle.tar.gz}")
image=bitnamilegacy/minio:2025.4.22-debian-12-r0
scratch=$(mktemp -d)
name="argus-bundle-test-$$"
cleanup() {
  docker rm -f "$name-minio" >/dev/null 2>&1 || true
  docker network rm "$name" >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT
(cd "$(dirname "$archive")" && sha256sum -c "$(basename "$archive").sha256" >&2)
mkdir "$scratch/unpacked" "$scratch/config"
tar -xzf "$archive" -C "$scratch/unpacked"
bundle="$scratch/unpacked/r2-bench-bundle"
docker run --rm --network none --platform linux/amd64 \
  --mount "type=bind,src=$bundle,dst=/bundle,readonly" ubuntu:22.04 \
  /bundle/argus-spike-r2 build /tmp/index 20
docker network create "$name" >/dev/null
export MINIO_ROOT_USER=argus-bundle-fixture
export MINIO_ROOT_PASSWORD
MINIO_ROOT_PASSWORD=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
docker run -d --name "$name-minio" --network "$name" --network-alias minio \
  --log-driver none -e MINIO_ROOT_USER -e MINIO_ROOT_PASSWORD -e MINIO_BROWSER=off \
  --entrypoint /opt/bitnami/minio/bin/minio "$image" server /tmp/argus-fixture >/dev/null
unset MINIO_ROOT_PASSWORD MINIO_ROOT_USER

mc() {
  docker exec "$name-minio" sh -ec '
        export MC_HOST_local="http://${MINIO_ROOT_USER}:${MINIO_ROOT_PASSWORD}@127.0.0.1:9000"
        exec mc --config-dir /tmp/argus-mc "$@"
    ' _ "$@"
}
for attempt in {1..30}; do
  if mc ready local >/dev/null 2>&1; then break; fi
  sleep .2
done
mc mb local/argus-backup >/dev/null
# The anonymous permission only applies to a disposable bucket on the private fixture network.
mc anonymous set public local/argus-backup >/dev/null
mc cp /etc/hostname local/argus-backup/argus-spike/keep >/dev/null
mc cp /etc/hostname local/argus-backup/outside/keep >/dev/null
printf '%s\n' '[r2]' 'type = s3' 'provider = Minio' 'endpoint = http://minio:9000' \
  'no_check_bucket = true' >"$scratch/config/rclone.conf"

start=$(date +%s%3N)
(
  cd "$scratch/unpacked"
  ARGUS_RCLONE_CONFIG_DIR="$scratch/config" ARGUS_R2_DOCKER_NETWORK="$name" \
    bash ./r2-bench-bundle/bench-r2.sh
) >"$scratch/result.json"
elapsed=$(($(date +%s%3N) - start))
jq -e '.test_prefix_removed and (.queries | length == 3) and
    all(.queries[]; .startup.upstream_http_round_trips > 0
        and .samples[0].upstream_http_round_trips > 0
        and all(.samples[1:][]; .upstream_http_round_trips == 0))' "$scratch/result.json" >/dev/null
mc ls --recursive --json local/argus-backup | jq -es \
  '(map(.key) | sort) == ["argus-spike/keep","outside/keep"]' >/dev/null
containers=$(docker ps -a --filter network="$name" --format '{{.Names}}')
test "$containers" = "$name-minio"
jq --argjson elapsed "$elapsed" --arg image "$(docker image inspect "$image" --format '{{.Id}}')" \
  '. + {elapsed_ms:$elapsed,minio_image:$image,ubuntu_22_04_binary_smoke:true,
       unrelated_objects_preserved:true,trial_containers_removed:true}' "$scratch/result.json"
