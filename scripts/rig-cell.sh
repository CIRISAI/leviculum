#!/usr/bin/env bash
# rig-cell.sh <cell> [cell...] — run single hardware cells on the bench with
# the discipline of the full tier-3 runner: the bench lock, the boards' debug
# readers handed over to the cell and back through the one reader system
# (rig-readers), the pinned periculum snapshot as executor, the rig worktree
# as the tree under test, and the airtime lock waived (the bench is a shielded
# room; a cell that is ABOUT duty is run by other means).
#
# It replaces a reviewer helper that lived in the bench directory and knew its
# host by literal paths and its boards by three literal serials. Here every
# host path comes from the environment with a default derived from $HOME, and
# the boards come from the bench's own rig.toml.
#
# Environment (default in brackets):
#   LEV_RIG_RUN               bench directory [$HOME/rig-run]
#   LEV_RIG_TOML              board inventory [$LEV_RIG_RUN/rig.toml]
#   LEV_RIG_PROOF             proved firmware sha file [$LEV_RIG_RUN/proof/lnode]
#   LEV_RIG_READERS           the reader system [$LEV_RIG_RUN/rig-readers]
#   PERICULUM_REFERENCE_ROOT  periculum checkout with the reference submodules
#                             [$HOME/coding/periculum]
#   PERICULUM_REGISTER_REF    known-reds register
#                             [$PERICULUM_REFERENCE_ROOT/hardware/KNOWN-REDS.toml]
#   LEV_RIG_PERICULUM_SHA     executor snapshot sha
#                             [short origin/master of PERICULUM_REFERENCE_ROOT]
#   LEV_RIG_SNAPSHOT          executor snapshot
#                             [$LEV_RIG_RUN/snap-periculum-$LEV_RIG_PERICULUM_SHA]
#   PERICULUM_LEVICULUM_ROOT  rig worktree [$HOME/coding/libreticulum-rig]
#   LEV_RIG_LOG_DIR           cell logs [$HOME/ci]
#   LEV_RIG_RUNLOG            this runner's own log [$LEV_RIG_LOG_DIR/rig-cell.log]
#   LEV_RIG_STATE             bench lock directory
#                             [${XDG_STATE_HOME:-$HOME/.local/state}/leviculum-ci]
#   LEV_RIG_BY_ID             serial by-id directory [/dev/serial/by-id]
#
# THE READERS
#
# Every `firmware = "lnode"` device in rig.toml has one standing reader on its
# if00 debug port, found by serial alone (`usb-*_<serial>-if00`: the product
# part of the name differs per board, the serial does not). The readers are
# not this script's: rig-readers (LV-1421; it lives on the bench, outside the
# tree) starts and stops them, and nothing else does. rig-cell
#
#   1. refuses the cell if rig-readers is missing, or if a board's by-id link
#      does not resolve to a ttyACM/ttyUSB character device;
#   2. takes the bench lock and calls `rig-readers stop --by rig-cell <pid>`,
#      and refuses the cell if that fails;
#   3. looks for any process still holding a debug port, names each with pid
#      and command line, and refuses the cell if there is one;
#   4. runs the cells;
#   5. on every exit after the bench lock, an abort by SIGTERM, SIGINT or
#      SIGHUP included, ends the cell's executor if it still runs and calls
#      `rig-readers start`.
#
# rig-cell signals no process except the executor it started itself. Until
# 2026-12-09 it started its own readers and, before a cell, sent SIGTERM to
# every pid `lsof -t` named for a debug link; a test link to /dev/null made
# that a SIGTERM to every process holding /dev/null (LV-1483). Now a holder
# is only named, and only on a link that step 1 has proved to be a port.

set -uo pipefail

LEV_RIG_RUN="${LEV_RIG_RUN:-$HOME/rig-run}"
LEV_RIG_TOML="${LEV_RIG_TOML:-$LEV_RIG_RUN/rig.toml}"
LEV_RIG_PROOF="${LEV_RIG_PROOF:-$LEV_RIG_RUN/proof/lnode}"
LEV_RIG_READERS="${LEV_RIG_READERS:-$LEV_RIG_RUN/rig-readers}"
LEV_RIG_LOG_DIR="${LEV_RIG_LOG_DIR:-$HOME/ci}"
LEV_RIG_RUNLOG="${LEV_RIG_RUNLOG:-$LEV_RIG_LOG_DIR/rig-cell.log}"
LEV_RIG_STATE="${LEV_RIG_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/leviculum-ci}"
LEV_RIG_BY_ID="${LEV_RIG_BY_ID:-/dev/serial/by-id}"

