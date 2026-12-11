#!/usr/bin/env bash
# Example host job (D49, docs/runbook.md "日次の書き出しを R2 に写す"): copy the complete metadata
# export generations to R2 and apply the retention there. Argus never talks to R2; the credentials
# stay in the rclone configuration of the host. Needs rclone, jq and flock.
#
# A generation is ready for upload when its manifest exists (it is written last). The data file is
# uploaded first, read back and compared with the sha256 of the manifest, and only then the manifest
# is uploaded, so a manifest on R2 also means a complete generation.
#
# The retention is applied to the generations R2 holds together with the local ones it lacks: only
# what it keeps is uploaded. A generation is removed from R2 only by that rule, never for being
# absent locally, so an empty or replaced backup volume removes nothing.
#
# Exit status: 0 done; 1 failed (nothing is removed after a failed upload); 75 another run is active.
set -euo pipefail
umask 027
# Whatever failed, and whatever status it had (rclone has its own), the job exits 1.
trap 'status=$?; ((status == 0 || status == 75)) || exit 1' EXIT

source_dir=${ARGUS_BACKUP_DIR:?set ARGUS_BACKUP_DIR to the exports directory}
# Example default: set ARGUS_R2_REMOTE to the site rclone remote and bucket.
remote=${ARGUS_R2_REMOTE:-r2:argus-backup/argus/meta-export}
metrics_dir=${ARGUS_METRICS_DIR:-/run/argus-metrics}
lock=${ARGUS_R2_LOCK:-/run/lock/argus-r2-meta-export.lock}
# The same numbers as Argus keeps locally.
keep_daily=7
keep_weekly=4
# A created_at past this was written while the clock was ahead (Argus uses the same hour).
limit=$(($(date +%s) + 3600))

fail() {
  echo "r2-meta-export: $*" >&2
  exit 1
}
# rclone never gets the input of the loop it is called from (a wrapper such as `docker run -i` would
# read it all).
r2() { rclone "$@" </dev/null; }

exec 9>"$lock"
flock -n 9 || {
  echo 'r2-meta-export: another run is active' >&2
  exit 75
}
grep -qx argus-backup-v1 "$source_dir/.argus-backup-volume" ||
  fail 'the backup volume marker is missing'

# File names on the remote. A prefix that does not exist yet (exit status 3) is empty.
list_remote() {
  local status=0 names
  names=$(r2 lsf --files-only "$remote/") || status=$?
  ((status == 0 || status == 3)) || fail 'cannot list the remote'
  printf '%s\n' "$names"
}
on_remote() { grep -qxF -- "$1" <<<"$present"; }

# --- which generations are kept -------------------------------------------------------------------
# One row per generation: "day created_at batch kind store where name".
rows=()
# row <where> <name> <manifest JSON>
row() {
  local fields day
  fields=$(jq -er '"\(.created_at) \(.batch) \(.generation_kind) \(.store_id)"' <<<"$3") || return
  day=${2#meta-}
  rows+=("$((10#${day%%-*})) $fields $1 $2")
}
pattern='^meta-[0-9]+-[0-9a-f]{12}\.manifest\.json$'
present=$(list_remote)
while IFS= read -r name; do
  [[ $name =~ $pattern ]] || continue
  json=$(r2 cat "$remote/$name") || fail "cannot read $name from the remote"
  # What cannot be parsed is neither counted nor removed.
  row remote "$name" "$json" || echo "warning: unreadable manifest $name on the remote" >&2
done <<<"$present"
shopt -s nullglob
for manifest in "$source_dir"/meta-*.manifest.json; do
  name=${manifest##*/}
  [[ $name =~ $pattern && -f ${manifest%.manifest.json}.jsonl.zst ]] || continue
  ! on_remote "$name" || continue
  row local "$name" "$(<"$manifest")" || fail "unreadable manifest $name"
done

upload=()
drop=()
declare -A seen=()
daily=0
weekly=0
newest=0
# Newest first: by day, then by when it was made.
while read -r day created_at _ kind store where name; do
  [[ -n $name ]] || continue
  keep=0
  # An earlier export of a day that was exported again is not kept.
  if [[ -z ${seen["$day $store"]:-} ]]; then
    seen["$day $store"]=1
    if ((daily < keep_daily)); then
      daily=$((daily + 1))
      keep=1
    elif [[ $kind == weekly ]] && ((weekly < keep_weekly)); then
      weekly=$((weekly + 1))
      keep=1
    fi
  fi
  if ((keep)); then
    if ((created_at > limit)); then
      echo "warning: ${name%.manifest.json} is dated in the future, not counted as the newest" >&2
    elif ((created_at > newest)); then
      newest=$created_at
    fi
    [[ $where == remote ]] || upload+=("$name")
  elif [[ $where == remote ]]; then
    drop+=("$name")
  fi
done < <(((${#rows[@]} == 0)) || printf '%s\n' "${rows[@]}" | sort -k1,1nr -k2,2nr -k3,3nr)

# --- upload -----------------------------------------------------------------------------------------
for name in "${upload[@]}"; do
  data=${name%.manifest.json}.jsonl.zst
  sha256=$(jq -er .sha256 "$source_dir/$name") || fail "unreadable manifest $name"
  sha256sum --check --quiet - <<<"$sha256  $source_dir/$data" ||
    fail "$data does not match its manifest"
  r2 copyto "$source_dir/$data" "$remote/$data"
  uploaded=$(r2 cat "$remote/$data" | sha256sum)
  [[ ${uploaded%% *} == "$sha256" ]] || fail "$data on the remote does not match its manifest"
  r2 copyto "$source_dir/$name" "$remote/$name"
  echo "uploaded $data"
done

# --- remove, only after every upload succeeded -------------------------------------------------------
for name in "${drop[@]}"; do
  # The manifest first: without it the generation is already incomplete.
  r2 deletefile "$remote/$name"
  r2 deletefile "$remote/${name%.manifest.json}.jsonl.zst"
  echo "removed ${name%.manifest.json}"
done
# A data file without a manifest is an interrupted upload (this run holds the lock).
pattern='^meta-[0-9]+-[0-9a-f]{12}\.jsonl\.zst$'
present=$(list_remote)
while IFS= read -r name; do
  [[ $name =~ $pattern ]] || continue
  on_remote "${name%.jsonl.zst}.manifest.json" || r2 deletefile "$remote/$name"
done <<<"$present"

# --- for the alert on a stale off-site copy ------------------------------------------------------
mkdir -p -- "$metrics_dir"
tmp=$(mktemp -- "$metrics_dir/.argus-r2.XXXXXX")
cat >"$tmp" <<METRICS
# HELP argus_r2_meta_export_newest_timestamp_seconds created_at of the newest complete export on R2.
# TYPE argus_r2_meta_export_newest_timestamp_seconds gauge
argus_r2_meta_export_newest_timestamp_seconds $newest
METRICS
chmod 0644 "$tmp"
mv -f -- "$tmp" "$metrics_dir/argus-r2-meta-export.prom"
