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
#             go byte on every session: GO_PIN_A, GO_PIN_B or GO_UNPIN below,
#             control bytes the probe never prints, so no echo of its own
#             output can start a reset.
#
# One session is one USB enumeration of the board: the driver waits for the
# port, opens it once and holds that descriptor (DTR up; the probe waits for
# that before it resets), sets it raw, sends the go byte and reads lines
# until the port goes away (the reset) or stays silent for LFRC_PROBE_HANG_S
# seconds. After the <n>th session one more is read, without a go byte: the
# boot that follows the last reset, up to its `stage=clocks` line. A reset is
# counted only when the boot that followed it was seen.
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
#       `stage=start` line (no-start), one that went silent without a reset
#       line and without the hang shape (no-reset), a port that is there but
#       cannot be opened until LFRC_PROBE_RETURN_S ends (open-failed) or not
#       set raw (raw-mode), and a boot that did not test what it claims:
#       sd-enable-failed, sd-enable-ret, sd-disable-ret (a non-zero `ret=`),
#       hfxo-failed, lfrc-failed (`hfxo_ok=0`, `lfrc_ok=0`), cal-timeout.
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

# The go bytes, the same as the probe's constants of these names.
GO_PIN_A='\x01'
GO_PIN_B='\x02'
GO_UNPIN='\x05'
case "$PIN" in
    A) GO="$GO_PIN_A" ;;
    B) GO="$GO_PIN_B" ;;
    *) GO="$GO_UNPIN" ;;
esac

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

# Wait up to RETURN_S for the port and open it as fd 3, once: an open is
# retried until the deadline, since a by-id link can outlive the tty that
# went away for a moment. Returns 0 with fd 3 open and PORT set, 1 when the
# port never came, 2 when it is there and no open succeeded.
open_port() {
    local deadline=$((SECONDS + RETURN_S))
    while :; do
        PORT="$(find_port)"
        if [ -n "$PORT" ] && exec 3<>"$PORT"; then
            return 0
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            [ -n "$(find_port)" ] && return 2
            return 1
        fi
        sleep 0.2
    done
} 2>/dev/null

# Session state, reset per session by run_session.
S_STAGES=()
S_BOOT=""
S_PLANNED=""
S_PREV=""
S_RESET_ARM=""
S_LAST=""
S_START=0
S_CLOCKS=0
S_WHY=""

# The first reason this session is not a test of what it claims.
flag() { [ -n "$S_WHY" ] || S_WHY="$1"; }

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
        sd_enable_failed) flag sd-enable-failed ;;
        sd_enable_ok) [ "$(field "$body" ret)" = 0 ] || flag sd-enable-ret ;;
        sd_disable_ok) [ "$(field "$body" ret)" = 0 ] || flag sd-disable-ret ;;
        cal_timeout) flag cal-timeout ;;
        clocks)
            S_CLOCKS=1
            [ "$(field "$body" hfxo_ok)" = 1 ] || flag hfxo-failed
            [ "$(field "$body" lfrc_ok)" = 1 ] || flag lfrc-failed
            ;;
    esac
}

# Read session <k> into the session state; <final> 1 reads the boot after the
# last reset, with no go byte, up to its clocks line. Returns 1 when the port
# (or the replay file) is not there at all; ends the run itself on a port it
# cannot open or set raw.
run_session() {
    local k="$1" final="$2" line rc
    S_STAGES=()
    S_BOOT=""
    S_PLANNED=""
    S_PREV=""
    S_RESET_ARM=""
    S_LAST=""
    S_START=0
    S_CLOCKS=0
    S_WHY=""
    if [ -n "$REPLAY" ]; then
        [ -f "$REPLAY/session-$k.log" ] || return 1
        exec 3<"$REPLAY/session-$k.log"
    else
        open_port
        case $? in
            1) return 1 ;;
            2)
                echo "PORT $PORT cannot be opened"
                echo "ANOMALY session=$k reason=open-failed"
                exit 4
                ;;
        esac
        echo "SESSION $k port=$PORT"
        # Raw on the descriptor already held, not on a second open of the
        # path: closing that one would drop DTR and lose what the board
        # wrote into it.
        if ! stty raw -echo 115200 <&3 2>/dev/null; then
            echo "ANOMALY session=$k reason=raw-mode"
            exit 4
        fi
        [ "$final" = 1 ] || printf '%b' "$GO" >&3
    fi
    while :; do
        line=""
        IFS= read -r -t "$HANG_S" line <&3
        rc=$?
        [ -n "$line" ] && take_line "$line"
        # 0: a full line; >128: silence for HANG_S; else EOF or the port went
        # away, with a last fragment already taken above.
        [ "$rc" -eq 0 ] || break
        [ "$final" = 1 ] && [ "$S_CLOCKS" = 1 ] && break
    done
    exec 3<&-
    return 0
}

prev_arm="-"
last_boot=0
for ((k = 1; k <= N + 1; k++)); do
    final=0
    [ "$k" -gt "$N" ] && final=1
    if ! run_session "$k" "$final"; then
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
    if [ -n "$S_WHY" ]; then
        echo "ANOMALY session=$k reason=$S_WHY"
        exit 4
    fi
    # This boot was seen: the reset that led into it counts.
    if [ "$k" -gt 1 ]; then
        COUNT[$prev_arm.reset]=$((COUNT[$prev_arm.reset] + 1))
    fi
    if [ "$final" = 1 ]; then
        echo "BOOT $S_BOOT planned=$S_PLANNED prev=$S_PREV last=$S_LAST final"
        break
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
        if [ "$st" != reset ] && [ -n "${COUNT[$arm.$st]+set}" ]; then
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