say() {
    local line
    line="$(date -u +%FT%TZ) $*"
    mkdir -p "$(dirname "$LEV_RIG_RUNLOG")" 2>/dev/null || true
    printf '%s\n' "$line" >>"$LEV_RIG_RUNLOG"
    printf '%s\n' "$line"
}

# Every LNode in rig.toml as `<board>\t<serial>`, in file order.
rig_lnode_boards() {
    python3 - "$LEV_RIG_TOML" <<'PY'
import sys, tomllib
try:
    with open(sys.argv[1], "rb") as fh:
        rig = tomllib.load(fh)
except (OSError, tomllib.TOMLDecodeError) as exc:
    print(f"rig.toml unreadable: {exc}", file=sys.stderr)
    sys.exit(1)
for name, dev in rig.get("devices", {}).items():
    if dev.get("firmware") == "lnode" and dev.get("serial"):
        print(f"{name}\t{dev['serial']}")
PY
}

# The board's if00 debug link, or nothing if it is not there.
# Args: $1 = serial
rig_debug_link() {
    local link
    for link in "$LEV_RIG_BY_ID"/usb-*_"$1"-if00; do
        [ -e "$link" ] && { printf '%s\n' "$link"; return 0; }
    done
    return 1
}

# Every LNode's debug link that is present, as `<board>\t<link>`.
rig_present_links() {
    local board serial link
    while IFS=$'\t' read -r board serial; do
        [ -n "$board" ] || continue
        link="$(rig_debug_link "$serial")" || continue
        printf '%s\t%s\n' "$board" "$link"
    done < <(rig_lnode_boards)
}

# True if <path> is a character device. The one predicate the fixture test
# replaces: its ports are regular files in its own directory.
# Args: $1 = path
rig_is_chardev() { [ -c "$1" ]; }

# A debug link is a port only if it resolves to a character device named
# ttyACM<n> or ttyUSB<n>. Says why not. Opens and signals nothing.
# Args: $1 = board, $2 = link
rig_port_ok() {
    local target name
    target="$(readlink -f -- "$2")"
    name="${target##*/}"
    if [[ "$name" =~ ^tty(ACM|USB)[0-9]+$ ]] && rig_is_chardev "$target"; then
        return 0
    fi
    say "STOP: $1 link $2 -> ${target:-?} is not a ttyACM/ttyUSB character device"
    return 1
}

# Every process holding <path> open, as `<pid>\t<command line>`.
# Args: $1 = path
rig_port_holders() {
    local pid
    for pid in $(lsof -w -t -- "$1" 2>/dev/null | sort -un); do
        printf '%s\t%s\n' "$pid" "$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null)"
    done
}

# Before the bench is taken: rig-readers is there, and every present debug
# link is a port. Says why not.
rig_preflight() {
    local board link bad=0
    if [ ! -x "$LEV_RIG_READERS" ]; then
        say "STOP: rig-readers missing: $LEV_RIG_READERS (set LEV_RIG_READERS)"
        return 1
    fi
    while IFS=$'\t' read -r board link; do
        rig_port_ok "$board" "$link" || bad=1
    done < <(rig_present_links)
    return "$bad"
}

# After `rig-readers stop`: no process may hold a debug port. Names every
# holder with pid and command line; signals none.
rig_ports_free() {
    local board link pid cmd busy=0
    while IFS=$'\t' read -r board link; do
        while IFS=$'\t' read -r pid cmd; do
            [ -n "$pid" ] || continue
            say "STOP: $board port $link held by pid $pid: $cmd"
            busy=1
        done < <(rig_port_holders "$link")
    done < <(rig_present_links)
    return "$busy"
}

# The executor of the running cell: the one process rig-cell may signal.
RIG_CELL_PID=""

