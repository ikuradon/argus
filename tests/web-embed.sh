#!/usr/bin/env bash
# Build-time guarantees of crates/argus-serve/build.rs (docs/history/s5-design.md §10.5, test T26).
# Walks one cargo target through: stub -> required without dist (fail) -> required with dist ->
# modified file / source map / missing compressed file / escaping path / missing reference /
# stray file without manifest (all fail) -> dist removed -> stub again. web/dist is restored at the end.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

dist=web/dist
if [[ ! -f $dist/manifest.tsv ]]; then
  echo "ERROR: run 'just web-build' first (web/dist/manifest.tsv missing)" >&2
  exit 1
fi
backup=$(mktemp -d /var/tmp/argus-web-embed.XXXXXX)
cp -a "$dist/." "$backup/"
restore() {
  find "$dist" -mindepth 1 -delete
  cp -a "$backup/." "$dist/"
  rm -rf "$backup"
}
trap restore EXIT

build() { cargo build --locked -p argus-serve "$@" 2>&1; }
newest_out() { ls -t target/debug/build/argus-serve*/*/out/web_assets.rs target/debug/build/argus-serve-*/out/web_assets.rs 2>/dev/null | head -1; }
is_stub() { grep -q 'STUB: bool = true' "$(newest_out)"; }
fail() {
  echo "FAIL: $*" >&2
  exit 1
}
expect_build_fails() {
  local why=$1 log
  shift
  if log=$("$@" 2>&1); then fail "build must fail: $why"; fi
  grep -q "invalid web/dist\|ARGUS_REQUIRE_WEB" <<<"$log" || fail "unexpected failure for '$why': $log"
  echo "ok   build fails: $why"
}
reset() {
  find "$dist" -mindepth 1 -delete
  cp -a "$backup/." "$dist/"
}
clear_dist() {
  find "$dist" -mindepth 1 ! -name .gitkeep -delete
  touch "$dist/.gitkeep"
}

clear_dist
unset ARGUS_REQUIRE_WEB
build >/dev/null
is_stub || fail "no dist and not required must embed the stub"
echo "ok   no dist, not required: stub embedded"

expect_build_fails "no dist and ARGUS_REQUIRE_WEB=1" env ARGUS_REQUIRE_WEB=1 cargo build --locked -p argus-serve

reset
ARGUS_REQUIRE_WEB=1 build >/dev/null
is_stub && fail "required build with dist must embed the real UI"
echo "ok   dist created, required: real UI embedded (rebuild triggered by the env change and dist)"

printf 'x' >>"$dist/assets/$(ls "$dist/assets" | grep '\.js$' | head -1)"
expect_build_fails "a file changed after the manifest was written (sha256)" cargo build --locked -p argus-serve
reset

touch "$dist/assets/app.js.map"
expect_build_fails "a source map in dist" cargo build --locked -p argus-serve
reset

rm "$dist/index.html.br"
expect_build_fails "a missing pre-compressed file" cargo build --locked -p argus-serve
reset

printf '../../Cargo.toml\ttext/plain; charset=utf-8\t00\t1\n' >>"$dist/manifest.tsv"
expect_build_fails "a manifest path escaping dist" cargo build --locked -p argus-serve
reset

# a fully consistent dist (re-packed, valid digests) in which a page references a missing asset
for page in index.html stats.html; do
  sed -i 's|</head>|<script src="/assets/missing.0000.js"></script></head>|' "$dist/$page"
  node web/scripts/pack.mjs >/dev/null
  expect_build_fails "$page referencing an asset that is not in the manifest" cargo build --locked -p argus-serve
  reset
done

printf 'not brotli data' >"$dist/index.html.br"
expect_build_fails "a corrupted brotli representation (non-empty garbage)" cargo build --locked -p argus-serve
reset

printf 'not gzip data' >"$dist/index.html.gz"
expect_build_fails "a corrupted gzip representation (non-empty garbage)" cargo build --locked -p argus-serve
reset

cp "$dist/favicon.svg.br" "$dist/index.html.br"
expect_build_fails "a compressed representation of another file" cargo build --locked -p argus-serve
reset

for required in stats.html favicon.svg THIRD_PARTY.txt; do
  grep -v "^$required	" "$dist/manifest.tsv" >"$dist/manifest.new" && mv "$dist/manifest.new" "$dist/manifest.tsv"
  expect_build_fails "required file $required missing from the manifest" cargo build --locked -p argus-serve
  reset
done

rm "$dist/manifest.tsv"
expect_build_fails "files in dist without a manifest" cargo build --locked -p argus-serve
reset

clear_dist
unset ARGUS_REQUIRE_WEB
build >/dev/null
is_stub || fail "dist removed again: the stub must be embedded"
echo "ok   dist deleted: stub embedded again"
echo "web-embed: all build-time guarantees hold"
