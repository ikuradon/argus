#!/usr/bin/env bash
# deploy/measure/night.sh must stop ingest gracefully and finish the stop before its cutoff (05:00
# JST or --stop-at), stop itself on relay restarts and CPU pressure, and widen windows over sparse
# history. The test runs the real script against stub docker/date/sleep/timeout commands on a fake
# clock. The script polls a background step with `sleep`, so only the script's `sleep` advances the
# clock while a window runs; the fake window waits for the clock to reach its end. While a window is
# waiting, one `sleep` moves the clock FAKE_TICK seconds (never past the window's end) to keep the
# test fast. The guard tests set it to the guard's 5 s sample interval.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-night-stop.XXXXXX")
trap '[[ -n ${KEEP:-} ]] || rm -r -- "$work"' EXIT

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
  read -r now <"$FAKE_CLOCK"
  echo "$now"
else
  exec /usr/bin/date "$@"
fi
STUB
cat >"$work/bin/sleep" <<'STUB'
#!/usr/bin/env bash
alive() {
  local pid state
  { read -r pid _ state _ <"/proc/$1/stat"; } 2>/dev/null && [[ $state != Z ]]
}
registered() {
  job_pid= job_end=
  { read -r job_pid job_end <"$FAKE_JOB"; } 2>/dev/null || true
}
exec {tick}<> <(:)
# Before the clock moves, a background step of the script has either registered its end time or exited.
read -r -a children <"/proc/$PPID/task/$PPID/children"
for pid in "${children[@]}"; do
  [[ $pid != "$$" ]] || continue
  registered
  while alive "$pid" && [[ $job_pid != "$pid" ]]; do
    read -r -t 0.01 -u "$tick" || true
    registered
  done
done
read -r now <"$FAKE_CLOCK"
step=${1%%.*}
registered
if [[ -n $job_pid ]] && ((job_end > now)) && alive "$job_pid"; then
  step=$((job_end - now < FAKE_TICK ? job_end - now : FAKE_TICK))
fi
now=$((now + step))
echo "$now" >"$FAKE_CLOCK"
# Sourced, not run: one process fewer on every step.
. "$FAKE_BIN/psi" "$now"
if [[ -n ${FAKE_SIGNAL_AT:-} ]] && ((now >= FAKE_SIGNAL_AT)) && [[ ! -e $FAKE_CLOCK.signalled ]]; then
  : >"$FAKE_CLOCK.signalled"
  if [[ -n ${FAKE_SIGNAL_GROUP:-} ]]; then
    kill -"$FAKE_SIGNAL" -- "-$PPID"
  else
    kill -"$FAKE_SIGNAL" "$PPID"
  fi
fi
# A step whose end has come exits before the script looks at it again.
if [[ -n $job_pid ]] && ((now >= job_end)); then
  while alive "$job_pid"; do read -r -t 0.01 -u "$tick" || true; done