# The EXIT trap once the bench is ours: end the cell's executor if it still
# runs, then hand the boards back to rig-readers.
rig_cell_exit() {
    local i out rc
    if [ -n "$RIG_CELL_PID" ] && kill -0 "$RIG_CELL_PID" 2>/dev/null; then
        say "ending the cell's executor pid $RIG_CELL_PID"
        kill -TERM "$RIG_CELL_PID" 2>/dev/null
        for ((i = 0; i < 100; i++)); do
            kill -0 "$RIG_CELL_PID" 2>/dev/null || break
            sleep 0.1
        done
    fi
    out="$("$LEV_RIG_READERS" start 2>&1)"
    rc=$?
    [ -n "$out" ] && say "rig-readers start: $out"
    if [ "$rc" -eq 0 ]; then
        say "readers started"
    else
        say "readers NOT all back: rig-readers start rc=$rc"
    fi
}

rig_cell_main() {
    if [ "$#" -eq 0 ]; then
        echo "usage: $0 <cell> [cell...]" >&2
        return 2
    fi
    export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
    export PERICULUM_REFERENCE_ROOT="${PERICULUM_REFERENCE_ROOT:-$HOME/coding/periculum}"
    export PERICULUM_REGISTER_REF="${PERICULUM_REGISTER_REF:-$PERICULUM_REFERENCE_ROOT/hardware/KNOWN-REDS.toml}"
    export PERICULUM_LEVICULUM_ROOT="${PERICULUM_LEVICULUM_ROOT:-$HOME/coding/libreticulum-rig}"
    unset CARGO_TARGET_DIR
    local psha snap sha cell log rc out worst=0
    psha="${LEV_RIG_PERICULUM_SHA:-$(git -C "$PERICULUM_REFERENCE_ROOT" rev-parse --short origin/master)}"
    snap="${LEV_RIG_SNAPSHOT:-$LEV_RIG_RUN/snap-periculum-$psha}"
    sha="$(tr -dc 0-9a-f <"$LEV_RIG_PROOF" 2>/dev/null)"
    if [ ! -x "$snap/periculum-bin" ]; then
        say "STOP: no executor at $snap/periculum-bin"
        return 1
    fi
    if ! rig_lnode_boards >/dev/null; then
        say "STOP: cannot read the boards from $LEV_RIG_TOML"
        return 1
    fi
    rig_preflight || return 1
    mkdir -p "$LEV_RIG_STATE" "$LEV_RIG_LOG_DIR"
    exec 7>"$LEV_RIG_STATE/bench.lock"
    if ! flock -n 7; then
        say "STOP: bench held"
        return 1
    fi
    # Only once the bench is ours: a refused run must not restart readers
    # that the holder of the bench stopped for its own run. A signal becomes
    # an exit, so that the EXIT trap runs; the cell runs in the background and
    # is waited for, so that a signal is taken at once, not after the cell.
    trap rig_cell_exit EXIT
    trap 'exit 143' TERM
    trap 'exit 130' INT
    trap 'exit 129' HUP
    out="$("$LEV_RIG_READERS" stop --by rig-cell "$$" 2>&1)"
    rc=$?
    [ -n "$out" ] && say "rig-readers stop: $out"
    if [ "$rc" -ne 0 ]; then
        say "STOP: rig-readers stop rc=$rc; the cell does not run"
        return 1
    fi
    say "readers stopped"
    if ! rig_ports_free; then
        say "STOP: a debug port is held; the cell does not run"
        return 1
    fi
    for cell in "$@"; do
        log="$LEV_RIG_LOG_DIR/hw-cell-$cell-${sha:-unproved}-$(date -u +%H%M%S).log"
        say "cell=$cell firmware=${sha:-unproved} executor=periculum@$psha log=$log"
        (cd "$snap" && exec ./periculum-bin run --no-duty-wait-even-when-required \
            "$snap/hardware/$cell.toml") </dev/null >"$log" 2>&1 &
        RIG_CELL_PID=$!
        wait "$RIG_CELL_PID"
        rc=$?
        RIG_CELL_PID=""
        [ "$rc" -ne 0 ] && worst=$rc
        say "rc=$rc $(grep -hoE 'VERDICT [a-z0-9_]+ [A-Z_]+.*' "$log" | tail -1 | cut -c1-300)"
    done
    return "$worst"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    rig_cell_main "$@"
fi
