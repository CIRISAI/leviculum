#!/usr/bin/env bash
# Drive the LFRC reset probe (#359, leviculum-nrf/src/bin/lfrc-reset-probe.rs)
# through <boots> commanded resets and judge each one by the boot after it.
#
# Usage: scripts/lfrc-reset-probe.sh <serial> <boots> <A|B|C|D>
#
#   <serial>  the board's USB serial; the debug port is
#             /dev/serial/by-id/*_<serial>-if00
#   <boots>   how many resets to command (1 or more; exactly 1 for arm D)
#   <A|B|C|D> arm A (0x01, reset during a calibration, the trigger), arm B
#             (0x02, reset after it, the control), arm C (0x03, SoftDevice
#             disable before the reset, fix direction a) or arm D (0x04, as
#             A, and the next boot skips the probe, fix direction b)
#
# The port is opened once per boot and raw mode is set on that held
# descriptor; no other open comes before it. One session:
#   1. Send 0x05 and wait until the boot's reprinted lines are in (up to
#      `stage=clocks_after`). CMD on the board holds one byte, so the arm
#      byte must not follow before the reprint is in. Whatever the board gave
#      out before 0x05 is read first and judged too.
#   2. Judge the boot (below).
#   3. Send the arm byte, read up to `stage=reset arm=<X>`.
#   4. Wait for the port to go and to come back, reopen it, and judge the
#      boot after the reset in the same way. Only then the reset counts.
# A boot's lines are given out once; 0x05 is how a run gets them after a flash
# read-back or an earlier run took them.
#
# The boot after an arm D reset keeps the SoftDevice up, and the probe runs
# no arm in such a boot: it answers the arm byte with `stage=refused`. So arm
# D is one session per call, and the bench power-cycles the board between D
# calls (the driver never does). Any other <boots> with D is a usage error.
#
# A good boot has `stage=start`, `stage=clocks` with `hfxo_ok=1 lfrc_ok=1`,
# `stage=sd_enable_ok ret=0`, `stage=sd_disable_ok ret=0` and
# `stage=clocks_after` with both flags at 1. After a reset, its `boot=` is one
# more than before and its `prev=` is the arm sent. A boot whose `prev=` is D
# is good with `stage=start`, `stage=clocks`, `stage=sd_up ret=0` and
# `stage=clocks_after`, and no probe stage (`sd_enable_ok`, `sd_disable_ok`,
# `sd_enable_failed`). Arm C's session must show `stage=c_disable ret=0`
# before its reset line.
#
# A line counts only when it carries `LFRC_PROBE ` and ends in ` t=<ms>`;
# fields are read by name. `[FW_BUILD]` and `[BOOT_TRACE]` lines are ignored.
#
# Output: one `RESULT session=<k> ...` line per session, one
# `COUNT arm=<X> resets=<n> good_boots=<m>` line, then exactly one of
#   VERDICT good                       exit 0
#   HANG session=<k> boot=<n>          exit 3: after the reset of session <k>,
#       boot <n> did not come back within LFRC_PROBE_RETURN_S, or it showed
#       `stage=clocks` or `stage=sd_enable_ok` last and its port went for good
#       (a `prev=D` boot: `start`, `clocks` or `sd_up` last). With arm C,
#       also HANG session=<k> boot=<this boot> when the port went after the
#       arm with no `stage=c_disable` and did not come back: the disable
#       never returned. The driver never power-cycles the board.
#       A wedged disable may keep USB up instead: see c-disable-silent.
#   ANOMALY session=<k> reason=<why>   exit 4, with <why> one of
#       no-port, open-failed (the port is there and no open succeeded),
#       raw-mode, incomplete-boot (a required line missing or cut off),
#       sd-enable-failed, sd-enable-ret, sd-disable-ret, hfxo-failed,
#       lfrc-failed, clocks-after-failed, cal-timeout, no-reset, bad-arm,
#       probe-not-skipped (a `prev=D` boot ran the probe), sd-up-ret,
#       c-disable-ret, c-disable-missing (arm C's reset line without it),
#       c-disable-silent (arm C: no `stage=c_disable` line came, then
#       LFRC_PROBE_SILENCE_S of silence, and the port stayed; this may be
#       the hang in `sd_softdevice_disable` with USB still enumerated, and
#       counts as a possible hang, not as a board that ignored the byte),
#       arm-in-sd-up-boot (the probe refused the arm: this boot has the
#       SoftDevice up, the board was not power-cycled after a D reset),
#       reset-clocks (`hfxo_ok=0` or `lfrc_ok=0` on the reset line: that reset
#       did not calibrate), port-stayed (no reset seen on the port),
#       boot-sequence (the boot after the reset is not the next boot or not
#       of this arm, a power cycle in between), bad-boot-field (a
#       `stage=start` line whose `boot=` is not all digits), internal (the
#       driver left its loop without counting every reset).
#
# Environment: LFRC_PROBE_BYID (default /dev/serial/by-id),
# LFRC_PROBE_SILENCE_S (20: arm C's longest wait, C_WAIT_MAX_MS 8 s in the
# probe, plus up to 2 s for the disable and the lines, plus a 10 s margin),
# LFRC_PROBE_RETURN_S (20), LFRC_PROBE_QUIET_S
# (0.5, the silence that ends the read of what came before 0x05). Each
# *_S value is seconds, a fraction allowed; anything else is a usage error.
# Tested by scripts/test-lfrc-reset-probe.sh against a fake board.