fi
STUB
# Writes the CPU pressure of fake time $1: high from FAKE_PSI_FROM until FAKE_PSI_UNTIL.
cat >"$work/bin/psi" <<'STUB'
#!/usr/bin/env bash
value=${FAKE_PSI_LOW:-1.25}
(($1 < ${FAKE_PSI_FROM:-0} || $1 >= ${FAKE_PSI_UNTIL:-0})) || value=${FAKE_PSI_HIGH:-75.50}
printf 'some avg10=%s avg60=0.00 avg300=0.00 total=0\n' "$value" >"$FAKE_PSI_FILE"
STUB
cat >"$work/bin/timeout" <<'STUB'
#!/usr/bin/env bash
kill_after=
while [[ $1 == --* ]]; do
  [[ $1 != --kill-after=* ]] || kill_after=${1#*=}
  shift
done
read -r now <"$FAKE_CLOCK"
# The bound of an inspect is not a step budget, so it is logged under another word.
word=timeout
[[ "$*" != *' container inspect '* ]] || word=bound
echo "$now $word $1" >>"$FAKE_LOG"
[[ -z $kill_after ]] || echo "$now kill-after ${!#}" >>"$FAKE_LOG"
export FAKE_BUDGET=${1%s}
shift
# Like timeout(1), the command leads its own process group.
exec setsid "$@"
STUB
cat >"$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
read -r now <"$FAKE_CLOCK"
echo "$now docker $*" >>"$FAKE_LOG"
advance() {
  echo $((now + $1)) >"$FAKE_CLOCK"
  "$FAKE_BIN/psi" $((now + $1))
}
# The background step registers when it ends and waits for the script's clock to get there.
finish_at() {
  # A script that runs the step in the foreground (SIGINT not ignored) polls nothing, so the step
  # moves the clock itself. This keeps the test usable on an older night.sh.
  local key mask
  while read -r key mask; do [[ $key != SigIgn: ]] || break; done <"/proc/$$/status"
  if ((!(16#$mask & 2))); then
    echo "$1" >"$FAKE_CLOCK"
    now=$1
    return
  fi
  echo "$$ $1" >"$FAKE_JOB.next" && mv "$FAKE_JOB.next" "$FAKE_JOB"
  local clock=0 tick
  exec {tick}<> <(:)
  while ((clock < $1)); do
    read -r -t 0.01 -u "$tick" || true
    # The clock file is empty for a moment while it is rewritten.
    { read -r clock <"$FAKE_CLOCK"; } 2>/dev/null || clock=0
  done
  now=$clock
}
job_alive() {
  local pid state
  [[ -s $FAKE_JOB ]] && read -r pid _ <"$FAKE_JOB" &&
    { read -r _ _ state _ <"/proc/$pid/stat"; } 2>/dev/null && [[ $state != Z ]]
}
case " $* " in
  *" up -d ingest "*)
    # FAKE_UP_HANGS: the compose client hangs, ignores TERM and has a child of its own.
    if [[ -n ${FAKE_UP_HANGS:-} ]]; then
      trap '' TERM
      "$FAKE_BIN/orphan" &
      finish_at $((now + 100000))
    fi
    ;;
  *" stop "*)
    # FAKE_SIGNAL_ON_STOP: a signal reaches the script while it stops ingest in its cleanup.
    [[ $* != *" ingest"* || -z ${FAKE_SIGNAL_ON_STOP:-} ]] || kill -"$FAKE_SIGNAL_ON_STOP" "$PPID"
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
    # Stopping the window container ends the compose client that runs it.
    if [[ $* == *argus-bench-window* && -z ${FAKE_NO_CONTAINER:-} ]] && job_alive; then
      read -r pid _ <"$FAKE_JOB"
      kill -KILL "$pid"
    fi
    ;;
  *" ps "*) echo ingest-container ;;
  *" logs "*) [[ -n ${FAKE_NOT_READY:-} ]] || echo '{"fields":{"phase":"relay_connected"}}' ;;
  *" run "*" observer "*) echo '{}' ;;
  *" backfill backfill "*)
    # FAKE_FAILURES: how many backfill runs fail (exit 1, as on "relay disconnected") before one works.
    # FAKE_PATTERN instead gives each run in turn: f fails, any other character works.
    failed=$(cat "$FAKE_FAILED" 2>/dev/null || echo 0)
    runs=$(cat "$FAKE_RUNS" 2>/dev/null || echo 0)
    echo $((runs + 1)) >"$FAKE_RUNS"
    if [[ -n ${FAKE_PATTERN:-} ]]; then
      fails=$([[ ${FAKE_PATTERN:runs:1} == f ]] && echo 1 || echo 0)
    else
      fails=$((failed < ${FAKE_FAILURES:-0}))
    fi
    if ((fails)); then
      echo $((failed + 1)) >"$FAKE_FAILED"
      finish_at $((now + 3))
      echo '{"timestamp":"2026-12-08T18:37:14Z","level":"ERROR","fields":{"message":"Argus operation failed","error":"relay disconnected"}}'
      exit 1
    fi
    # timeout(1) ends a window that would run past its budget with status 124.
    if ((WINDOW_SECONDS > ${FAKE_BUDGET:-WINDOW_SECONDS})); then
      finish_at $((now + FAKE_BUDGET))
      exit 124
    fi
    finish_at $((now + WINDOW_SECONDS))
    # FAKE_WRITTEN gives the event count of each successful run in turn, then 1.
    read -r -a written <<<"${FAKE_WRITTEN:-}"
    echo "{\"message\":\"backfill spool published\",\"written\":${written[runs - failed]:-1},\"rejected\":0}"
    ;;
  *" container inspect "*RestartCount*)
    [[ ${FAKE_BUDGET:-} == 10 ]] || exit 1
    [[ -z ${FAKE_STRFRY_MISSING:-} && ${!#} == "${FAKE_STRFRY_NAME:-relay-strfry-1}" ]] || exit 1
    state='id-1 2026-12-01T00:00:00Z 0 true'
    if ((now >= ${FAKE_STRFRY_AT:-now + 1})); then
      if [[ -n $FAKE_STRFRY_AFTER ]]; then
        state=$FAKE_STRFRY_AFTER
      else
        # FAKE_INSPECT_FAILS: how many inspects fail; unset means all of them.
        fails=$(cat "$FAKE_INSPECTS" 2>/dev/null || echo 0)
        if ((fails < ${FAKE_INSPECT_FAILS:-fails + 1})); then
          echo $((fails + 1)) >"$FAKE_INSPECTS"
          exit 1
        fi
      fi
    fi
    echo "$state"
    ;;
  *" inspect "*)
    [[ $* != *State.StartedAt* ]] || echo '2026-12-07T17:00:00Z'
    if [[ $* == *com.docker.compose.project* && -z ${FAKE_NO_CONTAINER:-} ]]; then
      if [[ -n ${FAKE_JOB_GONE:-} ]] || job_alive; then
        echo 'argus-bench/backfill'
      fi
    fi
    ;;
esac
exit 0
STUB
cat >"$work/bin/orphan" <<'STUB'
#!/usr/bin/env bash
exec {tick}<> <(:)
while :; do read -r -t 1 -u "$tick" || true; done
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
  rm -f "$FAKE_FAILED" "$FAKE_RUNS" "$FAKE_JOB" "$FAKE_CLOCK.signalled" "$FAKE_INSPECTS"
}

run_night() {
  # $1 fake start time, remaining arguments: night.sh arguments
  local start=$1
  shift
  echo "$start" >"$FAKE_CLOCK"
  prepare
  # A test may change the prepared directory before the run.
  ${SETUP:-:}
  "$work/bin/psi" "$start"
  set +e
  # A test run started in the background ignores SIGINT; the script under test must not inherit that.
  # setsid gives the script its own process group, as a systemd unit or a terminal does.
  PATH="$work/bin:$PATH" setsid -w env --default-signal=INT bash "$work/measure/night.sh" "$@" >"$work/out" 2>&1
  status=$?
  set -e
  # Nothing the script started may outlive it.
  if pgrep -af "$work/(bin|measure)/"; then
    pkill -KILL -f "$work/(bin|measure)/" || true
    fail "a process was left behind by night.sh $*"
  fi
}

export FAKE_CLOCK=$work/clock FAKE_LOG=$work/log FAKE_FAILED=$work/failed FAKE_RUNS=$work/runs WINDOW_SECONDS=600 FAKE_TICK=60
export FAKE_INSPECTS=$work/inspects FAKE_BIN=$work/bin FAKE_JOB=$work/job FAKE_PSI_FILE=$work/psi ARGUS_GUARD_PSI_FILE=$work/psi
unset ARGUS_STRFRY_CONTAINER
cutoff=$(cutoff_of "$base")

# 1. A night that runs out of time: ingest is stopped with a grace period that ends before the cutoff.
start=$((cutoff - 3600))
run_night "$start" $((start - 40 * 3600)) "$start" 3600
[[ $status == 75 ]] || fail "expected exit 75 when the night budget ends, got $status: $(<"$work/out")"
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) ||
  fail 'ingest was never stopped'
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"
stop_started=${stop_line%% *}
((stop_started + GRACE <= cutoff - 10)) ||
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

