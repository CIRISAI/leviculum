#!/usr/bin/env bash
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
#   C5  a missing rig-readers refuses the cell with a named message.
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

# The rig-readers stub: records its argv and nothing else.
cat >"$WORK/rig-readers" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$STUB_CALLS"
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
if [ "\${STUB_CELL_MODE:-}" = hang ]; then
    echo \$\$ >"$dir/cell.pid"
    exec -a "cell-$MARK" sleep 30
fi
echo "VERDICT stub_cell GREEN"
EOF
    chmod +x "$dir/snap/periculum-bin"
    printf 'abcdef\n' >"$dir/proof"
    printf 'pass\n' >"$dir/noop-reader.py"
}

# The child that runs rig-cell: sources it, replaces `kill` by the recorder
# (and, per case, rig_is_chardev and lsof), and runs rig_cell_main. $0 of the
# child carries the marker, so the test can verify the pid it signals.
# Args: $1 = case dir, $2 = "port-ok" or "port-real", $3 = "lsof-real" or
# "lsof-fake:<pid>", rest = cells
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
        LEV_RIG_READER="$dir/noop-reader.py" LEV_RIG_READER_WAIT=2 \
        STUB_CALLS="$dir/calls" HOME="$dir"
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

printf '\n%s passed, %s failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
