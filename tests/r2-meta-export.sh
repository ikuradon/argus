#!/usr/bin/env bash
# deploy/maintenance/r2-meta-export.sh: the example host job that copies the metadata exports to R2
# (D49). The real script runs against a stub rclone whose remote is a local directory.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo=$PWD
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-r2.XXXXXX")
trap 'rm -r -- "$work"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

mkdir -p "$work/bin"
cat >"$work/bin/rclone" <<'STUB'
#!/usr/bin/env bash
# Read all of stdin, as a wrapper around rclone (docker run -i, ssh) would: a call inside a
# `while read` loop must not be handed the loop's input.
cat >/dev/null
prefix=r2:argus-backup/argus/meta-export/
local_path() { [[ $1 == "$prefix"* ]] || { echo "unexpected remote $1" >&2; exit 99; }; echo "$FAKE_R2/${1#"$prefix"}"; }
[[ ${FAKE_FAIL:-} != "$1" ]] || exit 5
case $1 in
  lsf)
    path=$(local_path "$3") || exit
    [[ -d $path ]] || exit 3
    find "$path" -maxdepth 1 -type f -printf '%f\n' | sort
    ;;
  cat) cat -- "$(local_path "$2")" ;;
  copyto)
    path=$(local_path "$3") || exit
    mkdir -p "$FAKE_R2"
    if [[ ${FAKE_CORRUPT:-0} == 1 && $2 == *.jsonl.zst ]]; then
      head -c -1 -- "$2" >"$path"
    else
      cp -- "$2" "$path"
    fi
    ;;
  deletefile) rm -- "$(local_path "$2")" ;;
  *) echo "unexpected rclone $*" >&2; exit 99 ;;
esac
STUB
chmod +x "$work/bin/rclone"