# 6. A window that fails twice (a relay stall) is tried again 60 s later and the night completes.
export FAKE_FAILURES=2
run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 ]] || fail "two failed attempts then a success must complete the night, got $status: $(<"$work/out")"
[[ $(wc -l <"$work/measure/results/windows.tsv") == 2 ]] || fail 'both windows must be in the ledger'
[[ $(wc -l <"$work/measure/control/window-retries.log") == 2 ]] || fail 'each failed attempt must be recorded'
cut -f4,5,6 "$work/measure/control/window-retries.log" | tr '\t\n' ' ;' | grep -qx '1 1 relay disconnected;2 1 relay disconnected;' ||
  fail "unexpected retry record: $(<"$work/measure/control/window-retries.log")"
first=$((start - 3599))
failed_logs=("$work"/measure/control/window-failed-*-"$first"-1.log "$work"/measure/control/window-failed-*-"$first"-2.log)
[[ ${#failed_logs[@]} == 2 && -f ${failed_logs[0]} && -f ${failed_logs[1]} ]] ||
  fail "the failed attempt logs must be kept, one per attempt: ${failed_logs[*]}"
grep -q 'relay disconnected' "${failed_logs[0]}" || fail 'a kept log must be the failed attempt log'
# Each retry waits 60 s after the failed attempt: the attempts start 63 s apart (3 s failure + 60 s).
mapfile -t runs_at < <(grep ' backfill backfill ' "$FAKE_LOG" | cut -d' ' -f1)
((runs_at[1] - runs_at[0] >= 60 && runs_at[2] - runs_at[1] >= 60)) ||
  fail "retries must wait 60 s: attempts at ${runs_at[*]:0:3}"
[[ $(grep -c ' backfill backfill ' "$FAKE_LOG") == 4 ]] || fail 'expected 4 backfill runs (2 failed, 2 windows)'
grep -q 'retrying in 60s' "$work/out" || fail 'the retry is not reported'
# The ledger keeps the window that failed first, with the same bounds as a first-try success.
head -n 1 "$work/measure/results/windows.tsv" | cut -f1,2 | grep -qx "$((start - 3599))	$start" ||
  fail "the retried window is not in the ledger: $(head -n 1 "$work/measure/results/windows.tsv")"

# 7. A window that keeps failing ends the night after 3 attempts with its exit status, and ingest
# is still stopped gracefully.
export FAKE_FAILURES=99
run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 1 ]] || fail "a window failing 3 times must end the night with exit 1, got $status: $(<"$work/out")"
[[ $(grep -c ' backfill backfill ' "$FAKE_LOG") == 3 ]] || fail 'expected exactly 3 attempts'
[[ $(wc -l <"$work/measure/control/window-retries.log") == 3 ]] || fail 'expected 3 recorded attempts'
[[ ! -s $work/measure/results/windows.tsv ]] || fail 'a failed window must not enter the ledger'
grep -q 'failed after 3 attempt' "$work/out" || fail 'the final failure is not reported'
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) || fail 'ingest was not stopped'
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"

