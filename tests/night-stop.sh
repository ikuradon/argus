#!/usr/bin/env bash
# deploy/measure/night.sh must stop ingest gracefully and finish the stop before the 05:00 JST cutoff.
# The test runs the real script against stub docker/date/sleep/timeout commands on a fake clock.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo=$PWD
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-night-stop.XXXXXX")
trap 'rm -r -- "$work"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

readonly GRACE=60
cutoff_of() { echo $(($1 / 86400 * 86400 + 20 * 3600)); }
base=$(/usr/bin/date -u --date='2026-12-07 00:00:00' +%s)

mkdir -p "$work/bin" "$work/measure"
cat >"$work/bin/date" <<'STUB'
#!/usr/bin/env bash
if [[ ${1:-} == +%s ]]; then
  cat "$FAKE_CLOCK"
else
  exec /usr/bin/date "$@"
fi
STUB
cat >"$work/bin/sleep" <<'STUB'
#!/usr/bin/env bash
echo $(($(cat "$FAKE_CLOCK") + ${1%%.*})) >"$FAKE_CLOCK"
STUB
cat >"$work/bin/timeout" <<'STUB'
#!/usr/bin/env bash
while [[ $1 == --* ]]; do shift; done
echo "$(cat "$FAKE_CLOCK") timeout $1" >>"$FAKE_LOG"
export FAKE_BUDGET=${1%s}
shift
exec "$@"
STUB
cat >"$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
now=$(cat "$FAKE_CLOCK")
echo "$now docker $*" >>"$FAKE_LOG"
advance() { echo $((now + $1)) >"$FAKE_CLOCK"; }
case " $* " in
  *" stop "*)
    if [[ $* == *argus-bench-window* && -n ${FAKE_JOB_GONE:-} ]]; then
      echo 'Error response from daemon: No such container: argus-bench-window' >&2
      exit 1
    fi
    # A stop returns when the container exits or when its grace period ends, whichever is first.
    grace=0
    prev=
    for argument in "$@"; do
      [[ $prev != -t ]] || grace=$argument
      prev=$argument
    done
    [[ $* != *" ingest"* ]] || advance "$grace"
    ;;
  *" ps "*) echo ingest-container ;;
  *" logs "*) echo '{"fields":{"phase":"relay_connected"}}' ;;
  *" run "*" observer "*) echo '{}' ;;
  *" backfill backfill "*)
    # timeout(1) ends a window that would run past its budget with status 124.
    if ((WINDOW_SECONDS > ${FAKE_BUDGET:-WINDOW_SECONDS})); then
      advance "$FAKE_BUDGET"
      exit 124
    fi
    advance "$WINDOW_SECONDS"
    echo '{"message":"backfill spool published","written":1,"rejected":0}'
    ;;
  *" inspect "*)
    [[ $* != *State.StartedAt* ]] || echo '2026-12-07T17:00:00Z'
    [[ $* != *com.docker.compose.project* || -z ${FAKE_JOB_GONE:-} ]] || echo 'argus-bench/backfill'
    ;;
esac
exit 0
STUB
chmod +x "$work/bin/"*
cp deploy/measure/night.sh "$work/measure/night.sh"

prepare() {
  rm -rf "$work/measure/control" "$work/measure/state" "$work/measure/results"
  mkdir -p "$work/measure/control" "$work/measure/state/spool" "$work/measure/results"
  : >"$work/measure/state/meta.redb"
  stat -c '%d:%i' "$work/measure/state/meta.redb" >"$work/measure/control/bootstrap"
  echo 'argus_ingest_safe_mode 0' >"$work/measure/state/ingest.prom"
  : >"$FAKE_LOG"
}

run_night() {
  # $1 fake start time, remaining arguments: night.sh arguments
  local start=$1
  shift
  echo "$start" >"$FAKE_CLOCK"
  prepare
  set +e
  PATH="$work/bin:$PATH" bash "$work/measure/night.sh" "$@" >"$work/out" 2>&1
  status=$?
  set -e
}

export FAKE_CLOCK=$work/clock FAKE_LOG=$work/log WINDOW_SECONDS=600
cutoff=$(cutoff_of "$base")

# 1. A night that runs out of time: ingest is stopped with a grace period that ends before the cutoff.
start=$((cutoff - 3600))
run_night "$start" $((start - 40 * 3600)) "$start" 3600
[[ $status == 75 ]] || fail "expected exit 75 when the night budget ends, got $status: $(<"$work/out")"
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) ||
  fail 'ingest was never stopped'
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"
stop_started=${stop_line%% *}
((stop_started + GRACE <= cutoff - 5)) ||
  fail "graceful stop would end after the cutoff: starts $((cutoff - stop_started))s before it, needs $GRACE s"
if grep -E ' docker compose .* stop -t 0 .*ingest' "$FAKE_LOG"; then
  fail 'ingest is still stopped with -t 0'
fi
while read -r at _ budget; do
  ((${budget%s} + GRACE <= cutoff - at)) ||
    fail "a step may run until $((cutoff - at - ${budget%s}))s before the cutoff, which leaves less than the $GRACE s grace"
done < <(grep -E ' timeout ' "$FAKE_LOG")
grep -q ' timeout ' "$FAKE_LOG" || fail 'no time budget was applied'
grep -qx 'argus_ingest_safe_mode 0' "$work/measure/state/ingest.prom"

# 2. A start with less than the grace period left is refused and starts nothing.
late=$((cutoff - GRACE - 5))
run_night "$late" $((late - 3600)) "$late" 3600
[[ $status == 2 ]] || fail "a late start must be refused with exit 2, got $status"
if grep -q ' up -d ingest' "$FAKE_LOG"; then
  fail 'a refused start still launched ingest'
fi

# 3. A start with enough time left is accepted and ends with the graceful stop before the cutoff.
early=$((cutoff - 2 * GRACE - 60))
run_night "$early" $((early - 3600)) "$early" 3600
[[ $status == 75 || $status == 0 ]] || fail "unexpected exit $status: $(<"$work/out")"
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1)
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"
((${stop_line%% *} + GRACE <= cutoff - 5)) || fail 'the stop after a short night ends after the cutoff'

# 4. A window container that disappears between the inspect and the stop (it removes itself on exit)
# must not stop the cleanup before ingest has been stopped gracefully.
export FAKE_JOB_GONE=1
run_night "$start" $((start - 40 * 3600)) "$start" 3600
unset FAKE_JOB_GONE
[[ $status == 75 ]] || fail "a vanished window container must keep exit 75, got $status: $(<"$work/out")"
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) ||
  fail 'ingest was not stopped after the window container vanished'
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"

# 5. The other measurement scripts stop ingest gracefully too.
for script in measure.sh capacity.sh; do
  if grep -nE 'stop -t 0 [^|]*ingest' "deploy/measure/$script"; then
    fail "$script stops ingest with -t 0"
  fi
done
echo 'night-stop: ok'
