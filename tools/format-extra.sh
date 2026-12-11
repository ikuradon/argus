#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
git rev-parse --git-dir >/dev/null

source_files() {
  git ls-files -z -- "$@" \
    ':(exclude,glob)web/**' ':(exclude,glob)data/**' \
    ':(exclude,glob)**/target/**' ':(exclude,glob)**/node_modules/**' \
    ':(exclude,glob)spike/**/results/**'
}

case "${1:-}" in
native)
  for tool in shfmt ruff taplo; do
    if ! command -v "$tool" >/dev/null; then
      printf '%s is required. Run `mise install` and then `mise exec -- just check`.\n' "$tool" >&2
      exit 127
    fi
  done
  mapfile -d '' shell_files < <(source_files '*.sh' tools/prepare-s3-measurements tools/run-s3-local-load)
  mapfile -d '' python_files < <(source_files '*.py' tools/loadtest)
  mapfile -d '' toml_files < <(source_files '*.toml' ':(exclude)rustfmt.toml')

  shfmt -d "${shell_files[@]}"
  ruff format --check --no-cache "${python_files[@]}"
  ruff check --no-cache "${python_files[@]}"
  RUST_LOG=warn taplo format --check --config taplo.toml "${toml_files[@]}"
  RUST_LOG=warn taplo check --no-schema --config taplo.toml "${toml_files[@]}"
  ;;
node)
  oxfmt=./web/node_modules/.bin/oxfmt
  oxlint=./web/node_modules/.bin/oxlint
  if [[ ! -x $oxfmt || ! -x $oxlint ]]; then
    echo 'oxfmt and oxlint are required. Run `just web-install` with Node.js 24.' >&2
    exit 127
  fi
  mapfile -d '' js_files < <(source_files '*.js' '*.mjs' '*.cjs')
  mapfile -d '' yaml_files < <(source_files '*.yaml' '*.yml' ':(exclude,glob)eval/**')

  "$oxfmt" --check --config .oxfmtrc.json --disable-nested-config "${js_files[@]}" "${yaml_files[@]}"
  "$oxlint" --deny-warnings --config .oxlintrc.json "${js_files[@]}"
  ;;
*)
  echo 'usage: bash tools/format-extra.sh native|node' >&2
  exit 2
  ;;
esac