# 8. Without time for a 60 s wait, a failed window is not retried; the stop still ends before the cutoff.
export FAKE_FAILURES=1
# 62 s left at the start (cutoff - 10 - grace), 59 s after the 3 s failure: too little for the 60 s wait.
near=$((cutoff - GRACE - 10 - 62))
run_night "$near" $((near - 3600)) "$near" 3600
[[ $status == 1 ]] || fail "a failure without time to retry must end with exit 1, got $status: $(<"$work/out")"
[[ $(grep -c ' backfill backfill ' "$FAKE_LOG") == 1 ]] || fail 'no retry is allowed without time left'
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1)
((${stop_line%% *} + GRACE <= cutoff - 5)) || fail 'the stop after a failed window ends after the cutoff'
unset FAKE_FAILURES

# 9. The attempt count starts again for each window: two failures in each of two windows still
# complete the night, and a later window's failed log does not overwrite an earlier one's.
export FAKE_PATTERN=ff.ff.
run_night "$start" $((start - 7199)) "$start" 3600
unset FAKE_PATTERN
[[ $status == 0 ]] || fail "two failures in each window must complete the night, got $status: $(<"$work/out")"
[[ $(grep -c ' backfill backfill ' "$FAKE_LOG") == 6 ]] || fail 'expected 6 backfill runs (3 per window)'
[[ $(wc -l <"$work/measure/results/windows.tsv") == 2 ]] || fail 'both windows must be in the ledger'
[[ $(find "$work/measure/control" -name 'window-failed-*.log' | wc -l) == 4 ]] ||
  fail 'each of the 4 failed attempts must keep its own log'

