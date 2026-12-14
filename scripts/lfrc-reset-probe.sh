#!/usr/bin/env bash
# Drive N boots of the LFRC reset probe (#359, leviculum-nrf/src/bin/
# lfrc-reset-probe.rs) and decide whether a reset during an LFRC calibration
# hangs the next boot's SoftDevice probe.
#
# Usage: scripts/lfrc-reset-probe.sh <serial> <n> [A|B]
#
#   <serial>  the board's USB serial (FICR DEVICEID, 16 hex digits); the debug
#             port is /dev/serial/by-id/*_<serial>-if00
#   <n>       how many boots to drive
#   [A|B]     pin every boot to arm A (reset during calibration, the trigger)
#             or B (reset after DONE, the control); without it the board
#             alternates A, B, A, B by its boot counter. The driver sends the
#             pin byte (A, B, or U for "unpinned") on every session.
#
# One session is one USB enumeration of the board: the driver waits for the
# port, opens it (DTR up; the probe waits for that before it resets), sends
# the pin byte and reads lines until the port goes away (the reset) or stays
# silent for LFRC_PROBE_HANG_S seconds.
#
# Verdicts, one line each, then the exit code:
#   HANG boot=<n> arm=<X>   exit 3. Boot <n> hung in its SoftDevice probe, and
#       <X> is the arm of the reset that led into it. Two ways to see it: the
#       session's last stage line is `stage=sd_enable_ok` and no
#       `sd_disable_ok` follows within LFRC_PROBE_HANG_S (10 s); or the port
#       does not come back within LFRC_PROBE_RETURN_S after a `stage=reset`
#       (the probe runs before USB enumerates, so a boot that hangs there
#       never shows a line; <n> is then the previous boot + 1). One more boot
#       is not possible without a power cycle, so the driver stops. It never
#       power-cycles a board itself: `rig-power cycle <name>` is the
#       reviewer's.
#   ANOMALY session=<k> reason=<why>   exit 4. A session without a
#       `stage=start` line, or one that went silent without a reset line and
#       without the hang shape.
#   VERDICT good boots=<n> truncated=<m>   exit 0, after one
#       `COUNT arm=<X> start= sd_enable_ok= sd_disable_ok= cal_done=
#       cal_timeout= reset=` line per arm.
# A line counts only when it is complete: it carries `LFRC_PROBE ` and ends
# in the firmware's ` t=<ms>` stamp. Anything else with `LFRC_PROBE` in it is
# a truncated line, counted in `truncated=` and otherwise ignored.
#
# Environment:
#   LFRC_PROBE_BYID      by-id directory (default /dev/serial/by-id)
#   LFRC_PROBE_HANG_S    silence that ends a session (default 10)
#   LFRC_PROBE_RETURN_S  wait for the port to (re)appear (default 20)
#   LFRC_PROBE_REPLAY    a directory of recorded sessions, session-<k>.log;
#                        a missing file is the port not coming back. Used by
#                        scripts/test-lfrc-reset-probe.sh, no board needed.

set -uo pipefail

usage() {
    echo "usage: $0 <serial> <n> [A|B]" >&2
    exit 2
}

if [ $# -lt 2 ] || [ $# -gt 3 ]; then usage; fi
SERIAL="$1"
N="$2"
PIN="${3:-U}"
case "$N" in '' | *[!0-9]*) usage ;; esac
case "$PIN" in A | B | U) ;; *) usage ;; esac

BYID="${LFRC_PROBE_BYID:-/dev/serial/by-id}"
HANG_S="${LFRC_PROBE_HANG_S:-10}"
RETURN_S="${LFRC_PROBE_RETURN_S:-20}"
REPLAY="${LFRC_PROBE_REPLAY:-}"

declare -A COUNT=()
for arm in A B; do
    for st in start sd_enable_ok sd_disable_ok cal_done cal_timeout reset; do
        COUNT[$arm.$st]=0
    done
done
TRUNCATED=0
BOOTS=0

# Value of key <k> in the line <line>, or empty.
field() {
    local line="$1" key="$2" rest
    case " $line " in
        *" $key="*) ;;
        *) return 0 ;;
    esac
    rest=" $line"
    rest="${rest#* "$key"=}"
    printf '%s' "${rest%% *}"
}

