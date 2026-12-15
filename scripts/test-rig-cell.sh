#!/usr/bin/env bash
# shellcheck disable=SC2030,SC2031  # each case sets its environment in its own subshell on purpose
# Fixture test for scripts/rig-cell.sh and the boards' readers (LV-1421,
# LV-1483, order 2559).
#
# rig-cell takes the bench's LNode debug ports from the one reader system
# (`rig-readers stop --by rig-cell <pid>`) and gives them back through it
# (`rig-readers start --by rig-cell <pid>`), and it signals no process except
# its own executor. On 2026-12-09 an earlier version of this test gave
# rig-cell a by-id link to /dev/null; rig-cell ran `lsof -t` on it and sent
# SIGTERM to every process that had /dev/null open, the pass that ran the
# test among them. The cases, by the names of order 2559:
#
#   start_gets_no_lock_fd           `start` holds neither bench.lock (fd 7)
#                                   nor a caller's lock on fd 9; the control
#                                   without the fd closer fails
#   waits_for_late_link             a link back ~2 s after the cell is there
#                                   when `start` runs (control: wait 0 fails);
#                                   the wait is one deadline for all boards
#   bad_link_wait_is_bounded        a bad LEV_RIG_LINK_WAIT refuses before
#                                   `stop`, under a time limit of the test
#   lost_board_list_is_not_all_back rig.toml gone during the cell, a link
#                                   missing: no plain "readers started"
#   holder_check_with_lost_list     `stop` removes rig.toml while a test
#                                   process holds the port: no cell, `start`
#   lsof_absent_refuses             no lsof on PATH: no cell
#   link_retargeted_to_file_refused `stop` points the link at a regular file:
#                                   refused, lsof never called
#   nested_hold_kept                a STOP file of another living holder stays
#                                   unchanged (the stub's `stop --by` writes
#                                   over it as the real tool does), nothing
#                                   is lifted, that holder is named, and
#                                   the holder check still runs (lsof)
#   dead_holder_is_not_foreign      STOP-board-a names a pid that is gone:
#                                   stop --by rig-cell, cell, start (2563)
#   no_holder_is_not_foreign        STOP-board-a names no holder: the same
#   status_failure_refuses          `status` rc 64: nothing stopped, no cell
#   start_silent_names_every_board  `start` prints nothing, rc 0: every board
#                                   is named not started, no "readers started"
#   lsof_fail_realistic_stays_refused  lsof prints its real status error,
#                                   rc 1: refused, no cell
#   c1_foreign_holder_refused       a foreign holder is named and lives
#   c2_link_to_devnull_refused      /dev/null or a regular file is refused,
#                                   nothing is signalled, nothing looked up
#   c3_one_term_hands_back          one SIGTERM mid-cell still ends in `start`
#   c4_normal_cell                  stop, cell, start
#
# Safety, binding for every case here:
#   - rig-cell runs in a child bash under setsid that sources it and replaces
#     `kill` by a recorder; a `kill` program on the child's PATH records too.
#     The recorder forwards a real signal only to the executor stub of the
#     cell (its command line carries this run's marker), the one process
#     rig-cell may start and signal; `kill -0` probes pass through.
#   - lsof runs only against files in the test directory; where a link points
#     elsewhere (/dev/null), `lsof` is a recorder.
#   - every process this test signals was started by it and is checked by
#     its command line before the signal.
#
# rig-cell accepts only /dev/ttyACM<n> and /dev/ttyUSB<n> character devices
# as ports. The fixture's ports are regular files named ttyACM0 here, so the
# cases that need a valid port replace the one predicate rig_is_port_device
# in the child; c2 and link_retargeted_to_file_refused keep the real one or
# need a refusal.
#
# The rig-readers stub records its argv. `start` lists the by-id directory as
# it is at that moment, records the time and its own open descriptors,
# refuses a board whose STOP file names another living holder with the real
# rig-readers' line (/home/lew/rig-run/rig-readers, may_lift), and names
# each present board it started (unless STUB_START_SILENT). `stop --by`
# writes its holder over STOP-board-a as the real tool does, and can remove
# rig.toml or retarget a link, per case. `status` reports STOP-board-a with
# the real tool's lines: a living holder, a holder that is gone (rc 1), no
# holder; or refuses with rc STUB_STATUS_RC and a usage line.
#
# Usage: bash scripts/test-rig-cell.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
RIG_CELL="$SCRIPT_DIR/rig-cell.sh"

WORK="$(mktemp -d)"
MARK="rigcelltest$$x$RANDOM"
: >"$WORK/started"
LINK_NAME_A=usb-leviculum_leviculum_T114_AAAA000000000001-if00
LINK_NAME_B=usb-leviculum_leviculum_Pocket_BBBB000000000002-if00

# Every pid this test starts is written down here, from any subshell.
started() { printf '%s\n' "$1" >>"$WORK/started"; }

# Ends only what this test started, each pid checked by its marker first.
cleanup() {
    local pid
    while read -r pid; do
        if [ -n "$pid" ] && grep -qF "$MARK" "/proc/$pid/cmdline" 2>/dev/null; then
            builtin kill -KILL "$pid" 2>/dev/null
        fi
    done <"$WORK/started"
    rm -rf "$WORK"
}
trap cleanup EXIT