# 10. --stop-at runs in the day (12:00 JST here); its budget ends at EPOCH, and ingest has stopped
# before it.
noon=$((base + 3 * 3600))
stop_at=$((noon + 3600))
run_night "$noon" --stop-at "$stop_at" $((noon - 400 * 3600)) "$noon" 3600
[[ $status == 75 ]] || fail "expected exit 75 at --stop-at, got $status: $(<"$work/out")"
stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) || fail 'ingest was never stopped'
[[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "ingest stop does not use -t $GRACE: $stop_line"
((${stop_line%% *} + GRACE <= stop_at - 10)) || fail "the graceful stop would end after --stop-at: $stop_line"
while read -r at _ budget; do
  ((${budget%s} + GRACE <= stop_at - at)) || fail "a step may run past --stop-at minus the $GRACE s grace: $at $budget"
done < <(grep -E ' timeout ' "$FAKE_LOG")
grep -q ' backfill backfill ' "$FAKE_LOG" || fail 'no window ran in the day'
run_night "$noon" --stop-at $((noon + 86400)) $((noon - 7199)) "$noon" 3600
[[ $status == 0 ]] || fail "a --stop-at run 24 h ahead must complete its plan, got $status: $(<"$work/out")"
run_night "$noon" --stop-at $((noon + GRACE + 11)) $((noon - 7199)) "$noon" 3600
[[ $status == 75 || $status == 0 ]] || fail "the closest accepted --stop-at failed: $status: $(<"$work/out")"

# 11. A --stop-at that is past, too close, more than 24 h ahead or not an epoch is refused.
for bad in $((noon - 1)) "$noon" $((noon + GRACE + 10)) $((noon + 86401)) 05:00 1e10 +5 0123 '' 'now'; do
  run_night "$noon" --stop-at "$bad" $((noon - 7199)) "$noon" 3600
  [[ $status == 2 ]] || fail "--stop-at '$bad' must be refused with exit 2, got $status: $(<"$work/out")"
  grep -q -- '--stop-at' "$work/out" || fail "--stop-at '$bad' is refused without a clear message: $(<"$work/out")"
  [[ ! -s $FAKE_LOG && ! -e $work/measure/control/plan ]] || fail "a refused --stop-at '$bad' still did something"
done
run_night "$noon" --stop-at
[[ $status == 2 ]] || fail "--stop-at without a value must be refused, got $status"
# The night form is still refused in the day.
run_night "$noon" $((noon - 7199)) "$noon" 3600
[[ $status == 2 ]] || fail "the night form must be refused in the day, got $status"

# 12. Load guard. A guard stop ends the run with 76: the window job is stopped, ingest is stopped
# with its grace period, the window is not in the ledger and control/guard-stops.log says why.
export FAKE_TICK=5
night=$((start - 40 * 3600))
assert_guard_stop() { # reason, observed (grep pattern), latest fake time of the job stop
  [[ $status == 76 ]] || fail "guard stop ($1): expected exit 76, got $status: $(<"$work/out")"
  grep -q "Load guard stopped the run: $1 " "$work/out" || fail "guard stop ($1) is not reported: $(<"$work/out")"
  [[ $(wc -l <"$work/measure/control/guard-stops.log") == 1 ]] || fail "guard stop ($1): one log line expected"
  grep -qE "^[0-9-]+T[0-9:]+Z	$1	$2\$" "$work/measure/control/guard-stops.log" ||
    fail "guard stop ($1): unexpected record: $(<"$work/measure/control/guard-stops.log")"
  stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1) || fail 'ingest was not stopped'
  [[ $stop_line =~ ' -t '$GRACE' ' ]] || fail "guard stop ($1): ingest stop does not use -t $GRACE: $stop_line"
  ((${stop_line%% *} <= $3)) || fail "guard stop ($1) is late: ${stop_line%% *} is $((${stop_line%% *} - $3))s after $3"
  [[ ! -s $work/measure/results/windows.tsv ]] || fail "guard stop ($1): the ledger advanced"
  grep -qE " observer night [0-9]+ 0 76 " "$FAKE_LOG" || fail "guard stop ($1): no night record with status 76"
}
assert_job_stopped() {
  grep -qE ' docker stop -t 0 argus-bench-window' "$FAKE_LOG" || fail 'the window job was not stopped'
}
export WINDOW_SECONDS=1800 FAKE_STRFRY_AT=$((start + 100))
for case in 'identity-changed=id-1 2026-12-07T18:00:00Z 0 true' 'identity-changed=id-2 2026-12-01T00:00:00Z 0 true' \
  'identity-changed=id-1 2026-12-01T00:00:00Z 1 true' 'not-running=id-1 2026-12-01T00:00:00Z 0 false'; do
  export FAKE_STRFRY_AFTER=${case#*=}
  run_night "$start" "$night" "$start" 3600
  assert_guard_stop strfry_restart "${case%%=*}" $((FAKE_STRFRY_AT + 10))
  assert_job_stopped
done
# A failed inspect is repeated once: two failures trip, a single one does not.
export FAKE_STRFRY_AFTER='' FAKE_INSPECT_FAILS=2
run_night "$start" "$night" "$start" 3600
assert_guard_stop strfry_restart inspect-failed $((FAKE_STRFRY_AT + 10))
assert_job_stopped
export FAKE_INSPECT_FAILS=1
WINDOW_SECONDS=600 run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 && ! -e $work/measure/control/guard-stops.log && $(<"$FAKE_INSPECTS") == 1 ]] ||
  fail "one failed inspect must not stop the run, got $status: $(<"$work/out")"
unset FAKE_INSPECT_FAILS
# The window container may not exist yet: the compose client is ended all the same.
export FAKE_STRFRY_AFTER='' FAKE_NO_CONTAINER=1
run_night "$start" "$night" "$start" 3600
assert_guard_stop strfry_restart inspect-failed $((FAKE_STRFRY_AT + 20))
unset FAKE_NO_CONTAINER
# A guard stop while `up -d ingest` hangs ends the client and its child, then stops ingest.
FAKE_UP_HANGS=1 run_night "$start" "$night" "$start" 3600
assert_guard_stop strfry_restart inspect-failed $((FAKE_STRFRY_AT + 30))
grep -q ' kill-after ingest$' "$FAKE_LOG" || fail 'the up step has no --kill-after'
# A second signal during the cleanup changes neither the exit status nor the night record.
for signal in INT TERM; do
  FAKE_SIGNAL_ON_STOP=$signal run_night "$start" "$night" "$start" 3600
  assert_guard_stop strfry_restart inspect-failed $((FAKE_STRFRY_AT + 10))
