#!/usr/bin/env bash
# shellcheck disable=SC2030,SC2031  # each case sets its environment in its own subshell on purpose
# Fixture test for scripts/rig-cell.sh and the boards' readers (LV-1421,
# LV-1483).
#
# rig-cell hands the bench's LNode debug ports over to its cell and back
# through the one reader system, `rig-readers stop` before and `rig-readers
# start` after, and it ends no process it did not start itself. On
# 2026-12-09 an earlier version of this test gave rig-cell a by-id link to
# /dev/null; rig-cell ran `lsof -t` on it and sent SIGTERM to every process
# that had /dev/null open, the pass that ran the test among them. The cases:
#
#   C1  a foreign holder of a debug port is named with pid and command line,
#       the cell does not run, and the holder is still alive afterwards;
#   C2  a by-id link that does not resolve to a ttyACM/ttyUSB character
#       device (/dev/null, a regular file) is refused with a message, and
#       nothing is signalled;
#   C3  an abort (SIGTERM) in the middle of the cell still runs `rig-readers
#       start`, and the holder list is the same before and after;
#   C4  a normal cell calls `rig-readers stop`, the cell, `rig-readers start`;
#   C5  a missing rig-readers refuses the cell with a named message;
#   C6  an executor that ignores SIGTERM, and a second SIGTERM one second
#       after the first: the executor is named as still running after the
#       10 s wait, and `rig-readers start` still runs;
#   C7  a board's link that returns about two seconds after the cell is
#       present when `rig-readers start` runs; the control cuts the wait to
#       zero and must fail;
#   C8  a board whose link never returns (here: absent from the start) is
#       named NOT back, and no plain `readers started` is logged;
#   C9  `rig-readers start` inherits no descriptor above 2: with a reader
#       left running by `start`, the bench lock and a caller's lock on fd 9
#       are free once rig-cell has ended; the control without the closer
#       must fail;
#   C10 without lsof on PATH, or with an lsof that fails, the cell does
#       not run;
#   C11 a link that `rig-readers stop` retargets to a regular file not
#       named like a port is refused, and lsof is not called on it.
#
# Safety, binding for every case here:
#   - rig-cell runs in a child bash that sources it and replaces `kill` by a
#     recorder. The recorder forwards a real signal only to the executor stub
#     of the cell (its command line carries this run's marker), which is the
#     one process rig-cell itself starts; `kill -0` probes pass through;
#     every other call is only written down.
#   - lsof runs only against files in the test directory: the ports are
#     regular files there, and in C2, where the link points at /dev/null,
#     `lsof` is replaced by a recorder (the version before LV-1483 called it
#     there).
#   - every process this test signals was started by it, under setsid, and
#     is checked by its command line before the signal.
#
# rig-cell accepts only character devices as ports. The fixture's ports are
# regular files, so the cases that need a valid port replace the one
# predicate rig_is_chardev in the child; C2 keeps the real one.
#
# Usage: bash scripts/test-rig-cell.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
RIG_CELL="$SCRIPT_DIR/rig-cell.sh"

WORK="$(mktemp -d)"
MARK="rigcelltest$$x$RANDOM"
: >"$WORK/started"

# Every pid this test starts is written down here, from any subshell.
started() { printf '%s\n' "$1" >>"$WORK/started"; }

# Ends only what this test started, each pid checked by its marker first.
cleanup() {
    local pid
    while read -r pid; do
        if [ -n "$pid" ] && grep -qF "$MARK" "/proc/$pid/cmdline" 2>/dev/null; then
            kill -KILL "$pid" 2>/dev/null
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

# A pid whose command line carries the marker, or nothing.
marked() { grep -qF "$MARK" "/proc/$1/cmdline" 2>/dev/null; }

# The pids holding any of <file...> (files of this test only) open, sorted,
# on one line.
holders_of() { lsof -w -t -- "$@" 2>/dev/null | sort -un | tr '\n' ' '; }

# One LNode and an RNode; the RNode is never a port of the cell.
cat >"$WORK/rig.toml" <<'EOF'
[devices.board-a]
firmware = "lnode"
serial = "AAAA000000000001"

[devices.some-rnode]
firmware = "rnode"
serial = "5896000022"
EOF

# The rig-readers stub: records its argv. On `start` it also lists the by-id
# directory as it is at that moment (C7), and with STUB_LEAVE_READER it
# leaves a marked process running with its output detached, as the real one
# leaves its readers (C9). On `stop`, STUB_RETARGET_LINK is pointed at
# STUB_RETARGET_TO (C11).
cat >"$WORK/rig-readers" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$STUB_CALLS"
case "${1:-}" in
start)
    ls "$LEV_RIG_BY_ID" >"${STUB_CALLS%/*}/at-start" 2>/dev/null
    if [ -n "${STUB_LEAVE_READER:-}" ]; then
        # shellcheck disable=SC2016  # expanded by the reader, not here
        bash -c 'exec -a "reader-$1" sleep 60' "reader-$STUB_MARK" "$STUB_MARK" \
            </dev/null >/dev/null 2>&1 &
        printf '%s\n' "$!" >>"$STUB_STARTED"
    fi
    ;;