# The debug port's path, or empty while the board is not enumerated.
find_port() {
    local p
    for p in "$BYID"/*_"$SERIAL"-if00; do
        if [ -e "$p" ]; then
            printf '%s' "$p"
            return 0
        fi
    done
}

# Wait up to RETURN_S for the port. Prints the path; fails if it never came.
wait_port() {
    local deadline=$((SECONDS + RETURN_S)) p
    while :; do
        p="$(find_port)"
        if [ -n "$p" ]; then
            printf '%s' "$p"
            return 0
        fi
        [ "$SECONDS" -ge "$deadline" ] && return 1
        sleep 0.2
    done
}

# Session state, reset per session by run_session.
S_STAGES=()
S_BOOT=""
S_PLANNED=""
S_PREV=""
S_RESET_ARM=""
S_LAST=""
S_START=0

# Take one raw line into the session state.
take_line() {
    local raw="${1%$'\r'}" body stage
    case "$raw" in *LFRC_PROBE*) ;; *) return 0 ;; esac
    body="LFRC_PROBE ${raw#*LFRC_PROBE }"
    if ! [[ "$body" =~ \ t=[0-9]+$ ]]; then
        TRUNCATED=$((TRUNCATED + 1))
        echo "TRUNCATED $raw"
        return 0
    fi
    stage="$(field "$body" stage)"
    [ -n "$stage" ] || return 0
    S_STAGES+=("$stage")
    S_LAST="$stage"
    case "$stage" in
        start)
            S_START=1
            S_BOOT="$(field "$body" boot)"
            S_PLANNED="$(field "$body" arm)"
            S_PREV="$(field "$body" prev)"
            ;;
        reset)
            S_RESET_ARM="$(field "$body" arm)"
            ;;
    esac
}

# Read session <k> into the session state. Returns 1 when the port (or the
# replay file) is not there at all.
run_session() {
    local k="$1" port line rc
    S_STAGES=()
    S_BOOT=""
    S_PLANNED=""
    S_PREV=""
    S_RESET_ARM=""
    S_LAST=""
    S_START=0
    if [ -n "$REPLAY" ]; then
        [ -f "$REPLAY/session-$k.log" ] || return 1
        exec 3<"$REPLAY/session-$k.log"
    else
        port="$(wait_port)" || return 1
        echo "SESSION $k port=$port"
        stty -F "$port" raw -echo 115200 2>/dev/null
        exec 3<>"$port" || return 1
        printf '%s' "$PIN" >&3
    fi
    while :; do
        line=""
        IFS= read -r -t "$HANG_S" line <&3
        rc=$?
        [ -n "$line" ] && take_line "$line"
        # 0: a full line; >128: silence for HANG_S; else EOF or the port went
        # away, with a last fragment already taken above.
        [ "$rc" -eq 0 ] || break
    done
    exec 3<&-
    return 0
}

prev_arm="-"
last_boot=0
for ((k = 1; k <= N; k++)); do
    if ! run_session "$k"; then
        if [ "$k" -eq 1 ]; then
            echo "ANOMALY session=1 reason=no-port"
            exit 4
        fi
        echo "HANG boot=$((last_boot + 1)) arm=$prev_arm"
        exit 3
    fi
    if [ "$S_LAST" = sd_enable_ok ]; then
        if [ -n "$S_PREV" ]; then
            echo "HANG boot=${S_BOOT:-$((last_boot + 1))} arm=$S_PREV"
        else
            echo "HANG boot=${S_BOOT:-$((last_boot + 1))} arm=$prev_arm"
        fi
        exit 3
    fi
    if [ "$S_START" -ne 1 ]; then
        echo "ANOMALY session=$k reason=no-start"
        exit 4
    fi
    if [ -z "$S_RESET_ARM" ]; then
        echo "ANOMALY session=$k reason=no-reset last=${S_LAST:-none}"
        exit 4
    fi
    arm="$S_RESET_ARM"
    case "$arm" in A | B) ;; *)
        echo "ANOMALY session=$k reason=bad-arm arm=$arm"
        exit 4
        ;;
    esac
    for st in "${S_STAGES[@]}"; do
        if [ -n "${COUNT[$arm.$st]+set}" ]; then
            COUNT[$arm.$st]=$((COUNT[$arm.$st] + 1))
        fi
    done
    echo "BOOT $S_BOOT planned=$S_PLANNED arm=$arm prev=$S_PREV last=$S_LAST"
    BOOTS=$((BOOTS + 1))
    prev_arm="$arm"
    last_boot="${S_BOOT:-$last_boot}"
done

for arm in A B; do
    echo "COUNT arm=$arm start=${COUNT[$arm.start]} sd_enable_ok=${COUNT[$arm.sd_enable_ok]} sd_disable_ok=${COUNT[$arm.sd_disable_ok]} cal_done=${COUNT[$arm.cal_done]} cal_timeout=${COUNT[$arm.cal_timeout]} reset=${COUNT[$arm.reset]}"
done
echo "VERDICT good boots=$BOOTS truncated=$TRUNCATED"
exit 0