done
# A restart that fails the window ends the run as a guard stop, not as a window failure.
export FAKE_FAILURES=99 FAKE_STRFRY_AT=$((start + 2))
run_night "$start" "$night" "$start" 3600
assert_guard_stop strfry_restart inspect-failed $((start + 10))
# A restart during the wait before a retry.
export FAKE_STRFRY_AT=$((start + 30))
run_night "$start" "$night" "$start" 3600
assert_guard_stop strfry_restart inspect-failed $((FAKE_STRFRY_AT + 10))
[[ $(grep -c ' backfill backfill ' "$FAKE_LOG") == 1 ]] || fail 'no retry after a guard stop'
unset FAKE_FAILURES FAKE_STRFRY_AT FAKE_STRFRY_AFTER

# 13. CPU pressure above 40 trips only when it lasts 60 s.
export WINDOW_SECONDS=300
export FAKE_PSI_FROM=$((start + 100)) FAKE_PSI_UNTIL=$((start + 150))
run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 && ! -e $work/measure/control/guard-stops.log ]] ||
  fail "50 s of CPU pressure must not stop the run, got $status: $(<"$work/out")"
# Two high periods of 50 s with a dip between them do not add up.
cat >"$work/bin/psi-dip" <<'STUB'
#!/usr/bin/env bash
value=1.00
(($1 < DIP_FROM || $1 >= DIP_FROM + 110 || ($1 >= DIP_FROM + 50 && $1 < DIP_FROM + 60))) || value=90.00
echo "some avg10=$value avg60=0.00 avg300=0.00 total=0" >"$FAKE_PSI_FILE"
STUB
chmod +x "$work/bin/psi-dip"
mv "$work/bin/psi" "$work/bin/psi-steps"
mv "$work/bin/psi-dip" "$work/bin/psi"
export DIP_FROM=$((start + 100))
run_night "$start" $((start - 7199)) "$start" 3600
mv "$work/bin/psi-steps" "$work/bin/psi"
[[ $status == 0 ]] || fail "CPU pressure with a dip must not stop the run, got $status: $(<"$work/out")"
export FAKE_PSI_UNTIL=$((start + 400)) FAKE_PSI_HIGH=40.00
run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 ]] || fail "CPU pressure of exactly 40 must not stop the run, got $status: $(<"$work/out")"
export FAKE_PSI_HIGH=40.01
run_night "$start" "$night" "$start" 3600
assert_guard_stop cpu_psi 'some_avg10=40\.01 above 40 for 6[0-9]s' $((FAKE_PSI_FROM + 75))
((${stop_line%% *} >= FAKE_PSI_FROM + 60)) || fail 'CPU pressure tripped before 60 s'
assert_job_stopped
# The guard also acts while ingest starts (bootstrap wait), while the spool drains, and in --stop-at.
export FAKE_PSI_HIGH=75.50 FAKE_PSI_FROM=$start FAKE_PSI_UNTIL=$((start + 4000))
export FAKE_NOT_READY=1
unready() { rm "$work/measure/control/bootstrap"; }
SETUP=unready run_night "$start" "$night" "$start" 3600
assert_guard_stop cpu_psi 'some_avg10=75\.50 above 40 for 6[0-9]s' $((start + 75))
unset FAKE_NOT_READY
spooled() { : >"$work/measure/state/spool/left.jsonl"; }
SETUP=spooled run_night "$start" "$night" "$start" 3600
assert_guard_stop cpu_psi 'some_avg10=75\.50 above 40 for 6[0-9]s' $((start + 75))
export FAKE_PSI_FROM=$noon FAKE_PSI_UNTIL=$((noon + 4000))
run_night "$noon" --stop-at $((noon + 3600)) $((noon - 400 * 3600)) "$noon" 3600
assert_guard_stop cpu_psi 'some_avg10=75\.50 above 40 for 6[0-9]s' $((noon + 75))
unset FAKE_PSI_FROM FAKE_PSI_UNTIL FAKE_PSI_HIGH