stop)
    if [ -n "${STUB_RETARGET_LINK:-}" ]; then
        ln -sfn "$STUB_RETARGET_TO" "$STUB_RETARGET_LINK"
    fi
    ;;
esac
exit 0
EOF
chmod +x "$WORK/rig-readers"

# A process this test owns that holds <file> open until it is ended. Its
# command line carries the marker. Prints its pid.
# Args: $1 = file to hold
hold() {
    # shellcheck disable=SC2016  # expanded by the holder, not here
    setsid bash -c 'exec 3<>"$1"; exec -a "holder-$2" sleep 60' \
        "holder-$MARK" "$1" "$MARK" </dev/null >/dev/null 2>&1 &
    local pid=$!
    started "$pid"
    for _ in $(seq 1 50); do
        grep -qF "holder-$MARK" "/proc/$pid/cmdline" 2>/dev/null &&
            [ -n "$(holders_of "$1")" ] && break
        sleep 0.1
    done
    printf '%s\n' "$pid"
}

# The bench for one case in <dir>: a by-id link for board-a pointing at
# <target>, the executor stub, the proof. The executor stub records its cell
# and, in hang mode, writes its pid and becomes a marked sleep.
# Args: $1 = case dir, $2 = link target
bench() {
    local dir="$1" target="$2"
    mkdir -p "$dir/by-id" "$dir/rig-run" "$dir/ci" "$dir/state" "$dir/snap/hardware"
    : >"$dir/calls"
    : >"$dir/kills"
    ln -s "$target" "$dir/by-id/usb-leviculum_leviculum_T114_AAAA000000000001-if00"
    cat >"$dir/snap/periculum-bin" <<EOF
#!/usr/bin/env bash
printf 'cell %s\n' "\${*: -1}" >>"$dir/calls"
case "\${STUB_CELL_MODE:-}" in
hang)
    echo \$\$ >"$dir/cell.pid"
    exec -a "cell-$MARK" sleep 30
    ;;
deaf)
    trap '' TERM
    echo \$\$ >"$dir/cell.pid"
    exec -a "cell-$MARK" sleep 30
    ;;
reset)
    # The board resets: its link goes, and comes back two seconds later.
    rm -f "$dir/by-id/usb-leviculum_leviculum_T114_AAAA000000000001-if00"
    (
        sleep 2
        [ -d "$dir/by-id" ] && ln -s "$target" "$dir/by-id/usb-leviculum_leviculum_T114_AAAA000000000001-if00"
    ) </dev/null >/dev/null 2>&1 &
    ;;
esac
echo "VERDICT stub_cell GREEN"
EOF
    chmod +x "$dir/snap/periculum-bin"
    printf 'abcdef\n' >"$dir/proof"
}

# The child that runs rig-cell: sources it, replaces `kill` by the recorder
# (and, per case, rig_is_chardev and lsof), and runs rig_cell_main. $0 of the
# child carries the marker, so the test can verify the pid it signals.
# Args: $1 = case dir, $2 = "port-ok" or "port-real", $3 = "lsof-real",
# "lsof-fail" or "lsof-fake:<pid>", rest = cells
child() {
    local dir="$1" port="$2" lsofmode="$3"
    shift 3
    # shellcheck disable=SC2016  # expanded by the child, not here
    setsid bash -c '
        dir="$1" port="$2" lsofmode="$3" mark="$4"
        shift 4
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
            rig_is_chardev() { [ -f "$1" ]; }
        fi
        case "$lsofmode" in
        lsof-fail)
            lsof() {
                printf "%s\n" "$*" >>"$dir/lsof-calls"
                echo "lsof: WARNING: cannot read /proc" >&2
                return 1
            }
            ;;
        lsof-fake:*)
            lsof() {
                printf "%s\n" "$*" >>"$dir/lsof-calls"
                printf "%s\n" "${lsofmode#lsof-fake:}"
            }
            ;;
        esac
        rig_cell_main "$@"
    ' "runner-$MARK" "$dir" "$port" "$lsofmode" "$MARK" "$@" \
        </dev/null >"$dir/out" 2>&1 &
    CHILD=$!
    started "$CHILD"
}

