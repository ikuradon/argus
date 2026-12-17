#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
repo=${STRFRY_SOURCE:-"$HOME/src/strfry"}
revision=$(git -C "$repo" rev-parse 4cd3cf6)
[[ $(git -C "$repo" rev-parse HEAD) == "$revision" ]]
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
git -C "$repo" archive "$revision" | tar -x -C "$scratch"
git -C "$repo" submodule foreach --quiet --recursive 'printf "%s %s\n" "$displaypath" "$sha1"' >"$scratch/submodules.list"
while read -r path sha; do
  mkdir -p "$scratch/$path"
  git -C "$repo/$path" archive "$sha" | tar -x -C "$scratch/$path"
done <"$scratch/submodules.list"
rm "$scratch/submodules.list"
cp Dockerfile "$scratch/Dockerfile"
start=$(date +%s%3N)
docker build --progress=plain --tag argus-spike-strfry:4cd3cf6 "$scratch" >&2
jq -n --arg revision "$revision" --argjson wall "$(($(date +%s%3N) - start))" \
  --arg image "$(docker image inspect argus-spike-strfry:4cd3cf6 --format '{{.Id}}')" \
  '{revision:$revision, image:$image, docker_build_wall_ms:$wall}'
