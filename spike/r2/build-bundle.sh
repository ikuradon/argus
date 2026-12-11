#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
out=${1:-data/r2-bench-bundle.tar.gz}
out_dir=$(cd "$(dirname "$out")" && pwd)
out_name=$(basename "$out")
scratch=$(mktemp -d "$out_dir/.r2-build.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/r2-bench-bundle"

docker run --rm --platform linux/amd64 \
  --mount "type=bind,src=$PWD,dst=/source,readonly" \
  --mount "type=bind,src=$scratch,dst=/out" --workdir /source \
  -e CARGO_TARGET_DIR=/out/target -e CARGO_PROFILE_RELEASE_STRIP=symbols \
  -e 'RUSTFLAGS=-C target-feature=+crt-static' rust:1.100.0-alpine \
  cargo build --release --locked --target x86_64-unknown-linux-musl --manifest-path spike/r2/Cargo.toml

binary="$scratch/target/x86_64-unknown-linux-musl/release/argus-spike-r2"
readelf -hW "$binary" >"$scratch/elf-header"
readelf -lW "$binary" >"$scratch/elf-programs"
readelf -dW "$binary" >"$scratch/elf-dynamic"
grep -Eq 'Machine:.*X86-64' "$scratch/elf-header"
if grep -Eq 'INTERP' "$scratch/elf-programs" || grep -q '(NEEDED)' "$scratch/elf-dynamic"; then
  printf '%s\n' 'Expected a self-contained x86-64 musl binary.' >&2
  exit 1
fi
install -m 755 "$binary" spike/r2/bench-r2.sh "$scratch/r2-bench-bundle/"
install -m 644 spike/r2/README.md "$scratch/r2-bench-bundle/README.md"
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
  -czf "$scratch/$out_name" -C "$scratch" r2-bench-bundle
(cd "$scratch" && sha256sum "$out_name" >"$out_name.sha256")
mv "$scratch/$out_name" "$scratch/$out_name.sha256" "$out_dir/"