PASS=0
FAIL=0
ok() {
    PASS=$((PASS + 1))
    printf 'ok    %s\n' "$1"
}
bad() {
    FAIL=$((FAIL + 1))
    printf 'FAIL  %s\n' "$1"
}
show() {
    local f
    for f in "$@"; do
        [ -e "$f" ] && sed "s|^|        ${f##*/}: |" "$f"
    done
    return 0
}

# True if <pid>'s command line carries the marker.
marked() { grep -qF "$MARK" "/proc/$1/cmdline" 2>/dev/null; }

# The pids holding any of <file...> (files of this test only) open, sorted,
# on one line.
holders_of() { lsof -w -t -- "$@" 2>/dev/null | sort -un | tr '\n' ' '; }

# A PATH directory with every program of /usr/bin except lsof.
NOLSOF="$WORK/nolsof-bin"
mkdir -p "$NOLSOF"
for prog in /usr/bin/*; do
    [ "${prog##*/}" = lsof ] || ln -s "$prog" "$NOLSOF/${prog##*/}"
done

# A `kill` program for the child's PATH: records, signals nothing.
mkdir -p "$WORK/kill-bin"
cat >"$WORK/kill-bin/kill" <<'EOF'
#!/usr/bin/env bash
printf 'PATH-kill %s\n' "$*" >>"$STUB_KILLS"
exit 0
EOF
chmod +x "$WORK/kill-bin/kill"

cat >"$WORK/rig-readers" <<'EOF'
#!/usr/bin/env bash
dir="${STUB_CALLS%/*}"
# `status` only reads; it goes to its own record, the call order stays.
if [ "${1:-}" = status ]; then
    printf '%s\n' "$*" >>"$dir/status-calls"
else
    printf '%s\n' "$*" >>"$STUB_CALLS"
fi
# The living holder named by STOP-board-a, as `<name> <pid>`, or nothing.
live_holder() {
    local hn hp
    [ -s "$dir/STOP-board-a" ] || return 1
    read -r hn hp < <(sed -n 's/^by=\([^ ]*\) pid=\([0-9]*\)$/\1 \2/p' "$dir/STOP-board-a")
    [ -n "${hp:-}" ] && grep -qF "$hn" "/proc/$hp/cmdline" 2>/dev/null || return 1
    printf '%s %s\n' "$hn" "$hp"
}
case "${1:-}" in
start)
    date +%s.%N >"$dir/start-time"
    ls "$LEV_RIG_BY_ID" >"$dir/at-start" 2>/dev/null
    ls -l "/proc/$$/fd/" >"$dir/start-fds" 2>&1
    rc=0
    refused=""
    if read -r hn hp < <(live_holder) &&
        ! { [ "${2:-}" = --by ] && [ "${3:-}" = "$hn" ] && [ "${4:-}" = "$hp" ]; }; then
        echo "board-a: NOT STARTED, STOP-board-a belongs to $hn pid=$hp, which still runs"
        refused=1
        rc=1
    else
        rm -f "$dir/STOP-board-a"
    fi
    # The real tool says per present board that its reader started, unless
    # the case wants it silent (as the real tool is when rig.toml is gone).
    if [ -z "${STUB_START_SILENT:-}" ]; then
        for link in "$LEV_RIG_BY_ID"/*; do
            [ -e "$link" ] || continue
            case "$link" in *_AAAA000000000001-if00) [ -n "$refused" ] && continue; n=board-a ;; *) n=board-b ;; esac
            echo "$n: started pid=$$ holding $link -> $(readlink -f "$link")"
        done
    fi
    exit "$rc"
    ;;
stop)
    # As the real tool (/home/lew/rig-run/rig-readers, stop): `--by` writes
    # its holder over the STOP file, whoever held it before.
    if [ "${2:-}" = --by ]; then
        printf 'by=%s pid=%s\n' "$3" "$4" >"$dir/STOP-board-a"
    else
        : >"$dir/STOP-board-a"
    fi
    [ -n "${STUB_STOP_RM_TOML:-}" ] && rm -f "$LEV_RIG_TOML"
    [ -n "${STUB_RETARGET_LINK:-}" ] && ln -sfn "$STUB_RETARGET_TO" "$STUB_RETARGET_LINK"
    ;;
status)
    # As the real tool's usage refusal, when the case asks for it.
    if [ -n "${STUB_STATUS_RC:-}" ]; then
        echo "usage: rig-readers start|stop|status|restart [--by <name> <pid>]" >&2
        exit "$STUB_STATUS_RC"
    fi
    # The real tool's lines (/home/lew/rig-run/rig-readers, status) for
    # STOP-board-a: a living holder, a holder that is gone, no holder.
    if read -r hn hp < <(live_holder); then
        echo "board-a: stopped by $hn pid=$hp 3 s ago (STOP-board-a, the holder runs)"
    elif read -r hn hp < <(sed -n 's/^by=\([^ ]*\) pid=\([0-9]*\)$/\1 \2/p' "$dir/STOP-board-a" 2>/dev/null) &&
        [ -n "${hp:-}" ]; then
        echo "board-a: STOPPED: its holder $hn pid=$hp is gone, no restart came (STOP-board-a 3 s old)"
        echo "rig-readers status: 0 ok, 1 failing, 0 stopped, 0 absent"
        exit 1
    elif [ -e "$dir/STOP-board-a" ]; then
        echo "board-a: stopped by STOP-board-a 3 s ago"
    else
        echo "board-a: ok pid=1 holding $LEV_RIG_BY_ID"
    fi
    echo "rig-readers status: 0 ok, 0 failing, 0 stopped, 0 absent"
    ;;
esac
exit 0
EOF
chmod +x "$WORK/rig-readers"

# A process this test owns that holds <file> open (when given) until it is
# ended; its command line is "holder-<MARK>". Prints its pid.
# Args: $1 = file to hold, or ""
hold() {
    # shellcheck disable=SC2016  # expanded by the holder, not here
    setsid bash -c '[ -n "$1" ] && exec 3<>"$1"; exec -a "holder-$2" sleep 60' \
        "holder-$MARK" "$1" "$MARK" </dev/null >/dev/null 2>&1 &
    local pid=$!
    started "$pid"
    for _ in $(seq 1 50); do
        if grep -qF "holder-$MARK" "/proc/$pid/cmdline" 2>/dev/null &&
            { [ -z "$1" ] || [ -n "$(holders_of "$1")" ]; }; then
            break
        fi
        sleep 0.1
    done
    printf '%s\n' "$pid"
}

# The bench for one case in <dir>: its own rig.toml with board-a (and
# board-b with $3 = two), a by-id link for each pointing at <target> unless
# <target> is "-", the executor stub, the proof. The executor stub records
# its cell and the time it ends; STUB_CELL_MODE picks a behaviour.
# Args: $1 = case dir, $2 = link target or "-", $3 = "one" or "two"
bench() {
    local dir="$1" target="$2" boards="${3:-one}"
    mkdir -p "$dir/by-id" "$dir/rig-run" "$dir/ci" "$dir/state" "$dir/snap/hardware"
    : >"$dir/calls"
    : >"$dir/kills"
    : >"$dir/ttyACM0"
    : >"$dir/ttyACM1"
    printf '[devices.board-a]\nfirmware = "lnode"\nserial = "AAAA000000000001"\n\n' >"$dir/rig.toml"
    printf '[devices.some-rnode]\nfirmware = "rnode"\nserial = "5896000022"\n' >>"$dir/rig.toml"
    if [ "$boards" = two ]; then
        printf '\n[devices.board-b]\nfirmware = "lnode"\nserial = "BBBB000000000002"\n' >>"$dir/rig.toml"
    fi
    if [ "$target" != - ]; then
        ln -s "$target" "$dir/by-id/$LINK_NAME_A"
        [ "$boards" = two ] && ln -s "$dir/ttyACM1" "$dir/by-id/$LINK_NAME_B"
    fi
    cat >"$dir/snap/periculum-bin" <<EOF
#!/usr/bin/env bash
printf 'cell %s\n' "\${*: -1}" >>"$dir/calls"
case "\${STUB_CELL_MODE:-}" in
hang)
    echo \$\$ >"$dir/cell.pid"
    exec -a "cell-$MARK" sleep 30
    ;;
reset)
    # Every board resets: its link goes, and comes back two seconds later.
    rm -f "$dir/by-id/$LINK_NAME_A" "$dir/by-id/$LINK_NAME_B"
    (
        sleep 2
        [ -d "$dir/by-id" ] && ln -s "$dir/ttyACM0" "$dir/by-id/$LINK_NAME_A"
        [ -d "$dir/by-id" ] && grep -q board-b "$dir/rig.toml" 2>/dev/null &&
            ln -s "$dir/ttyACM1" "$dir/by-id/$LINK_NAME_B"
    ) </dev/null >/dev/null 2>&1 &
    ;;
vanish)
    # Every board's link goes and does not come back.
    rm -f "$dir/by-id/$LINK_NAME_A" "$dir/by-id/$LINK_NAME_B"
    ;;
vanish-and-lose-list)
    rm -f "$dir/by-id/$LINK_NAME_A" "$dir/rig.toml"
    ;;
esac
date +%s.%N >"$dir/cell-end"
echo "VERDICT stub_cell GREEN"
EOF
    chmod +x "$dir/snap/periculum-bin"
    printf 'abcdef\n' >"$dir/proof"
}

# The child that runs rig-cell: sources it, replaces `kill` by the recorder
# (and, per case, rig_is_port_device and lsof), and runs rig_cell_main.
# $0 of the child carries the marker, so the test can verify the pid it
# signals. A caller lock on fd 9 is taken first, as erase.sh does.
# Args: $1 = case dir, $2 = "port-ok" or "port-real", $3 = "lsof-real",
# "lsof-record" (records, finds nothing), "lsof-trace" (records, then runs
# the real lsof) or "lsof-fail", rest = cells
child() {
    local dir="$1" port="$2" lsofmode="$3"
    shift 3
    # shellcheck disable=SC2016  # expanded by the child, not here
    setsid bash -c '
        dir="$1" port="$2" lsofmode="$3" mark="$4"
        shift 4
        exec 9>"$dir/caller.lock"
        flock -n 9 || exit 99
        # shellcheck source=scripts/rig-cell.sh
        . "$RIG_CELL_UNDER_TEST"
        kill() {
            local a pid="" sig=""
            for a in "$@"; do
                case "$a" in -0) sig=0 ;; -*) ;; *) pid="$a" ;; esac
            done
            printf "%s\n" "$*" >>"$dir/kills"
            if [ "$sig" = 0 ] || grep -qF "cell-$mark" "/proc/$pid/cmdline" 2>/dev/null; then
                builtin kill "$@"
            else
                return 0
            fi
        }
        if [ "$port" = port-ok ]; then
            rig_is_port_device() { [[ "$1" =~ /tty(ACM|USB)[0-9]+$ ]] && [ -f "$1" ]; }
        fi
        if [ "$lsofmode" = lsof-record ]; then
            lsof() {
                printf "%s\n" "$*" >>"$dir/lsof-calls"
                return 1
            }
        elif [ "$lsofmode" = lsof-trace ]; then
            lsof() {
                printf "%s\n" "$*" >>"$dir/lsof-calls"
                command lsof "$@"
            }
        elif [ "$lsofmode" = lsof-fail ]; then
            lsof() {
                echo "lsof: status error on ${!#}: No such file or directory" >&2
                return 1
            }
        fi
        rig_cell_main "$@"
    ' "runner-$MARK" "$dir" "$port" "$lsofmode" "$MARK" "$@" \
        </dev/null >"$dir/out" 2>&1 &
    CHILD=$!
    started "$CHILD"
}

# Environment of every child.
export_env() {
    local dir="$1"
    export RIG_CELL_UNDER_TEST="$RIG_CELL" \
        LEV_RIG_RUN="$dir/rig-run" LEV_RIG_TOML="$dir/rig.toml" \
        LEV_RIG_BY_ID="$dir/by-id" LEV_RIG_LOG_DIR="$dir/ci" \
        LEV_RIG_RUNLOG="$dir/runner.log" LEV_RIG_STATE="$dir/state" \
        LEV_RIG_SNAPSHOT="$dir/snap" LEV_RIG_PERICULUM_SHA=stub \
        LEV_RIG_PROOF="$dir/proof" LEV_RIG_READERS="$WORK/rig-readers" \
        LEV_RIG_LINK_WAIT=2 STUB_CALLS="$dir/calls" STUB_KILLS="$dir/kills" \
        PATH="$WORK/kill-bin:$PATH" HOME="$dir"
    # The old runner's reader, should it still be called: a stub that
    # records, so that no real reader is started by the red run.
    printf 'import sys\nopen("%s/old-reader","a").write(" ".join(sys.argv)+"\\n")\n' "$dir" \
        >"$dir/old-reader.py"
    export LEV_RIG_READER="$dir/old-reader.py" LEV_RIG_READER_WAIT=2
}

# True while <pid> exists and is not a zombie.
# Args: $1 = pid
alive() {
    local st
    st="$(cat "/proc/$1/stat" 2>/dev/null)" || return 1
    st="${st##*) }"
    [ "${st%% *}" != Z ]
}

# Waits up to <s> seconds for the child to end and sets AWAITED to its rc, or
# to "running" (and then ends it). Called in the shell that started the
# child, never in $(...): only the parent can collect the rc.
# Args: $1 = seconds
await_child() {
    local i
    for ((i = 0; i < $1 * 10; i++)); do
        alive "$CHILD" || break
        sleep 0.1
    done
    if alive "$CHILD"; then
        AWAITED=running
        marked "$CHILD" && builtin kill -KILL "$CHILD" 2>/dev/null
        wait "$CHILD" 2>/dev/null
        return
    fi
    wait "$CHILD" 2>/dev/null
    AWAITED=$?
}

# Runs one child to its end (at most <s> seconds) and writes its rc to
# <dir>/rc. Args: $1 = case dir, $2 = seconds, $3 = port mode, $4 = lsof mode
run_case() {
    child "$1" "$3" "$4" stub_cell
    await_child "$2"
    echo "$AWAITED" >"$1/rc"
}

# The kill calls of a case that are neither a `kill -0` probe nor aimed at
# the cell's own executor process.
# Args: $1 = case dir
foreign_kills() {
    local line cell
    cell="$(cat "$1/cell.pid" 2>/dev/null)"
    while read -r line; do
        case " $line " in *" -0 "*) continue ;; esac
        [ -n "$cell" ] && [ "${line##* }" = "$cell" ] && continue
        printf '%s\n' "$line"
    done <"$1/kills"
}

# The recorded rig-readers and cell calls, first word each, on one line.
calls_of() { cut -d' ' -f1 "$1/calls" | tr '\n' ' '; }
rc_of() { cat "$1/rc" 2>/dev/null; }
refused() { [ "$(rc_of "$1")" != 0 ] && [ "$(rc_of "$1")" != running ]; }
no_cell() { ! grep -q '^cell ' "$1/calls"; }
start_last() { [ "$(tail -1 "$1/calls" | cut -d' ' -f1)" = start ]; }
plain_started() { grep -qE '[0-9]Z readers started$' "$1/out"; }

# --- start_gets_no_lock_fd ----------------------------------------------------
# Against <script>: true iff `start` ran with neither bench.lock nor the
# caller's fd 9 lock open.
# Args: $1 = script, $2 = case dir
lock_fd_case() {
    bench "$2" "$2/ttyACM0"
    (
        export_env "$2"
        export RIG_CELL_UNDER_TEST="$1"
        run_case "$2" 30 port-ok lsof-real
    )
    [ -s "$2/start-fds" ] && ! grep -qE 'bench\.lock|caller\.lock' "$2/start-fds"
}
D="$WORK/fd"
if lock_fd_case "$RIG_CELL" "$D"; then
    ok "start_gets_no_lock_fd: start holds neither bench.lock nor the caller's lock"
else
    bad "start_gets_no_lock_fd: start holds neither bench.lock nor the caller's lock"
    show "$D/rc" "$D/calls" "$D/start-fds" "$D/out"
fi
grep -vxF '        rig_close_inherited_fds' "$RIG_CELL" >"$WORK/rig-cell-noclose.sh"
if cmp -s "$RIG_CELL" "$WORK/rig-cell-noclose.sh"; then
    bad "start_gets_no_lock_fd control: the fd closer's call could not be taken out"
elif lock_fd_case "$WORK/rig-cell-noclose.sh" "$WORK/fd-control"; then
    bad "start_gets_no_lock_fd control: without the closer the case must fail"
else
    ok "start_gets_no_lock_fd control: without the closer the case fails"
fi
echo "        start fds: $(grep -oE '[0-9]+ -> .*' "$D/start-fds" 2>/dev/null | tr '\n' ';')"
echo "        control start fds: $(grep -oE '[0-9]+ -> .*(lock)' "$WORK/fd-control/start-fds" 2>/dev/null | tr '\n' ';')"

# --- waits_for_late_link ------------------------------------------------------
# Against a wait of <s>: board-a resets in the cell and its link is back two
# seconds later. True iff the link is there when `start` runs.
# Args: $1 = case dir, $2 = wait, $3 = "one" or "two" boards
late_link_case() {
    bench "$1" "$1/ttyACM0" "$3"
    (
        export_env "$1"
        export STUB_CELL_MODE=reset LEV_RIG_LINK_WAIT="$2"
        run_case "$1" 30 port-ok lsof-real
    )
    start_last "$1" && grep -qxF "$LINK_NAME_A" "$1/at-start" 2>/dev/null
}
# Seconds from the cell's end to `start`, to a tenth.
handback_s() { awk -v a="$(cat "$1/cell-end" 2>/dev/null)" -v b="$(cat "$1/start-time" 2>/dev/null)" \
    'BEGIN { if (a == "" || b == "") print "none"; else printf "%.1f", b - a }'; }
D="$WORK/late"
if late_link_case "$D" 10 one && [ "$(rc_of "$D")" = 0 ] && plain_started "$D"; then
    ok "waits_for_late_link: a link back two seconds after the cell is there at start"
else
    bad "waits_for_late_link: a link back two seconds after the cell is there at start"
    show "$D/rc" "$D/calls" "$D/at-start" "$D/out"
fi
echo "        at start: $(tr '\n' ' ' <"$D/at-start" 2>/dev/null) hand-back after $(handback_s "$D") s"
sleep 2.5
if late_link_case "$WORK/late-control" 0 one; then
    bad "waits_for_late_link control: with LEV_RIG_LINK_WAIT=0 the case must fail"
else
    ok "waits_for_late_link control: with LEV_RIG_LINK_WAIT=0 the case fails"
fi
sleep 2.5
D="$WORK/late-two"
if late_link_case "$D" 4 two && grep -qxF "$LINK_NAME_B" "$D/at-start" &&
    [ "$(rc_of "$D")" = 0 ] && plain_started "$D"; then
    ok "waits_for_late_link: two boards back after ~2 s are both there at start"
else
    bad "waits_for_late_link: two boards back after ~2 s are both there at start"
    show "$D/rc" "$D/calls" "$D/at-start" "$D/out"
fi
echo "        two boards: hand-back after $(handback_s "$D") s"
sleep 2.5
# One deadline, not one per board: two links that never come back, a wait of
# 4 s. One deadline hands back after about 4 s, a wait per board after 8.
D="$WORK/never-two"
bench "$D" "$D/ttyACM0" two
(
    export_env "$D"
    export STUB_CELL_MODE=vanish LEV_RIG_LINK_WAIT=4
    run_case "$D" 30 port-ok lsof-real
)
t="$(handback_s "$D")"
if start_last "$D" && [ "$t" != none ] && awk -v t="$t" 'BEGIN { exit !(t >= 3.9 && t < 8) }' &&
    grep -qF 'board-a NOT back' "$D/out" && grep -qF 'board-b NOT back' "$D/out"; then
    ok "waits_for_late_link: two missing boards share one deadline (${t} s < 2 x 4 s)"
else
    bad "waits_for_late_link: two missing boards share one deadline (${t} s < 2 x 4 s)"
    show "$D/rc" "$D/calls" "$D/out"
fi

# --- bad_link_wait_is_bounded -------------------------------------------------
for val in 30s 99999999999999999999 -1 601; do
    D="$WORK/badwait-${val:0:6}"
    bench "$D" "$D/ttyACM0"
    (
        export_env "$D"
        export LEV_RIG_LINK_WAIT="$val"
        run_case "$D" 20 port-ok lsof-real
    )
    if refused "$D" && [ ! -s "$D/calls" ] && grep -qF "LEV_RIG_LINK_WAIT=$val" "$D/out"; then
        ok "bad_link_wait_is_bounded ($val): refused before stop, named"
    else
        bad "bad_link_wait_is_bounded ($val): refused before stop, named"
        show "$D/rc" "$D/calls" "$D/out"
    fi
    echo "        $val: rc=$(rc_of "$D") $(grep -m1 -F LEV_RIG_LINK_WAIT "$D/out")"
done

# --- lost_board_list_is_not_all_back ------------------------------------------
D="$WORK/lostlist"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export STUB_CELL_MODE=vanish-and-lose-list
    run_case "$D" 30 port-ok lsof-real
)
if start_last "$D" && ! plain_started "$D" && grep -qF 'board-a NOT back' "$D/out"; then
    ok "lost_board_list_is_not_all_back: board-a named NOT back, start recorded"
else
    bad "lost_board_list_is_not_all_back: board-a named NOT back, start recorded"
    show "$D/rc" "$D/calls" "$D/out"
fi
echo "        calls: $(calls_of "$D") log: $(grep -m1 -F 'NOT' "$D/out")"

# --- holder_check_with_lost_list ----------------------------------------------
D="$WORK/holdlost"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export STUB_STOP_RM_TOML=1
    h="$(hold "$D/ttyACM0")"
    echo "$h" >"$D/holder.pid"
    run_case "$D" 30 port-ok lsof-real
)
h="$(cat "$D/holder.pid")"
if no_cell "$D" && start_last "$D" && refused "$D" && grep -qF "pid $h" "$D/out" &&
    marked "$h" && [ -z "$(foreign_kills "$D")" ]; then
    ok "holder_check_with_lost_list: holder named, no cell, start recorded"
else
    bad "holder_check_with_lost_list: holder named, no cell, start recorded"
    show "$D/rc" "$D/calls" "$D/kills" "$D/out"
fi
echo "        calls: $(calls_of "$D") refusal: $(grep -m1 -F "pid $h" "$D/out")"

# --- lsof_absent_refuses ------------------------------------------------------
D="$WORK/nolsof"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export PATH="$WORK/kill-bin:$NOLSOF"
    run_case "$D" 30 port-ok lsof-real
)
if no_cell "$D" && refused "$D" && grep -qF 'lsof' "$D/out"; then
    ok "lsof_absent_refuses: without lsof the cell does not run"
else
    bad "lsof_absent_refuses: without lsof the cell does not run"
    show "$D/rc" "$D/calls" "$D/out"
fi
echo "        rc=$(rc_of "$D") $(grep -m1 -F lsof "$D/out")"

# --- link_retargeted_to_file_refused ------------------------------------------
D="$WORK/retarget"
bench "$D" "$D/ttyACM0"
: >"$D/plain-file"
(
    export_env "$D"
    export STUB_RETARGET_LINK="$D/by-id/$LINK_NAME_A" STUB_RETARGET_TO="$D/plain-file"
    run_case "$D" 30 port-ok lsof-record
)
if no_cell "$D" && refused "$D" && [ ! -s "$D/lsof-calls" ] && start_last "$D" &&
    grep -qF 'not a /dev/ttyACM or /dev/ttyUSB character device' "$D/out"; then
    ok "link_retargeted_to_file_refused: refused after stop, lsof not called"
else
    bad "link_retargeted_to_file_refused: refused after stop, lsof not called"
    show "$D/rc" "$D/calls" "$D/lsof-calls" "$D/out"
fi
echo "        lsof calls: $( (wc -l <"$D/lsof-calls") 2>/dev/null || echo 0) $(grep -m1 -F 'character device' "$D/out")"

# --- nested_hold_kept ---------------------------------------------------------
# A caller (tier3-run.sh, a multi-cell window) holds the readers: STOP-board-a
# names it and it lives. rig-cell must leave that STOP file as it is (the
# real `stop --by` would write rig-cell over it), lift nothing after the
# cell, and name the outer holder.
D="$WORK/nested"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    h="$(hold "")"
    echo "$h" >"$D/holder.pid"
    printf 'by=holder-%s pid=%s\n' "$MARK" "$h" >"$D/STOP-board-a"
    run_case "$D" 30 port-ok lsof-trace
)
h="$(cat "$D/holder.pid")"
if [ "$(cat "$D/STOP-board-a" 2>/dev/null)" = "by=holder-$MARK pid=$h" ] &&
    ! grep -qE '^stop --by rig-cell ' "$D/calls" && ! grep -qE '^start ' "$D/calls" &&
    grep -qF "holder-$MARK pid=$h" "$D/out" && ! grep -qF 'readers started' "$D/out" &&
    marked "$h"; then
    ok "nested_hold_kept: another holder's STOP stays, the log names that holder"
else
    bad "nested_hold_kept: another holder's STOP stays, the log names that holder"
    show "$D/rc" "$D/calls" "$D/STOP-board-a" "$D/out"
fi
# Under the foreign hold the holder check still runs before the cell: lsof
# was asked about board-a's link, and the cell is recorded.
if grep -qF -- "-- $D/by-id/$LINK_NAME_A" "$D/lsof-calls" 2>/dev/null &&
    grep -qx "cell $D/snap/hardware/stub_cell.toml" "$D/calls"; then
    ok "nested_hold_kept: the holder check runs under the foreign hold, then the cell"
else
    bad "nested_hold_kept: the holder check runs under the foreign hold, then the cell"
    show "$D/rc" "$D/calls" "$D/lsof-calls" "$D/out"
fi
echo "        calls: $(tr '\n' ';' <"$D/calls") STOP: $(cat "$D/STOP-board-a" 2>/dev/null) lsof: $(tr '\n' ';' <"$D/lsof-calls" 2>/dev/null) log: $(grep -m1 -F "holder-$MARK" "$D/out")"

# --- dead_holder_is_not_foreign, no_holder_is_not_foreign ---------------------
# STOP-board-a is left behind by a holder that is gone, or names no holder.
# `status` says so in the real tool's words; neither is a living holder, so
# rig-cell takes the readers itself: stop --by rig-cell, the cell, start
# --by rig-cell, and a plain "readers started".
# Args: $1 = case name, $2 = case dir
not_foreign_case() {
    local name="$1" d="$2"
    if [ "$(calls_of "$d")" = "stop cell start " ] &&
        grep -qE '^stop --by rig-cell [0-9]+$' "$d/calls" && grep -qE '^start --by rig-cell [0-9]+$' "$d/calls" &&
        [ "$(rc_of "$d")" = 0 ] && plain_started "$d" &&
        ! grep -qF 'readers held by another holder' "$d/out"; then
        ok "$name: stop --by rig-cell, the cell, start --by rig-cell, readers started"
    else
        bad "$name: stop --by rig-cell, the cell, start --by rig-cell, readers started"
        show "$d/rc" "$d/calls" "$d/status-calls" "$d/out"
    fi
    echo "        calls: $(tr '\n' ';' <"$d/calls") log: $(grep -m1 -E 'held by|readers (stopped|started)' "$d/out")"
}
D="$WORK/deadholder"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    # A pid that has exited: the child is reaped before the STOP file names it.
    bash -c 'exit 0' &
    gone=$!
    wait "$gone"
    printf 'by=holder-%s pid=%s\n' "$MARK" "$gone" >"$D/STOP-board-a"
    "$LEV_RIG_READERS" status >"$D/status-seen" 2>&1
    run_case "$D" 30 port-ok lsof-real
)
grep -qF 'STOPPED: its holder' "$D/status-seen" ||
    bad "dead_holder_is_not_foreign: the stub's status must print the gone-holder line"
not_foreign_case dead_holder_is_not_foreign "$D"
echo "        status: $(head -1 "$D/status-seen")"
D="$WORK/noholder"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    : >"$D/STOP-board-a"
    "$LEV_RIG_READERS" status >"$D/status-seen" 2>&1
    run_case "$D" 30 port-ok lsof-real
)
grep -qxF 'board-a: stopped by STOP-board-a 3 s ago' "$D/status-seen" ||
    bad "no_holder_is_not_foreign: the stub's status must print the holderless line"
not_foreign_case no_holder_is_not_foreign "$D"
echo "        status: $(head -1 "$D/status-seen")"

# --- status_failure_refuses ---------------------------------------------------
# `status` cannot be read (rc 64, a usage line): rig-cell has stopped nothing
# yet and must stop nothing, run no cell and start nothing.
D="$WORK/statusfail"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export STUB_STATUS_RC=64
    run_case "$D" 30 port-ok lsof-real
)
if refused "$D" && [ ! -s "$D/calls" ] && grep -qF 'STOP: rig-readers status rc=64' "$D/out"; then
    ok "status_failure_refuses: status rc 64 refuses, no stop, no cell, no start"
else
    bad "status_failure_refuses: status rc 64 refuses, no stop, no cell, no start"
    show "$D/rc" "$D/calls" "$D/out"
fi
echo "        rc=$(rc_of "$D") $(grep -m1 -F 'rig-readers status rc' "$D/out")"

# --- start_silent_names_every_board -------------------------------------------
# `start` prints nothing and returns 0 while every link is there, as the real
# tool does when rig.toml is gone: no board is known to have a reader.
D="$WORK/silent"
bench "$D" "$D/ttyACM0" two
(
    export_env "$D"
    export STUB_START_SILENT=1
    run_case "$D" 30 port-ok lsof-real
)
if start_last "$D" && ! plain_started "$D" &&
    grep -qF 'board board-a NOT started' "$D/out" && grep -qF 'board board-b NOT started' "$D/out"; then
    ok "start_silent_names_every_board: a silent start names each board as not started"
else
    bad "start_silent_names_every_board: a silent start names each board as not started"
    show "$D/rc" "$D/calls" "$D/out"
fi
echo "        log: $(grep -F 'NOT started' "$D/out" | tr '\n' ';')"

# --- a failing lookup and a missing rig-readers (beyond the order's list) ----
D="$WORK/lsoffail"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    run_case "$D" 30 port-ok lsof-fail
)
if no_cell "$D" && refused "$D" && start_last "$D" && grep -qF 'holder lookup failed' "$D/out"; then
    ok "lsof_fail_realistic_stays_refused: a failing lsof lookup is not read as 'no holder': no cell, start recorded"
else
    bad "lsof_fail_realistic_stays_refused: a failing lsof lookup is not read as 'no holder': no cell, start recorded"
    show "$D/rc" "$D/calls" "$D/out"
fi
D="$WORK/noreaders"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export LEV_RIG_READERS="$D/no-such-rig-readers"
    run_case "$D" 30 port-ok lsof-real
)
if no_cell "$D" && refused "$D" && grep -qF "rig-readers missing or not executable: $D/no-such-rig-readers" "$D/out"; then
    ok "a missing rig-readers refuses the cell with a named message"
else
    bad "a missing rig-readers refuses the cell with a named message"
    show "$D/rc" "$D/calls" "$D/out"
fi

# --- c1_foreign_holder_refused ------------------------------------------------
D="$WORK/c1"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    h="$(hold "$D/ttyACM0")"
    echo "$h" >"$D/holder.pid"
    run_case "$D" 30 port-ok lsof-real
)
h="$(cat "$D/holder.pid")"
if no_cell "$D" && refused "$D" && grep -qF "pid $h" "$D/out" && grep -qF "holder-$MARK" "$D/out" &&
    marked "$h" && [ -z "$(foreign_kills "$D")" ]; then
    ok "c1_foreign_holder_refused: holder named and alive, no cell"
else
    bad "c1_foreign_holder_refused: holder named and alive, no cell"
    show "$D/rc" "$D/calls" "$D/kills" "$D/out"
fi
echo "        holder alive=$(marked "$h" && echo yes || echo no) $(grep -m1 -F "pid $h" "$D/out")"

# --- c2_link_to_devnull_refused -----------------------------------------------
for kind in devnull regular; do
    D="$WORK/c2-$kind"
    if [ "$kind" = devnull ]; then target=/dev/null; else target="$D/plain-file"; fi
    bench "$D" "$target"
    : >"$D/plain-file"
    (
        export_env "$D"
        run_case "$D" 30 port-real lsof-record
    )
    if grep -qF 'not a /dev/ttyACM or /dev/ttyUSB character device' "$D/out" &&
        [ -z "$(foreign_kills "$D")" ] && [ ! -s "$D/lsof-calls" ] && [ ! -s "$D/calls" ] &&
        refused "$D"; then
        ok "c2_link_to_devnull_refused ($kind): refused, nothing signalled or looked up"
    else
        bad "c2_link_to_devnull_refused ($kind): refused, nothing signalled or looked up"
        show "$D/rc" "$D/calls" "$D/kills" "$D/lsof-calls" "$D/out"
    fi
    echo "        $kind: rc=$(rc_of "$D") $(grep -m1 -F 'character device' "$D/out")"
done

# --- c3_one_term_hands_back ---------------------------------------------------
D="$WORK/c3"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    export STUB_CELL_MODE=hang
    child "$D" port-ok lsof-real stub_cell
    for _ in $(seq 1 100); do
        [ -s "$D/cell.pid" ] && break
        sleep 0.1
    done
    marked "$CHILD" && builtin kill -TERM "$CHILD"
    await_child 20
    echo "$AWAITED" >"$D/rc"
    cpid="$(cat "$D/cell.pid" 2>/dev/null)"
    [ -n "$cpid" ] && marked "$cpid" && builtin kill -KILL "$cpid" 2>/dev/null
)
if [ "$(calls_of "$D")" = "stop cell start " ] && [ -z "$(foreign_kills "$D")" ]; then
    ok "c3_one_term_hands_back: one SIGTERM mid-cell still ends in start"
else
    bad "c3_one_term_hands_back: one SIGTERM mid-cell still ends in start"
    show "$D/rc" "$D/calls" "$D/kills" "$D/out"
fi

# --- c4_normal_cell -----------------------------------------------------------
D="$WORK/c4"
bench "$D" "$D/ttyACM0"
(
    export_env "$D"
    run_case "$D" 30 port-ok lsof-real
)
if [ "$(rc_of "$D")" = 0 ] && grep -qx "cell $D/snap/hardware/stub_cell.toml" "$D/calls" &&
    [ -z "$(foreign_kills "$D")" ] && [ ! -e "$D/old-reader" ]; then
    ok "c4_normal_cell: the cell runs, nothing foreign is signalled"
else
    bad "c4_normal_cell: the cell runs, nothing foreign is signalled"
    show "$D/rc" "$D/kills" "$D/out"
fi
if grep -qE '^stop --by rig-cell [0-9]+$' "$D/calls" && grep -qE '^start --by rig-cell [0-9]+$' "$D/calls" &&
    [ "$(calls_of "$D")" = "stop cell start " ] && plain_started "$D"; then
    ok "c4_normal_cell: stop --by rig-cell before the cell, start --by rig-cell after"
else
    bad "c4_normal_cell: stop --by rig-cell before the cell, start --by rig-cell after"
    show "$D/calls" "$D/out"
fi
echo "        calls: $(tr '\n' ';' <"$D/calls")"

printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