set -uo pipefail

usage() {
    echo "usage: $0 <serial> <boots> <A|B|C|D>" >&2
    exit 2
}
[ $# -eq 3 ] || usage
SERIAL="$1"
N="$2"
ARM="$3"
case "$N" in '' | *[!0-9]* | 0) usage ;; esac
case "$ARM" in
    A) GO='\x01' ;;
    B) GO='\x02' ;;
    C) GO='\x03' ;;
    D) GO='\x04' ;;
    *) usage ;;
esac
[ "$ARM" != D ] || [ "$((10#$N))" -eq 1 ] || usage
REPRINT='\x05'
BYID="${LFRC_PROBE_BYID:-/dev/serial/by-id}"
SILENCE_S="${LFRC_PROBE_SILENCE_S:-20}"
RETURN_S="${LFRC_PROBE_RETURN_S:-20}"
QUIET_S="${LFRC_PROBE_QUIET_S:-0.5}"
for v in "$SILENCE_S" "$RETURN_S" "$QUIET_S"; do
    [[ "$v" =~ ^[0-9]+(\.[0-9]+)?$ ]] || usage
done

RESETS=0
GOOD=0
PORT=""
PART=""
LINE=""
STAGE=""
BODY=""
LAST=""
declare -A B=()

# End the run: the RESULT line of session <k>, the count, the verdict.
finish() { # <k> <boot> <outcome> <verdict line> <exit code>
    echo "RESULT session=$1 boot=$2 arm=$ARM outcome=$3"
    echo "COUNT arm=$ARM resets=$RESETS good_boots=$GOOD"
    echo "$4"
    exit "$5"
}
anomaly() { finish "$1" "$2" anomaly "ANOMALY session=$1 reason=$3" 4; }