day0=20000 # a day number; weekly ones are given explicitly below
# generation <dir> <day> <kind> [created_at] [store] [digest]
generation() {
  local dir=$1 day=$2 kind=$3 created=${4:-$(($2 * 86400))} store=${5:-store-a} digest=${6:-000000000000}
  local stem
  stem=$(printf 'meta-%010d-%s' "$day" "$digest")
  mkdir -p "$dir"
  echo "rows of $stem" >"$dir/$stem.jsonl.zst"
  local sha256
  sha256=$(sha256sum <"$dir/$stem.jsonl.zst")
  printf '{"sha256":"%s","created_at":%s,"batch":0,"generation_kind":"%s","store_id":"%s"}\n' \
    "${sha256%% *}" "$created" "$kind" "$store" >"$dir/$stem.manifest.json"
}
# The days that have a complete generation in a directory, relative to day0.
days() {
  local name day out=()
  for name in "$1"/meta-*.manifest.json; do
    [[ -f $name && -f ${name%.manifest.json}.jsonl.zst ]] || continue
    day=${name##*/meta-}
    out+=($((10#${day%%-*} - day0)))
  done
  ((${#out[@]} == 0)) || printf '%s\n' "${out[@]}" | sort -n | paste -sd' '
}

setup() {
  rm -rf "$work/exports" "$work/r2" "$work/metrics"
  mkdir -p "$work/exports"
  echo argus-backup-v1 >"$work/exports/.argus-backup-volume"
}
run() {
  PATH="$work/bin:$PATH" FAKE_R2="$work/r2" ARGUS_BACKUP_DIR="$work/exports" \
    ARGUS_METRICS_DIR="$work/metrics" ARGUS_R2_LOCK="$work/lock" \
    bash "$repo/deploy/maintenance/r2-meta-export.sh" </dev/null
}

# Complete generations are copied; what is incomplete or not a generation stays local.
setup
generation "$work/exports" $((day0 + 1)) weekly
generation "$work/exports" $((day0 + 2)) daily
generation "$work/exports" $((day0 + 3)) daily
rm "$work/exports/$(printf 'meta-%010d' $((day0 + 3)))-000000000000.manifest.json"
echo old >"$work/exports/meta-0000019999.jsonl"
run >/dev/null || fail 'first upload'
[[ $(days "$work/r2") == '1 2' ]] || fail "uploaded: $(days "$work/r2")"
[[ $(find "$work/r2" -type f | wc -l) == 4 ]] || fail 'something else was uploaded'
grep -qx "argus_r2_meta_export_newest_timestamp_seconds $(((day0 + 2) * 86400))" \
  "$work/metrics/argus-r2-meta-export.prom" || fail 'newest timestamp metric'

# Retention on the remote: 7 newest, then 4 older weekly ones; a day exported again keeps its newer
# export; an interrupted upload goes; anything else stays.
setup
for ((day = 0; day < 60; day++)); do
  kind=daily
  ((day % 7 != 0)) || kind=weekly
  generation "$work/r2" $((day0 + day)) "$kind"
done
generation "$work/r2" $((day0 + 59)) daily $(((day0 + 59) * 86400 + 60)) store-a 111111111111
echo partial >"$work/r2/meta-0000030000-222222222222.jsonl.zst"
echo note >"$work/r2/README.txt"
generation "$work/exports" $((day0 + 60)) daily
run >/dev/null || fail 'retention run'
[[ $(days "$work/r2") == '28 35 42 49 54 55 56 57 58 59 60' ]] || fail "kept: $(days "$work/r2")"
[[ -f $work/r2/$(printf 'meta-%010d' $((day0 + 59)))-111111111111.manifest.json ]] ||
  fail 'the newer export of a day is the one kept'
[[ ! -e $work/r2/meta-0000030000-222222222222.jsonl.zst ]] || fail 'an interrupted upload stayed'
[[ -f $work/r2/README.txt ]] || fail 'a foreign file was removed'
[[ $(find "$work/r2" -type f | wc -l) == $((11 * 2 + 1)) ]] || fail 'unexpected files on the remote'

# A local generation that the retention would not keep is not uploaded: here an earlier export of a
# day (the one a restore read) and one older than every kept generation.
setup
for ((day = 10; day < 21; day++)); do generation "$work/r2" $((day0 + day)) weekly; done
generation "$work/exports" $((day0 + 20)) weekly $(((day0 + 20) * 86400 - 60)) store-a 333333333333
generation "$work/exports" $((day0 + 1)) weekly
out=$(run) || fail 'run with generations that are not kept'
[[ -z $out ]] || fail "uploaded or removed: $out"

# An empty backup volume removes nothing from the remote.
setup
for ((day = 0; day < 8; day++)); do generation "$work/r2" $((day0 + day)) weekly; done
run >/dev/null || fail 'empty volume run'
[[ $(days "$work/r2") == '0 1 2 3 4 5 6 7' ]] || fail "empty volume: $(days "$work/r2")"

# A copy that does not match its manifest: no manifest on the remote, nothing removed, failure.
setup
for ((day = 0; day < 12; day++)); do generation "$work/r2" $((day0 + day)) daily; done
generation "$work/exports" $((day0 + 12)) daily
status=0
FAKE_CORRUPT=1 run >/dev/null 2>&1 || status=$?
[[ $status == 1 ]] || fail "corrupted upload exited $status"
[[ $(days "$work/r2") == '0 1 2 3 4 5 6 7 8 9 10 11' ]] || fail "after a bad upload: $(days "$work/r2")"
[[ ! -e $work/metrics/argus-r2-meta-export.prom ]] || fail 'a failed run reported itself'
# The next run replaces the partial copy.
run >/dev/null || fail 'run after a bad upload'
[[ $(days "$work/r2") == '6 7 8 9 10 11 12' ]] || fail "retried: $(days "$work/r2")"

# An export made while the clock was ahead is copied but is not the newest: the metric would hide
# that nothing succeeds since.
setup
generation "$work/exports" $((day0 + 1)) weekly
future=$(($(date +%s) + 30 * 86400))
generation "$work/exports" $((future / 86400)) weekly "$future"
out=$(run 2>&1) || fail 'run with a future-dated generation'
grep -q 'dated in the future' <<<"$out" || fail "no warning: $out"
grep -qx "argus_r2_meta_export_newest_timestamp_seconds $(((day0 + 1) * 86400))" \
  "$work/metrics/argus-r2-meta-export.prom" || fail 'a future export counted as the newest'
[[ $(find "$work/r2" -type f | wc -l) == 4 ]] || fail 'the future export was not copied'

# Any failure exits 1, also one that rclone reports with a status of its own.
for command in lsf cat copyto deletefile; do
  setup
  for ((day = 0; day < 12; day++)); do generation "$work/r2" $((day0 + day)) daily; done
  generation "$work/exports" $((day0 + 12)) daily
  status=0
  FAKE_FAIL=$command run >/dev/null 2>&1 || status=$?
  [[ $status == 1 ]] || fail "a failing rclone $command exited $status"
  [[ ! -e $work/metrics/argus-r2-meta-export.prom ]] || fail "reported success after a failing $command"
done

# Without the marker the volume is not the backup volume.
setup
generation "$work/exports" $((day0 + 1)) weekly
rm "$work/exports/.argus-backup-volume"
status=0
run >/dev/null 2>&1 || status=$?
[[ $status == 1 && ! -e $work/r2 ]] || fail 'ran without the volume marker'

echo 'r2-meta-export: ok'