# Environment of every child.
export_env() {
    local dir="$1"
    # shellcheck disable=SC2030,SC2031  # scoped to the case subshell on purpose
    export RIG_CELL_UNDER_TEST="$RIG_CELL" \
        LEV_RIG_RUN="$dir/rig-run" LEV_RIG_TOML="$WORK/rig.toml" \
        LEV_RIG_BY_ID="$dir/by-id" LEV_RIG_LOG_DIR="$dir/ci" \
        LEV_RIG_RUNLOG="$dir/runner.log" LEV_RIG_STATE="$dir/state" \
        LEV_RIG_SNAPSHOT="$dir/snap" LEV_RIG_PERICULUM_SHA=stub \
        LEV_RIG_PROOF="$dir/proof" LEV_RIG_READERS="$WORK/rig-readers" \
        LEV_RIG_LINK_WAIT=4 STUB_CALLS="$dir/calls" STUB_MARK="$MARK" \
        STUB_STARTED="$WORK/started" HOME="$dir"
}

# True while <pid> exists and is not a zombie. Not `marked`: right after the
# fork the child still carries this test's command line, so a marker check
# would call it gone before it has started.
# Args: $1 = pid
alive() {
    local st
    st="$(cat "/proc/$1/stat" 2>/dev/null)" || return 1
    st="${st##*) }"
    [ "${st%% *}" != Z ]
}

# Waits up to <s> seconds for the child to end and sets AWAITED to its rc, or
# to "running". Called in the shell that started the child, never in $(...):
# only the parent can collect the rc.
# Args: $1 = seconds
await_child() {
    local i
    for ((i = 0; i < $1 * 10; i++)); do
        alive "$CHILD" || break
        sleep 0.1
    done
    if alive "$CHILD"; then
        AWAITED=running
        return
    fi
    wait "$CHILD" 2>/dev/null
    AWAITED=$?
}

# The kill calls of a case that are neither a `kill -0` probe nor aimed at the
# cell's own executor process.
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

# --- C1: a foreign holder is named, the cell does not run -------------------
C1="$WORK/c1"
bench "$C1" "$C1/ttyACM0"
: >"$C1/ttyACM0"
(
    export_env "$C1"
    HOLDER="$(hold "$C1/ttyACM0")"
    echo "$HOLDER" >"$C1/holder.pid"
    child "$C1" port-ok lsof-real stub_cell
    await_child 60
    echo "$AWAITED" >"$C1/rc"
)
holder="$(cat "$C1/holder.pid")"
if ! grep -q '^cell ' "$C1/calls" &&
    grep -qF "pid $holder" "$C1/out" && grep -qF "holder-$MARK" "$C1/out" &&
    marked "$holder" && [ "$(cat "$C1/rc")" != 0 ] && [ "$(cat "$C1/rc")" != running ]; then
    ok "C1: a foreign holder is named, the cell did not run, the holder lives"
else
    bad "C1: a foreign holder is named, the cell did not run, the holder lives"
    show "$C1/rc" "$C1/calls" "$C1/kills" "$C1/out"
fi
echo "        C1 holder pid=$holder alive=$(marked "$holder" && echo yes || echo no) rc=$(cat "$C1/rc")"
echo "        C1 kill calls on foreign pids: $(foreign_kills "$C1" | tr '\n' ';')"
echo "        C1 refusal: $(grep -m1 -F "pid $holder" "$C1/out")"