# 14. Without a running relay container or a readable pressure file, nothing is touched.
assert_refused_start() { # message (grep pattern)
  [[ $status == 2 ]] || fail "expected a refusal to start, got $status: $(<"$work/out")"
  grep -q "Cannot start: $1" "$work/out" || fail "unclear refusal: $(<"$work/out")"
  if grep -qE ' (up|stop) ' "$FAKE_LOG"; then fail 'a refused start touched a service'; fi
  [[ ! -e $work/measure/control/plan ]] || fail 'a refused start saved the plan'
}
FAKE_STRFRY_MISSING=1 run_night "$start" "$night" "$start" 3600
assert_refused_start 'the relay container relay-strfry-1 is missing or not running'
FAKE_STRFRY_AT=$start FAKE_STRFRY_AFTER='id-1 2026-12-01T00:00:00Z 0 false' run_night "$start" "$night" "$start" 3600
assert_refused_start 'the relay container relay-strfry-1 is missing or not running'
ARGUS_GUARD_PSI_FILE=$work/absent run_night "$start" "$night" "$start" 3600
assert_refused_start "the CPU pressure file $work/absent cannot be read"
# A pressure file that is not the kernel's: no decimal point, or `some` not on the first line.
echo 'some avg10=5 avg60=0.00 avg300=0.00 total=0' >"$work/integer"
printf '%s avg10=0.00 avg60=0.00 avg300=0.00 total=0\n' full some >"$work/swapped"
for psi in integer swapped; do
  ARGUS_GUARD_PSI_FILE=$work/$psi run_night "$start" "$night" "$start" 3600
  assert_refused_start "the CPU pressure file $work/$psi cannot be read"
done
# The file turning unreadable during a run stops it.
FAKE_PSI_HIGH=5 FAKE_PSI_FROM=$((start + 20)) FAKE_PSI_UNTIL=$((start + 4000)) WINDOW_SECONDS=1800 \
  run_night "$start" "$night" "$start" 3600
assert_guard_stop cpu_psi unreadable $((start + 30))
# The container name comes from ARGUS_STRFRY_CONTAINER.
FAKE_STRFRY_NAME=other-relay ARGUS_STRFRY_CONTAINER=other-relay run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 ]] || fail "ARGUS_STRFRY_CONTAINER is not used, got $status: $(<"$work/out")"

# 15. An earlier run's guard record does not stop a new run.
stale() { printf '2026-12-01T00:00:00Z\tcpu_psi\told\n' >"$work/measure/control/guard-stops.log"; }
SETUP=stale run_night "$start" $((start - 7199)) "$start" 3600
[[ $status == 0 ]] || fail "a stale guard record stopped a new run: $status: $(<"$work/out")"
[[ $(wc -l <"$work/measure/control/guard-stops.log") == 1 ]] || fail 'the old record must be kept as it was'

# 16. INT or TERM during a window stops the window job and ingest, and leaves nothing behind.
export WINDOW_SECONDS=1800
for signal in INT TERM; do
  FAKE_SIGNAL=$signal FAKE_SIGNAL_AT=$((start + 20)) run_night "$start" "$night" "$start" 3600
  [[ $status == 130 ]] || fail "$signal: expected exit 130, got $status: $(<"$work/out")"
  assert_job_stopped
  stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1)
  [[ $stop_line =~ ' -t '$GRACE' ' && ${stop_line%% *} -le $((start + 30)) ]] || fail "$signal: late or hard ingest stop: $stop_line"
  [[ ! -s $work/measure/results/windows.tsv ]] || fail "$signal: the ledger advanced"
done
# The same when the signal goes to the script's whole process group (Ctrl-C, systemctl stop).
for signal in INT TERM; do
  FAKE_SIGNAL_GROUP=1 FAKE_SIGNAL=$signal FAKE_SIGNAL_AT=$((start + 20)) run_night "$start" "$night" "$start" 3600
  [[ $status == 130 ]] || fail "$signal to the group: expected exit 130, got $status: $(<"$work/out")"
  assert_job_stopped
  stop_line=$(grep -E ' docker compose .* stop .*ingest' "$FAKE_LOG" | tail -n 1)
  [[ $stop_line =~ ' -t '$GRACE' ' && ${stop_line%% *} -le $((start + 30)) ]] ||
    fail "$signal to the group: late or hard ingest stop: $stop_line"
  grep -qE " observer night [0-9]+ 0 130 " "$FAKE_LOG" || fail "$signal to the group: no night record"
  [[ ! -s $work/measure/results/windows.tsv && ! -e $work/measure/control/guard-stops.log ]] ||
    fail "$signal to the group: the ledger advanced or the guard tripped"
done
export WINDOW_SECONDS=600

