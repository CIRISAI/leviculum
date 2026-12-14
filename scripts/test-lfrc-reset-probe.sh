#!/usr/bin/env bash
# Stub test for the host side of the LFRC reset probe (#359,
# scripts/lfrc-reset-probe.sh). No board: every case replays recorded debug
# port sessions through LFRC_PROBE_REPLAY, one file per USB session, and
# asserts the verdict the driver reaches and the exit code it ends with.
#
# A missing session file is the port not coming back after a reset, which is
# what a board that hangs in the next boot's SoftDevice probe looks like: the
# probe runs before USB enumerates, so a hung boot never shows its own lines.
#
# Usage: bash scripts/test-lfrc-reset-probe.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
DRIVER="$SCRIPT_DIR/lfrc-reset-probe.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILS=0
fail() {
    echo "FAIL: $*"
    FAILS=$((FAILS + 1))
}

# One complete probe boot as the firmware prints it, CRLF and t= stamp
# included. Args: <boot> <planned arm> <prev arm> <arm taken>
good_boot() {
    local b="$1" planned="$2" prev="$3" arm="$4"
    printf '[INFO!] LFRC_PROBE boot=%s arm=%s resetreas=0x00000004 prev=%s stage=start t=12\r\n' "$b" "$planned" "$prev"
    printf '[INFO!] LFRC_PROBE boot=%s stage=sd_enable_ok ret=0 t=13\r\n' "$b"
    printf '[INFO!] LFRC_PROBE boot=%s stage=sd_disable_ok ret=0 t=14\r\n' "$b"
    printf '[INFO!] LFRC_PROBE boot=%s stage=clocks hfxo=1 lfclk=rc t=15\r\n' "$b"
    printf '[INFO!] LFRC_PROBE pin=none t=900\r\n'
    if [ "$arm" = B ]; then
        printf '[INFO!] LFRC_PROBE boot=%s stage=cal_done us=7812 t=1500\r\n' "$b"
    fi
    printf '[INFO!] LFRC_PROBE boot=%s stage=reset arm=%s t=1501\r\n' "$b" "$arm"
}

# Run the driver over the session files in <dir>. Sets OUT and RC.
run_driver() {
    local dir="$1" n="$2"
    OUT="$(LFRC_PROBE_REPLAY="$dir" bash "$DRIVER" DEC9947DAD9D2869 "$n" 2>&1)"
    RC=$?
}

expect_rc() {
    local case="$1" want="$2"
    if [ "$RC" != "$want" ]; then
        fail "$case: exit $RC, want $want; output:"
        printf '%s\n' "$OUT" | sed 's/^/    /'
    fi
}

expect_line() {
    local case="$1" want="$2"
    if ! grep -qxF -- "$want" <<<"$OUT"; then
        fail "$case: no line '$want'; output:"
        printf '%s\n' "$OUT" | sed 's/^/    /'
    fi
}

expect_no_line() {
    local case="$1" pattern="$2"
    if grep -qE -- "$pattern" <<<"$OUT"; then
        fail "$case: unexpected line matching '$pattern'; output:"
        printf '%s\n' "$OUT" | sed 's/^/    /'
    fi
}

# --- Case 1: four good boots, alternating A, B, A, B -----------------------
D="$WORK/good"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
good_boot 2 B A B > "$D/session-2.log"
good_boot 3 A B A > "$D/session-3.log"
good_boot 4 B A B > "$D/session-4.log"
run_driver "$D" 4
expect_rc good 0
expect_line good "COUNT arm=A start=2 sd_enable_ok=2 sd_disable_ok=2 cal_done=0 cal_timeout=0 reset=2"
expect_line good "COUNT arm=B start=2 sd_enable_ok=2 sd_disable_ok=2 cal_done=2 cal_timeout=0 reset=2"
expect_line good "VERDICT good boots=4 truncated=0"
expect_no_line good '^HANG'

# --- Case 2a: arm A resets, the port never comes back ----------------------
D="$WORK/hang-dark"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
good_boot 2 B A B > "$D/session-2.log"
good_boot 3 A B A > "$D/session-3.log"
# no session-4.log: boot 4 never enumerated
run_driver "$D" 6
expect_rc hang-dark 3
expect_line hang-dark "HANG boot=4 arm=A"
expect_no_line hang-dark '^VERDICT good'

# --- Case 2b: a boot whose last line is sd_enable_ok, after an arm A reset --
D="$WORK/hang-line"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
{
    printf '[INFO!] LFRC_PROBE boot=2 arm=B resetreas=0x00000004 prev=A stage=start t=12\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_enable_ok ret=0 t=13\r\n'
} > "$D/session-2.log"
good_boot 3 A B A > "$D/session-3.log"
run_driver "$D" 3
expect_rc hang-line 3
expect_line hang-line "HANG boot=2 arm=A"

# --- Case 3: a truncated line is neither a stage nor a verdict -------------
D="$WORK/truncated"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
{
    printf '[INFO!] LFRC_PROBE boot=2 arm=B resetreas=0x00000004 prev=A stage=start t=12\r\n'
    # The ring lost the tail of this one; the t= stamp never arrived.
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_ena\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_enable_ok ret=0 t=13\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_disable_ok ret=0 t=14\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=cal_done us=7812 t=1500\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=reset arm=B t=1501\r\n'
    # and the reset cut the very last bytes off: no newline either
    printf '[INFO!] LFRC_PROBE boot=2 stage=re'
} > "$D/session-2.log"
run_driver "$D" 2
expect_rc truncated 0
expect_line truncated "COUNT arm=B start=1 sd_enable_ok=1 sd_disable_ok=1 cal_done=1 cal_timeout=0 reset=1"
expect_line truncated "VERDICT good boots=2 truncated=2"

# --- Case 4: a session without a start line --------------------------------
D="$WORK/no-start"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
{
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_enable_ok ret=0 t=13\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_disable_ok ret=0 t=14\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=reset arm=B t=1501\r\n'
} > "$D/session-2.log"
good_boot 3 A B A > "$D/session-3.log"
run_driver "$D" 3
expect_rc no-start 4
expect_line no-start "ANOMALY session=2 reason=no-start"
expect_no_line no-start '^VERDICT good'

if [ "$FAILS" -ne 0 ]; then
    echo "test-lfrc-reset-probe: $FAILS failure(s)"
    exit 1
fi
echo "test-lfrc-reset-probe: all cases passed"