# --- C2: a link that is not a ttyACM/ttyUSB device is refused ---------------
for kind in devnull regular; do
    C2="$WORK/c2-$kind"
    if [ "$kind" = devnull ]; then
        target=/dev/null
    else
        target="$C2/plain-file"
    fi
    bench "$C2" "$target"
    : >"$C2/plain-file"
    (
        export_env "$C2"
        # The pid that a lookup of /dev/null would return; this test's own,
        # so even a forwarded kill could reach nothing else.
        BYSTANDER="$(hold "$C2/bystander")"
        echo "$BYSTANDER" >"$C2/bystander.pid"
        child "$C2" port-real "lsof-fake:$BYSTANDER" stub_cell
        await_child 20
    echo "$AWAITED" >"$C2/rc"
    )
    nkill="$(foreign_kills "$C2" | wc -l)"
    if grep -qiE 'not a ttyACM/ttyUSB character device' "$C2/out" &&
        [ "$nkill" -eq 0 ] && [ ! -s "$C2/lsof-calls" ] && [ ! -s "$C2/calls" ] &&
        [ "$(cat "$C2/rc")" != 0 ] && [ "$(cat "$C2/rc")" != running ]; then
        ok "C2 ($kind): the link is refused with a message, nothing is signalled"
    else
        bad "C2 ($kind): the link is refused with a message, nothing is signalled"
        show "$C2/rc" "$C2/calls" "$C2/kills" "$C2/lsof-calls" "$C2/out"
    fi
    echo "        C2 ($kind) rc=$(cat "$C2/rc") kill calls=$nkill lsof calls=$( (wc -l <"$C2/lsof-calls") 2>/dev/null || echo 0)"
    echo "        C2 ($kind) refusal: $(grep -m1 -i 'ttyACM' "$C2/out")"
done

# --- C3: an abort mid-cell still runs rig-readers start ---------------------
C3="$WORK/c3"
bench "$C3" "$C3/ttyACM0"
: >"$C3/ttyACM0"
holders_now() { holders_of "$C3/ttyACM0" "$C3/bystander"; }
(
    export_env "$C3"
    export STUB_CELL_MODE=hang
    BYSTANDER="$(hold "$C3/bystander")"
    echo "$BYSTANDER" >"$C3/bystander.pid"
    holders_now >"$C3/holders-before"
    child "$C3" port-ok lsof-real stub_cell
    for _ in $(seq 1 100); do
        [ -s "$C3/cell.pid" ] && break
        sleep 0.1
    done
    if marked "$CHILD"; then
        builtin kill -TERM "$CHILD"
    else
        echo "the rig-cell child was not running at the abort" >"$C3/late"
    fi
    await_child 10
    rc="$AWAITED"
    echo "$rc" >"$C3/rc"
    cpid="$(cat "$C3/cell.pid" 2>/dev/null)"
    if [ -n "$cpid" ] && marked "$cpid"; then
        echo "the cell's process $cpid outlived the abort" >>"$C3/late"
        builtin kill -KILL "$cpid" 2>/dev/null
    fi
    if [ "$rc" = running ]; then
        echo "rig-cell still running 10 s after SIGTERM" >>"$C3/late"
        builtin kill -KILL "$CHILD" 2>/dev/null
        wait "$CHILD" 2>/dev/null
    fi
    holders_now >"$C3/holders-after"
)
if [ "$(head -1 "$C3/calls" | cut -d' ' -f1)" = stop ] &&
    [ "$(tail -1 "$C3/calls")" = start ] && [ ! -e "$C3/late" ] &&
    cmp -s "$C3/holders-before" "$C3/holders-after" &&
    [ -z "$(foreign_kills "$C3")" ]; then
    ok "C3: an abort mid-cell still runs rig-readers start, holders unchanged"
else
    bad "C3: an abort mid-cell still runs rig-readers start, holders unchanged"
    show "$C3/late" "$C3/kills" "$C3/out"
fi
echo "        C3 recorded calls: $(tr '\n' ';' <"$C3/calls")"
echo "        C3 holders before: $(cat "$C3/holders-before") after: $(cat "$C3/holders-after")"

# --- C4: a normal cell -------------------------------------------------------
C4="$WORK/c4"
bench "$C4" "$C4/ttyACM0"
: >"$C4/ttyACM0"
(
    export_env "$C4"
    child "$C4" port-ok lsof-real stub_cell
    await_child 60
    echo "$AWAITED" >"$C4/rc"
)
if [ "$(cut -d' ' -f1 "$C4/calls" | tr '\n' ' ')" = "stop cell start " ] &&
    grep -qx "cell $C4/snap/hardware/stub_cell.toml" "$C4/calls" &&
    [ "$(cat "$C4/rc")" = 0 ] && [ -z "$(foreign_kills "$C4")" ]; then
    ok "C4: a cell calls rig-readers stop before it and start after it"