# 17. Sparse history: after a window with fewer than 2000 events the next one is twice as wide, down to
# SINCE with no gap or overlap; 2000 events or a failed attempt return to the base width.
export WINDOW_SECONDS=10 FAKE_TICK=60
# Checks that the ledger runs contiguously from $1 downwards and ends at $2; prints widths in units of $3.
ledger_widths() {
  local next=$1 lower upper rest widths=()
  while read -r lower upper rest; do
    ((upper == next && lower <= upper)) || fail "ledger is not contiguous at $lower..$upper (expected until $next)"
    widths+=($(((upper - lower + 1) / $3)))
    next=$((lower - 1))
  done <"$work/measure/results/windows.tsv"
  ((next == $2 - 1)) || fail "ledger ends at $((next + 1)), expected $2"
  echo "${widths[*]}"
}
# The night form widens too: 7 hours at a base of 1 h are 3 windows.
run_night "$start" $((start - 7 * 3600 + 1)) "$start" 3600
widths_text=$(ledger_widths "$start" $((start - 7 * 3600 + 1)) 3600)
[[ $status == 0 && $widths_text == '1 2 4' ]] || fail "unexpected night-form widths: $status: $widths_text"
# Every window is sparse (1 event): 1, 2, 4 ... 16384 days, the last one clipped at SINCE=0.
run_night "$noon" --stop-at $((noon + 3600)) 0 "$noon"
[[ $status == 0 ]] || fail "a sparse walk to 0 must complete, got $status: $(<"$work/out")"
widths_text=$(ledger_widths "$noon" 0 1)
read -r -a widths <<<"$widths_text"
[[ ${#widths[@]} == 15 ]] || fail "expected 15 windows down to 0, got ${#widths[@]}"
for i in "${!widths[@]}"; do
  ((i == 14 || widths[i] == 86400 << i)) || fail "window $i is ${widths[i]} s wide"
done
((widths[14] <= 86400 << 14)) || fail 'the last window is wider than the step before it allows'
# The width stops at 16384 times the base.
FAKE_WRITTEN='' run_night "$noon" --stop-at $((noon + 3600)) $((noon - 500000)) "$noon" 10
[[ $status == 0 ]] || fail "expected the capped walk to complete, got $status: $(<"$work/out")"
widths_text=$(ledger_widths "$noon" $((noon - 500000)) 10)
[[ $widths_text == '1 2 4 8 16 32 64 128 256 512 1024 2048 4096 8192 16384 16384 '* ]] ||
  fail "the width is not capped at 16384 times the base: $widths_text"
# 2000 events return to the base width, 1999 do not.
FAKE_WRITTEN='1 1 1 2000 1 1999 1' run_night "$noon" --stop-at $((noon + 3600)) $((noon - 2399)) "$noon" 60
widths_text=$(ledger_widths "$noon" $((noon - 2399)) 60)
[[ $status == 0 && $widths_text == '1 2 4 8 1 2 4 8'* ]] || fail "unexpected widths after a dense window: $status: $widths_text"
# A failed window (the 4th, 8 minutes wide) is tried again at the base width, then widening restarts.
FAKE_PATTERN='...f' run_night "$noon" --stop-at $((noon + 3600)) $((noon - 1199)) "$noon" 60
widths_text=$(ledger_widths "$noon" $((noon - 1199)) 60)
[[ $status == 0 && $widths_text == '1 2 4 1 2 4 6' ]] || fail "unexpected widths after a failure: $status: $widths_text"
[[ $(cut -f2,3 "$work/measure/control/window-retries.log") == "$((noon - 899))	$((noon - 420))" ]] ||
  fail "unexpected retry record: $(<"$work/measure/control/window-retries.log")"
# A stopped run is resumed from the last row, at the base width.
export WINDOW_SECONDS=600
since=$((noon - 400 * 3600))
run_night "$noon" --stop-at $((noon + 1800)) "$since" "$noon" 3600
[[ $status == 75 ]] || fail "expected the first run to run out of time, got $status: $(<"$work/out")"
rows=$(wc -l <"$work/measure/results/windows.tsv")
last_since=$(tail -n 1 "$work/measure/results/windows.tsv" | cut -f1)
keep() {
  cp "$work/kept.tsv" "$work/measure/results/windows.tsv"
  echo "$since $noon" >"$work/measure/control/plan"
}
cp "$work/measure/results/windows.tsv" "$work/kept.tsv"
SETUP=keep run_night $((noon + 7200)) --stop-at $((noon + 14400)) "$since" "$noon" 3600
[[ $status == 0 ]] || fail "the resumed run must complete, got $status: $(<"$work/out")"
ledger_widths "$noon" "$since" 1 >"$work/widths"
read -r -a widths <"$work/widths"
[[ ${widths[0]} == 3600 && ${widths[rows - 1]} == $((3600 << (rows - 1))) && ${widths[rows]} == 3600 ]] ||
  fail "resume must start at the base width from row $rows: ${widths[*]}"
[[ $(sed -n "$((rows + 1))p" "$work/measure/results/windows.tsv" | cut -f2) == $((last_since - 1)) ]] ||
  fail 'the resumed run does not continue from the last row'

# 5. The other measurement scripts stop ingest gracefully too.
for script in measure.sh capacity.sh; do
  if grep -nE 'stop -t 0 [^|]*ingest' "deploy/measure/$script"; then
    fail "$script stops ingest with -t 0"
  fi
done
echo 'night-stop: ok'