# Milliseconds of the wall clock, into NOW. The separator of EPOCHREALTIME
# follows the locale (a comma in de_DE), so every non-digit goes.
now() { NOW=$((10#${EPOCHREALTIME//[!0-9]/} / 1000)); }
ms() { awk -v s="$1" 'BEGIN { printf "%d", s * 1000 }'; }

# Value of key <k> in <line>, or empty.
field() {
    local rest
    case " $1 " in *" $2="*) ;; *) return 0 ;; esac
    rest=" $1"
    rest="${rest#* "$2"=}"
    printf '%s' "${rest%% *}"
}

find_port() {
    local p
    for p in "$BYID"/*_"$SERIAL"-if00; do
        [ -e "$p" ] && { printf '%s' "$p"; return 0; }
    done
}

# Wait up to RETURN_S for the port, open it once as fd 3 and set raw mode on
# that descriptor. 0 open, 1 never came, 2 there but no open succeeded, 3 raw
# mode refused.
open_port() {
    local deadline
    now
    deadline=$((NOW + $(ms "$RETURN_S")))
    while :; do
        PORT="$(find_port)"
        if [ -n "$PORT" ] && { exec 3<>"$PORT"; } 2>/dev/null; then
            stty raw -echo <&3 || return 3
            PART=""
            return 0
        fi
        now
        if [ "$NOW" -ge "$deadline" ]; then
            [ -n "$(find_port)" ] && return 2
            return 1
        fi
        sleep 0.2
    done
}

# Read one line within 0.2 s into LINE. 0 a line, 1 nothing yet, 2 the port
# went (end of file, an error, or its by-id link is gone).
read_line() {
    local chunk="" rc
    IFS= read -r -t 0.2 chunk <&3
    rc=$?
    if [ "$rc" -eq 0 ]; then
        LINE="$PART$chunk"
        PART=""
        return 0
    fi
    PART+="$chunk"
    if [ "$rc" -gt 128 ] && [ -e "$PORT" ]; then return 1; fi
    return 2
}

# Take LINE when it is a complete stage line: STAGE, BODY and B[stage].
# Text before the last `LFRC_PROBE ` of a line is a line cut together with
# its line end, and only the last one can be whole.
take() {
    local raw="${LINE%$'\r'}"
    STAGE=""
    case "$raw" in *"LFRC_PROBE "*) ;; *) return 1 ;; esac
    BODY="${raw##*LFRC_PROBE }"
    [ "${raw#*LFRC_PROBE }" = "$BODY" ] || echo "TRUNCATED ${raw%LFRC_PROBE *}"
    if ! [[ "$BODY" =~ \ t=[0-9]+$ ]]; then
        echo "TRUNCATED $raw"
        return 1
    fi
    STAGE="$(field "$BODY" stage)"
    [ -n "$STAGE" ] || return 1
    B[$STAGE]="$BODY"
    LAST="$STAGE"
}

# Read lines until stage <until> (empty: none) or LFRC_PROBE_SILENCE_S of
# silence (<silence_ms> overrides it). 0 <until> came, 1 silence, 2 port gone.
read_until() { # <until> [silence_ms]
    local quiet="${2:-$(ms "$SILENCE_S")}" r
    now
    local deadline=$((NOW + quiet))
    while :; do
        read_line
        r=$?
        if [ "$r" -eq 2 ]; then return 2; fi
        now
        if [ "$r" -eq 0 ]; then
            deadline=$((NOW + quiet))
            take && [ -n "$1" ] && [ "$STAGE" = "$1" ] && return 0
        elif [ "$NOW" -ge "$deadline" ]; then
            return 1
        fi
    done
}

# Read the boot on fd 3 and judge it into WHY (empty: a good boot) and GONE
# (1 when its port went before the boot was complete).
judge_boot() {
    local st flag need="sd_enable_ok sd_disable_ok"
    B=()
    LAST=""
    WHY=""
    GONE=0
    read_until "" "$(ms "$QUIET_S")"
    if [ $? -eq 2 ]; then
        GONE=1
    else
        printf '%b' "$REPRINT" >&3
        read_until clocks_after
        [ $? -eq 2 ] && GONE=1
    fi
    DBOOT=0
    [ "$(field "${B[start]:-}" prev)" = D ] && DBOOT=1 && need=sd_up
    if [ -n "${B[start]+set}" ] && ! [[ "$(field "${B[start]}" boot)" =~ ^[0-9]+$ ]]; then
        WHY=bad-boot-field
    elif [ "$DBOOT" = 1 ] && [ -n "${B[sd_enable_ok]+set}${B[sd_disable_ok]+set}${B[sd_enable_failed]+set}" ]; then
        WHY=probe-not-skipped
    elif [ -n "${B[sd_up]+set}" ] && [ "$(field "${B[sd_up]}" ret)" != 0 ]; then
        WHY=sd-up-ret
    elif [ -n "${B[sd_enable_failed]+set}" ]; then
        WHY=sd-enable-failed
    elif [ -n "${B[clocks]+set}" ] && [ "$(field "${B[clocks]}" hfxo_ok)" != 1 ]; then
        WHY=hfxo-failed
    elif [ -n "${B[clocks]+set}" ] && [ "$(field "${B[clocks]}" lfrc_ok)" != 1 ]; then
        WHY=lfrc-failed
    elif [ -n "${B[sd_enable_ok]+set}" ] && [ "$(field "${B[sd_enable_ok]}" ret)" != 0 ]; then
        WHY=sd-enable-ret
    elif [ -n "${B[sd_disable_ok]+set}" ] && [ "$(field "${B[sd_disable_ok]}" ret)" != 0 ]; then
        WHY=sd-disable-ret
    fi
    if [ -z "$WHY" ] && [ -n "${B[clocks_after]+set}" ]; then
        for flag in hfxo_ok lfrc_ok; do
            [ "$(field "${B[clocks_after]}" "$flag")" = 1 ] || WHY=clocks-after-failed
        done
    fi
    [ -n "$WHY" ] && return 0
    for st in start clocks $need clocks_after; do
        [ -n "${B[$st]+set}" ] || WHY=incomplete-boot
    done
}

open_port
case $? in
    1) anomaly 1 - no-port ;;
    2) anomaly 1 - open-failed ;;
    3) anomaly 1 - raw-mode ;;
esac
judge_boot
[ -z "$WHY" ] || anomaly 1 - "$WHY"
GOOD=1
boot="$(field "${B[start]}" boot)"

for ((k = 1; k <= N; k++)); do
    B=()
    printf '%b' "$GO" >&3
    read_until reset
    r=$?
    if [ "$r" -ne 0 ] && [ "$ARM" = C ] && [ "$r" -eq 2 ] && [ -z "${B[c_disable]+set}" ]; then
        exec 3<&-
        open_port
        [ $? -eq 1 ] && finish "$k" "$boot" hang "HANG session=$k boot=$boot" 3
    fi
    [ -z "${B[refused]+set}" ] || anomaly "$k" "$boot" arm-in-sd-up-boot
    if [ "$r" -eq 1 ] && [ "$ARM" = C ] && [ -z "${B[c_disable]+set}" ]; then
        anomaly "$k" "$boot" c-disable-silent
    fi
    [ "$r" -eq 0 ] || anomaly "$k" "$boot" no-reset
    [ -z "${B[cal_timeout]+set}" ] || anomaly "$k" "$boot" cal-timeout
    if [ "$ARM" = C ]; then
        [ -z "${B[sd_enable_failed]+set}" ] || anomaly "$k" "$boot" sd-enable-failed
        [ -n "${B[c_disable]+set}" ] || anomaly "$k" "$boot" c-disable-missing
        [ "$(field "${B[c_disable]}" ret)" = 0 ] || anomaly "$k" "$boot" c-disable-ret
    fi
    [ "$(field "$BODY" arm)" = "$ARM" ] || anomaly "$k" "$boot" bad-arm
    if [ "$(field "$BODY" hfxo_ok)" != 1 ] || [ "$(field "$BODY" lfrc_ok)" != 1 ]; then
        anomaly "$k" "$boot" reset-clocks
    fi
    # The reset: the port goes.
    now
    deadline=$((NOW + $(ms "$RETURN_S")))
    while read_line || [ $? -eq 1 ]; do
        now
        [ "$NOW" -lt "$deadline" ] || anomaly "$k" "$boot" port-stayed
    done
    exec 3<&-
    next=$((10#$boot + 1))
    open_port
    case $? in
        1) finish "$k" "$boot" hang "HANG session=$k boot=$next" 3 ;;
        2) anomaly "$k" "$boot" open-failed ;;
        3) anomaly "$k" "$boot" raw-mode ;;
    esac
    judge_boot
    if [ -n "$WHY" ] && [ "$GONE" = 1 ]; then
        exec 3<&-
        open_port
        if [ $? -eq 1 ] && case "$DBOOT:$LAST" in 0:clocks | 0:sd_enable_ok | 1:start | 1:clocks | 1:sd_up) true ;; *) false ;; esac; then
            finish "$k" "$boot" hang "HANG session=$k boot=$next" 3
        fi
    fi
    [ -z "$WHY" ] || anomaly "$k" "$boot" "$WHY"
    if [ "$(field "${B[start]}" boot)" != "$next" ] ||
        [ "$(field "${B[start]}" prev)" != "$ARM" ]; then
        anomaly "$k" "$boot" boot-sequence
    fi
    RESETS=$((RESETS + 1))
    GOOD=$((GOOD + 1))
    echo "RESULT session=$k boot=$boot arm=$ARM next_boot=$next outcome=good"
    boot="$next"
done
# A shell error that left the loop early must not read as a good run.
[ "$RESETS" -eq "$N" ] || anomaly "$k" "${boot:--}" internal
echo "COUNT arm=$ARM resets=$RESETS good_boots=$GOOD"
echo "VERDICT good"
exit 0