else
    bad "C4: a cell calls rig-readers stop before it and start after it"
    show "$C4/rc" "$C4/kills" "$C4/out"
fi
echo "        C4 rc=$(cat "$C4/rc") recorded calls: $(tr '\n' ';' <"$C4/calls")"

# --- C5: no rig-readers, no cell ---------------------------------------------
C5="$WORK/c5"
bench "$C5" "$C5/ttyACM0"
: >"$C5/ttyACM0"
(
    export_env "$C5"
    export LEV_RIG_READERS="$C5/no-such-rig-readers"
    child "$C5" port-ok lsof-real stub_cell
    await_child 60
    echo "$AWAITED" >"$C5/rc"
)
if grep -qF "rig-readers missing: $C5/no-such-rig-readers" "$C5/out" &&
    ! grep -q '^cell ' "$C5/calls" && [ "$(cat "$C5/rc")" != 0 ] &&
    [ "$(cat "$C5/rc")" != running ]; then
    ok "C5: a missing rig-readers refuses the cell with a named message"
else
    bad "C5: a missing rig-readers refuses the cell with a named message"
    show "$C5/rc" "$C5/calls" "$C5/out"
fi
echo "        C5 rc=$(cat "$C5/rc") refusal: $(grep -m1 -F 'rig-readers' "$C5/out")"

# --- C6: an executor deaf to SIGTERM, and a second SIGTERM ------------------
C6="$WORK/c6"
bench "$C6" "$C6/ttyACM0"
: >"$C6/ttyACM0"
(
    export_env "$C6"
    export STUB_CELL_MODE=deaf
    child "$C6" port-ok lsof-real stub_cell
    for _ in $(seq 1 100); do
        [ -s "$C6/cell.pid" ] && break
        sleep 0.1
    done
    for n in 1 2; do
        if marked "$CHILD"; then
            builtin kill -TERM "$CHILD"
        else
            echo "the rig-cell child was not running at TERM $n" >>"$C6/late"
        fi
        [ "$n" = 1 ] && sleep 1
    done
    await_child 30
    echo "$AWAITED" >"$C6/rc"
    if [ "$AWAITED" = running ]; then
        echo "rig-cell still running 30 s after the TERMs" >>"$C6/late"
        builtin kill -KILL "$CHILD" 2>/dev/null
        wait "$CHILD" 2>/dev/null
    fi
    cpid="$(cat "$C6/cell.pid" 2>/dev/null)"
    if [ -n "$cpid" ] && marked "$cpid"; then
        builtin kill -KILL "$cpid" 2>/dev/null
    fi
)
c6pid="$(cat "$C6/cell.pid" 2>/dev/null)"
if [ "$(tail -1 "$C6/calls")" = start ] && [ ! -e "$C6/late" ]; then
    ok "C6: a second SIGTERM in the exit handler still runs rig-readers start"
else
    bad "C6: a second SIGTERM in the exit handler still runs rig-readers start"
    show "$C6/late" "$C6/calls" "$C6/out"
fi
if [ -n "$c6pid" ] && grep -qE "executor pid $c6pid .*still running" "$C6/out"; then
    ok "C6: an executor alive after the 10 s wait is named as still running"
else
    bad "C6: an executor alive after the 10 s wait is named as still running"
    show "$C6/out"
fi
echo "        C6 rc=$(cat "$C6/rc") recorded calls: $(tr '\n' ';' <"$C6/calls")"
echo "        C6 named: $(grep -m1 -F 'still running' "$C6/out")"

