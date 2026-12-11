#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --locked
binary="$PWD/target/release/argus-spike-tantivy"
scratch=$(mktemp -d)
name="argus-spike-tantivy-$$"
image=debian:bookworm-slim
cleanup() {
  if [[ $? != 0 ]]; then docker logs "$name-serve" >&2 || true; fi
  docker rm -f "$name-serve" "$name-ingest" >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT
docker version --format '{{.Server.Version}}' >"$scratch/docker-version"
for mode in snapshot shared; do
  data="$scratch/$mode"
  mkdir -p "$data" "$data/ack"
  docker run --name "$name-serve" -d --network none --read-only \
    --mount "type=bind,src=$binary,dst=/spike,readonly" \
    --mount "type=bind,src=$data,dst=/data,readonly" \
    --mount "type=bind,src=$data/ack,dst=/ack" \
    "$image" /spike serve /data /ack "$mode" >/dev/null
  docker inspect --format '{{range .Mounts}}{{if eq .Destination "/data"}}{{.RW}}{{end}}{{end}}' "$name-serve" | grep -qx false
  ingest=(docker run --rm --network none
    --mount "type=bind,src=$binary,dst=/spike,readonly"
    --mount "type=bind,src=$data,dst=/data"
    "$image" /spike)
  timeout 150 "${ingest[@]}" "$mode" /data >"$scratch/$mode-writer.json"
  if [[ "$mode" == snapshot ]]; then
    before=$(cat "$data/snapshots/CURRENT")
    docker run -d --name "$name-ingest" --network none \
      --mount "type=bind,src=$binary,dst=/spike,readonly" \
      --mount "type=bind,src=$data,dst=/data" "$image" /spike crash /data >/dev/null
    timeout 60 bash -c 'until test -f "$1"; do sleep .02; done' _ "$data/durable"
    docker kill "$name-ingest" >/dev/null
    test "$(docker wait "$name-ingest")" = 137
    test "$(cat "$data/snapshots/CURRENT")" = "$before"
    touch "$data/killed"
    timeout 60 bash -c 'until test -f "$1"; do sleep .02; done' _ "$data/ack/old-current-after-kill"
    touch "$data/recovered"
    timeout 90 "${ingest[@]}" recover /data >"$scratch/recovery.json"
  fi
  status=$(timeout 190 docker wait "$name-serve")
  docker logs "$name-serve" >"$scratch/$mode-serve.json"
  test "$status" = 0
  docker rm "$name-serve" >/dev/null
done
jq -n --arg tantivy 0.27.0 --arg docker "$(cat "$scratch/docker-version")" \
  --arg image "$(docker image inspect "$image" --format '{{.Id}}')" \
  --slurpfile sw "$scratch/snapshot-writer.json" --slurpfile sr "$scratch/snapshot-serve.json" \
  --slurpfile lw "$scratch/shared-writer.json" --slurpfile lr "$scratch/shared-serve.json" \
  --slurpfile recovery "$scratch/recovery.json" \
  '{tantivy:$tantivy,docker:$docker,image_id:$image,read_only_bind:true,
      snapshot:{writer:$sw[0],serve:$sr[0],crash_exit:137,recovery:$recovery[0]},
      shared:{writer:$lw[0],serve:$lr[0]}}'
