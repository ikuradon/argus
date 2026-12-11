#!/usr/bin/env bash
# The installable systemd units of the weekly maintenance step (D46): the calendar expression must
# parse, and the units must verify. The units name production paths, so they are verified from a
# copy that points at the repository's script and at a directory that exists.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo=$PWD
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-units.XXXXXX")
trap 'rm -r -- "$work"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

if ! command -v systemd-analyze >/dev/null; then
  echo 'maintenance-units: skipped (systemd-analyze is not installed)'
  exit 0
fi

calendar=$(sed -n 's/^OnCalendar=//p' deploy/maintenance/argus-meta-check.timer)
[[ -n $calendar ]] || fail 'the timer has no OnCalendar line'
analysis=$(systemd-analyze calendar "$calendar" 2>&1) || fail "OnCalendar does not parse: $analysis"
# Monday 02:05 JST is Sunday 17:05 UTC.
grep -q 'Sun .* 17:05:00 UTC' <<<"$analysis" || fail "unexpected calendar: $analysis"

mkdir "$work/units" "$work/dir"
for unit in argus-meta-check.timer argus-meta-check.service argus-meta-check-metrics.service; do
  sed -e "s#/opt/argus/maintenance-bin#$repo/deploy/maintenance#g" \
    -e "s#/opt/argus#$work/dir#g" \
    "deploy/maintenance/$unit" >"$work/units/$unit"
done
systemd-analyze verify --man=no "$work/units/argus-meta-check.timer" \
  "$work/units/argus-meta-check.service" \
  "$work/units/argus-meta-check-metrics.service" 2>&1 | {
  # Unit files outside the unit path may draw a note about docker.service; anything else is a defect.
  grep -v 'docker.service' || true
} >"$work/verify.out"
[[ ! -s $work/verify.out ]] || fail "systemd-analyze verify: $(<"$work/verify.out")"
echo 'maintenance-units: ok'