# Claim C7 against <script> with <wait> seconds: board-a resets in the cell,
# its link is back two seconds later, and is there when start runs.
# Args: $1 = script, $2 = case dir, $3 = wait
late_link_case() {
    local script="$1" dir="$2" wait="$3"
    bench "$dir" "$dir/ttyACM0"
    : >"$dir/ttyACM0"
    (
        export_env "$dir"
        export RIG_CELL_UNDER_TEST="$script" STUB_CELL_MODE=reset \
            LEV_RIG_LINK_WAIT="$wait"
        child "$dir" port-ok lsof-real stub_cell
        await_child 30
        echo "$AWAITED" >"$dir/rc"
    )
    [ "$(cat "$dir/rc")" = 0 ] &&
        grep -qF usb-leviculum_leviculum_T114_AAAA000000000001-if00 "$dir/at-start" &&
        grep -qE 'board board-a link back after [1-4] s' "$dir/out"
}

# --- C7: a late link is waited for -------------------------------------------
C7="$WORK/c7"
if late_link_case "$RIG_CELL" "$C7" 10; then
    ok "C7: a link back two seconds after the cell is there when start runs"
else
    bad "C7: a link back two seconds after the cell is there when start runs"
    show "$C7/rc" "$C7/calls" "$C7/at-start" "$C7/out"
fi
echo "        C7 at start: $(tr '\n' ' ' <"$C7/at-start" 2>/dev/null) log: $(grep -m1 -F 'board-a' "$C7/out")"
if late_link_case "$RIG_CELL" "$WORK/c7-control" 0; then
    bad "C7 control: with the wait cut to zero the late-link case must fail"
else
    ok "C7 control: with the wait cut to zero the late-link case fails"
fi
echo "        C7 control at start: $(tr '\n' ' ' <"$WORK/c7-control/at-start" 2>/dev/null)"
# Let the control's late link land before its directory is removed.
sleep 2

# --- C8: a link that never returns is named ----------------------------------
C8="$WORK/c8"
bench "$C8" "$C8/ttyACM0"
: >"$C8/ttyACM0"
cat >"$C8/rig.toml" <<'EOF'
[devices.board-a]
firmware = "lnode"
serial = "AAAA000000000001"

[devices.board-gone]
firmware = "lnode"
serial = "BBBB000000000002"
EOF
(
    export_env "$C8"
    export LEV_RIG_TOML="$C8/rig.toml" LEV_RIG_LINK_WAIT=3
    child "$C8" port-ok lsof-real stub_cell
    await_child 30
    echo "$AWAITED" >"$C8/rc"
)
if grep -qF 'board board-gone NOT back: link missing after 3 s' "$C8/out" &&
    ! grep -qE 'readers started$' "$C8/out" &&
    grep -qE 'readers NOT all back.*board-gone' "$C8/out" &&
    [ "$(tail -1 "$C8/calls")" = start ]; then
    ok "C8: a link that never returns is named NOT back, no plain 'readers started'"
else
    bad "C8: a link that never returns is named NOT back, no plain 'readers started'"
    show "$C8/rc" "$C8/calls" "$C8/out"
fi
echo "        C8 named: $(grep -m1 -F 'board-gone' "$C8/out")"

# Claim C9 against <script>: a caller holds a flock on fd 9, start leaves a
# reader running; after rig-cell both locks are free.
# Args: $1 = script, $2 = case dir
fd_case() {
    local script="$1" dir="$2"
    bench "$dir" "$dir/ttyACM0"
    : >"$dir/ttyACM0"
    (
        export_env "$dir"
        export RIG_CELL_UNDER_TEST="$script" STUB_LEAVE_READER=1
        exec 9>"$dir/caller.lock"
        flock -n 9 || echo "caller lock not taken" >"$dir/late"
        child "$dir" port-ok lsof-real stub_cell
        exec 9>&-
        await_child 30
        echo "$AWAITED" >"$dir/rc"
    )
    : >"$dir/locks"
    flock -n "$dir/state/bench.lock" true || echo "bench.lock held" >>"$dir/locks"
    flock -n "$dir/caller.lock" true || echo "caller.lock held" >>"$dir/locks"
    [ "$(cat "$dir/rc")" = 0 ] && [ ! -e "$dir/late" ] && [ ! -s "$dir/locks" ] &&
        [ "$(tail -1 "$dir/calls")" = start ]
}

# --- C9: start inherits no lock ----------------------------------------------
C9="$WORK/c9"
if fd_case "$RIG_CELL" "$C9"; then
    ok "C9: after rig-cell, bench.lock and the caller's fd 9 lock are free"
else
    bad "C9: after rig-cell, bench.lock and the caller's fd 9 lock are free"
    show "$C9/rc" "$C9/late" "$C9/locks" "$C9/calls" "$C9/out"
fi
echo "        C9 locks held after the cell: $(tr '\n' ';' <"$C9/locks")"
grep -vxF '        rig_close_inherited_fds' "$RIG_CELL" >"$WORK/rig-cell-noclose.sh"
if fd_case "$WORK/rig-cell-noclose.sh" "$WORK/c9-control"; then
    bad "C9 control: without the closer a lock must stay held"
else
    ok "C9 control: without the closer a lock stays held"
fi
echo "        C9 control locks held: $(tr '\n' ';' <"$WORK/c9-control/locks")"

# --- C10: no lsof, or a failing lsof, no cell ---------------------------------
C10="$WORK/c10"
bench "$C10" "$C10/ttyACM0"
: >"$C10/ttyACM0"
mkdir -p "$C10/bin"
for f in /usr/bin/* /bin/*; do
    n="${f##*/}"
    [ "$n" = lsof ] || [ -e "$C10/bin/$n" ] || ln -s "$f" "$C10/bin/$n"
done
(
    export_env "$C10"
    export PATH="$C10/bin"
    child "$C10" port-ok lsof-real stub_cell
    await_child 30
    echo "$AWAITED" >"$C10/rc"
)
if grep -qF 'STOP: lsof not found' "$C10/out" && ! grep -q '^cell ' "$C10/calls" &&
    [ "$(cat "$C10/rc")" != 0 ] && [ "$(cat "$C10/rc")" != running ]; then
    ok "C10: without lsof on PATH the cell does not run"
else
    bad "C10: without lsof on PATH the cell does not run"
    show "$C10/rc" "$C10/calls" "$C10/out"
fi
echo "        C10 rc=$(cat "$C10/rc") refusal: $(grep -m1 -F 'lsof' "$C10/out")"
C10F="$WORK/c10-fail"
bench "$C10F" "$C10F/ttyACM0"
: >"$C10F/ttyACM0"
(
    export_env "$C10F"
    child "$C10F" port-ok lsof-fail stub_cell
    await_child 30
    echo "$AWAITED" >"$C10F/rc"
)
if grep -qF 'lookup failed' "$C10F/out" && ! grep -q '^cell ' "$C10F/calls" &&
    [ "$(cat "$C10F/rc")" != 0 ] && [ "$(cat "$C10F/rc")" != running ]; then
    ok "C10: a failing lsof is not read as 'no holder', the cell does not run"
else
    bad "C10: a failing lsof is not read as 'no holder', the cell does not run"
    show "$C10F/rc" "$C10F/calls" "$C10F/out"
fi
echo "        C10 (failing lsof) rc=$(cat "$C10F/rc") refusal: $(grep -m1 -F 'lookup failed' "$C10F/out")"

# --- C11: a link retargeted after the stop is proved again -------------------
C11="$WORK/c11"
bench "$C11" "$C11/ttyACM0"
: >"$C11/ttyACM0"
: >"$C11/plain-file"
(
    export_env "$C11"
    export STUB_RETARGET_LINK="$C11/by-id/usb-leviculum_leviculum_T114_AAAA000000000001-if00" \
        STUB_RETARGET_TO="$C11/plain-file"
    BYSTANDER="$(hold "$C11/bystander")"
    child "$C11" port-ok "lsof-fake:$BYSTANDER" stub_cell
    await_child 30
    echo "$AWAITED" >"$C11/rc"
)
if grep -qF 'not a ttyACM/ttyUSB character device' "$C11/out" &&
    [ ! -s "$C11/lsof-calls" ] && ! grep -q '^cell ' "$C11/calls" &&
    [ -z "$(foreign_kills "$C11")" ] &&
    [ "$(cat "$C11/rc")" != 0 ] && [ "$(cat "$C11/rc")" != running ]; then
    ok "C11: a link retargeted by the stop is refused, lsof is not called"
else
    bad "C11: a link retargeted by the stop is refused, lsof is not called"
    show "$C11/rc" "$C11/calls" "$C11/lsof-calls" "$C11/out"
fi
echo "        C11 rc=$(cat "$C11/rc") lsof calls=$( (wc -l <"$C11/lsof-calls") 2>/dev/null || echo 0) refusal: $(grep -m1 -F 'ttyACM' "$C11/out")"

printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
