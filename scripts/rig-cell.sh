#!/usr/bin/env bash
# rig-cell.sh <cell> [cell...] — run single hardware cells on the bench with
# the discipline of the full tier-3 runner: the bench lock, the boards' debug
# readers taken from the one reader system (rig-readers) for the run and given
# back through it after, the pinned periculum snapshot as executor, the rig
# worktree as the tree under test, and the airtime lock waived (the bench is a
# shielded room; a cell that is ABOUT duty is run by other means).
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
#   LEV_RIG_LINK_WAIT         seconds to wait after the cell for the links of
#                             all boards together, one deadline, before they
#                             are handed back: a whole number 0..600 [30]
#
# THE READERS
#
# Every `firmware = "lnode"` device in rig.toml has one standing reader on its
# if00 debug port, found by serial alone (`usb-*_<serial>-if00`: the product
# part of the name differs per board, the serial does not). The readers are
# not this script's: rig-readers (LV-1421; it lives on the bench, outside the
# tree) starts and stops them. rig-cell
#
#   1. reads the board list from rig.toml ONCE, and every later step uses that
#      list: a rig.toml that goes during the run cannot turn into "no boards";
#   2. refuses the cell if LEV_RIG_LINK_WAIT is not a whole number up to 600,
#      if rig-readers or lsof is missing, or if a present debug link does not
#      resolve to a /dev/ttyACM<n> or /dev/ttyUSB<n> character device;
#   3. takes the bench lock and asks `rig-readers status` whether another
#      living holder already holds the readers; if not, it calls
#      `rig-readers stop --by rig-cell <pid>`;
#   4. proves every link a port again (the stop may have moved one), then
#      looks up every process still holding a debug port with lsof, names
#      each with pid and command line, and refuses the cell if there is one
#      or if the lookup fails;
#   5. runs the cells;
#   6. on exit after the bench lock (EXIT trap; one SIGTERM ends here too):
#      waits until every board's link is there or LEV_RIG_LINK_WAIT has
#      passed, then calls `rig-readers start --by rig-cell <pid>` with no
#      descriptor above 2, names every board whose link is still missing as
#      NOT back, and every board for which `start` printed no `started pid=`
#      or `already runs` line as NOT started.
#
# A caller may hold the readers itself (`rig-readers stop --by <name> <pid>`:
# a multi-cell window, tier3-run.sh); `rig-readers status` then says
# "<log>: stopped by <name> pid=<pid> ... (STOP-<log>, the holder runs)".
# In that case rig-cell does not call `stop` (it would write itself over that
# holder's STOP file) and does not call `start` after the cell: the readers
# stay that holder's to give back. It logs the holder's name and pid instead
# of "readers stopped" and "readers started"; the port proof and the holder
# check of step 4 still run before the cell.
#
# The cell resets every board it binds, so right after the run a board's link
# is often missing for a few seconds; `rig-readers start` acts only on boards
# that are present. Hence the wait in step 6.
#
# rig-cell signals no process. Until this version it started its own readers
# and, before a cell, sent SIGTERM to every pid `lsof -t` named for a debug
# link; on 2026-12-12 that ended the rig-readers readers (LV-1421), and on
# 2026-12-09 a link to /dev/null made it a SIGTERM to every process holding
# /dev/null (LV-1483). Now a holder is only named, and only on a link that
# has just been proved a port.

set -uo pipefail

LEV_RIG_RUN="${LEV_RIG_RUN:-$HOME/rig-run}"
LEV_RIG_TOML="${LEV_RIG_TOML:-$LEV_RIG_RUN/rig.toml}"
LEV_RIG_PROOF="${LEV_RIG_PROOF:-$LEV_RIG_RUN/proof/lnode}"
LEV_RIG_READERS="${LEV_RIG_READERS:-$LEV_RIG_RUN/rig-readers}"
LEV_RIG_LOG_DIR="${LEV_RIG_LOG_DIR:-$HOME/ci}"
LEV_RIG_RUNLOG="${LEV_RIG_RUNLOG:-$LEV_RIG_LOG_DIR/rig-cell.log}"
LEV_RIG_STATE="${LEV_RIG_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/leviculum-ci}"
LEV_RIG_BY_ID="${LEV_RIG_BY_ID:-/dev/serial/by-id}"
LEV_RIG_LINK_WAIT="${LEV_RIG_LINK_WAIT:-30}"
# The upper limit of LEV_RIG_LINK_WAIT: ten minutes for every board together.
RIG_LINK_WAIT_MAX=600

# The board list, `<board>\t<serial>` per LNode, read once by rig_cell_main.
RIG_BOARDS=()
# The living holders that already hold the readers, from `rig-readers
# status` before the cell, as " <log> (<name> pid=<pid>)" each. Not empty:
# rig-cell neither stops nor starts the readers.
RIG_HELD_BY=""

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

# Reads the board list into RIG_BOARDS. Returns 1 if rig.toml cannot be read:
# the status is kept, never lost in a process substitution.
rig_read_boards() {
    local list line
    list="$(rig_lnode_boards)" || return 1
    RIG_BOARDS=()
    while IFS= read -r line; do
        [ -n "$line" ] && RIG_BOARDS+=("$line")
    done <<<"$list"
    return 0
}

# LEV_RIG_LINK_WAIT is a whole number from 0 to RIG_LINK_WAIT_MAX. Anything
# else (30s, 0.5, a number past any integer) would never end the wait.
rig_link_wait_ok() {
    [[ "$LEV_RIG_LINK_WAIT" =~ ^[0-9]{1,4}$ ]] &&
        [ "$((10#$LEV_RIG_LINK_WAIT))" -le "$RIG_LINK_WAIT_MAX" ]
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

# True if <path> is /dev/ttyACM<n> or /dev/ttyUSB<n> and a character device.
# The one predicate the fixture test replaces: its ports are regular files.
# Args: $1 = resolved path
rig_is_port_device() {
    [[ "$1" =~ ^/dev/tty(ACM|USB)[0-9]+$ ]] && [ -c "$1" ]
}

# A debug link is a port only if it resolves to such a device. Says why not.
# Opens, looks up and signals nothing.
# Args: $1 = board, $2 = link
rig_port_ok() {
    local target
    target="$(readlink -f -- "$2")"
    rig_is_port_device "$target" && return 0
    say "STOP: $1 link $2 -> ${target:-?} is not a /dev/ttyACM or /dev/ttyUSB character device"
    return 1
}

# Every present board's link proved a port. Returns 1 if one is not.
rig_links_are_ports() {
    local entry link bad=0
    for entry in "${RIG_BOARDS[@]}"; do
        link="$(rig_debug_link "${entry#*$'\t'}")" || continue
        rig_port_ok "${entry%%$'\t'*}" "$link" || bad=1
    done
    return "$bad"
}

# Every process holding <path> open, as `<pid>\t<command line>`. When the
# lookup fails, prints lsof's own words and returns 1: lsof exits 1 both for
# "nobody holds it" and for an error, and only the first is silent.
# Args: $1 = path
rig_port_holders() {
    local pid out rc
    out="$(lsof -w -t -- "$1" 2>&1)"
    rc=$?
    if [ "$rc" -gt 1 ] || { [ "$rc" -eq 1 ] && [ -n "$out" ]; } ||
        [[ -n "$out" && ! "$out" =~ ^[0-9]+($'\n'[0-9]+)*$ ]]; then
        printf 'lsof rc=%s: %s\n' "$rc" "$(printf '%s' "$out" | tr '\n' ' ')"
        return 1
    fi
    for pid in $(printf '%s\n' "$out" | sort -un); do
        printf '%s\t%s\n' "$pid" "$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null)"
    done
}

# After `rig-readers stop`: every link is still a port, and no process holds
# one. A link is proved again first, and a link that is not a port is not
# looked up. Names every holder with pid and command line; signals none.
rig_ports_free() {
    local entry board link pid cmd holders busy=0
    rig_links_are_ports || return 1
    for entry in "${RIG_BOARDS[@]}"; do
        board="${entry%%$'\t'*}"
        link="$(rig_debug_link "${entry#*$'\t'}")" || continue
        if ! holders="$(rig_port_holders "$link")"; then
            say "STOP: $board port $link: holder lookup failed: $holders"
            busy=1
            continue
        fi
        while IFS=$'\t' read -r pid cmd; do
            [ -n "$pid" ] || continue
            say "STOP: $board port $link held by pid $pid: $cmd"
            busy=1
        done <<<"$holders"
    done
    return "$busy"
}

# Close every open fd above 2 in the calling (sub)shell. For a child that
# outlives its caller, before it execs: whatever the caller holds open, a flock
# above all, would otherwise be held by the child for as long as it runs. Not
# only our own bench lock on fd 7: rig-cell is run from tools that hold their
# own locks on other fds, and on 2026-11-08 a reader kept erase.sh's fd 9 lock
# for 42 minutes, so lander and cadence read the rig as held. Closing a list
# of known fds would miss the next caller's; this closes whatever is there.
rig_close_inherited_fds() {
    local fd n
    for fd in /proc/self/fd/*; do
        n="${fd##*/}"
        [[ "$n" =~ ^[0-9]+$ ]] || continue
        [ "$n" -gt 2 ] || continue
        { eval "exec $n>&-"; } 2>/dev/null
    done
}

# `rig-readers start --by rig-cell <pid>` with no descriptor above 2: the
# readers it starts outlive the cell. Its stdout and stderr come back.
rig_readers_start() {
    (
        rig_close_inherited_fds
        exec "$LEV_RIG_READERS" start --by rig-cell "$RIG_CELL_SELF"
    ) </dev/null 2>&1
}

# The EXIT trap once the bench is ours: wait for the boards' links, one
# deadline for all, then hand the boards back to rig-readers and say how.
rig_cell_exit() {
    local entry end out rc line kept="" failed="" missing=0 pending=() next=()
    if [ -n "$RIG_HELD_BY" ]; then
        say "readers left to their holder:$RIG_HELD_BY; rig-cell did not stop them and does not start them"
        return
    fi
    # Milliseconds: a deadline in whole seconds would cut up to one short.
    end=$(($(date +%s%3N) + 1000 * 10#$LEV_RIG_LINK_WAIT))
    pending=("${RIG_BOARDS[@]}")
    while [ "${#pending[@]}" -gt 0 ]; do
        next=()
        for entry in "${pending[@]}"; do
            rig_debug_link "${entry#*$'\t'}" >/dev/null || next+=("$entry")
        done
        pending=("${next[@]}")
        if [ "${#pending[@]}" -eq 0 ] || [ "$(date +%s%3N)" -ge "$end" ]; then
            break
        fi
        sleep 0.5
    done
    for entry in "${pending[@]}"; do
        say "board ${entry%%$'\t'*} NOT back: link missing after the wait of $LEV_RIG_LINK_WAIT s"
    done
    out="$(rig_readers_start)"
    rc=$?
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        say "rig-readers start: $line"
        if [[ "$line" =~ NOT\ STARTED,\ STOP-.*\ belongs\ to\ (.*),\ which\ still\ runs$ ]]; then
            kept="$kept ${line%%:*} (${BASH_REMATCH[1]})"
        elif [[ "$line" == *"NOT STARTED"* || "$line" == *FAILED* ]]; then
            failed=1
        fi
    done <<<"$out"
    # A board counts as started only if `start` said so for its port, whose
    # by-id name carries the serial. rc 0 with no such line (rig.toml gone
    # on the bench) is not a started reader.
    for entry in "${RIG_BOARDS[@]}"; do
        if ! grep -E 'started pid=|already runs' <<<"$out" | grep -qF -- "_${entry#*$'\t'}-if00"; then
            say "board ${entry%%$'\t'*} NOT started: rig-readers start named no reader for it"
            missing=$((missing + 1))
        fi
    done
    if [ "${#pending[@]}" -gt 0 ]; then
        say "readers NOT all back: ${#pending[@]} link(s) missing (rig-readers start rc=$rc)"
    elif [ "$rc" -eq 0 ] && [ "$missing" -eq 0 ]; then
        say "readers started"
    elif [ "$rc" -eq 1 ] && [ -n "$kept" ] && [ -z "$failed" ]; then
        say "readers kept stopped by another holder:$kept"
    else
        say "readers NOT all back: rig-readers start rc=$rc, $missing board(s) not started"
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
    local psha snap sha cell log rc out line worst=0
    RIG_CELL_SELF=$$
    if ! rig_link_wait_ok; then
        say "STOP: LEV_RIG_LINK_WAIT=$LEV_RIG_LINK_WAIT is not a whole number of seconds from 0 to $RIG_LINK_WAIT_MAX"
        return 1
    fi
    psha="${LEV_RIG_PERICULUM_SHA:-$(git -C "$PERICULUM_REFERENCE_ROOT" rev-parse --short origin/master)}"
    snap="${LEV_RIG_SNAPSHOT:-$LEV_RIG_RUN/snap-periculum-$psha}"
    sha="$(tr -dc 0-9a-f <"$LEV_RIG_PROOF" 2>/dev/null)"
    if [ ! -x "$snap/periculum-bin" ]; then
        say "STOP: no executor at $snap/periculum-bin"
        return 1
    fi
    if ! rig_read_boards; then
        say "STOP: cannot read the boards from $LEV_RIG_TOML"
        return 1
    fi
    if [ ! -x "$LEV_RIG_READERS" ]; then
        say "STOP: rig-readers missing or not executable: $LEV_RIG_READERS (set LEV_RIG_READERS)"
        return 1
    fi
    if ! command -v lsof >/dev/null 2>&1; then
        say "STOP: lsof not found on PATH; without it a held debug port cannot be seen"
        return 1
    fi
    rig_links_are_ports || return 1
    mkdir -p "$LEV_RIG_STATE" "$LEV_RIG_LOG_DIR"
    exec 7>"$LEV_RIG_STATE/bench.lock"
    if ! flock -n 7; then
        say "STOP: bench held"
        return 1
    fi
    # Who holds the readers now. rc 1 only means a board is failing; above
    # that the answer cannot be read, and nothing has been stopped yet.
    out="$("$LEV_RIG_READERS" status 2>&1)"
    rc=$?
    if [ "$rc" -gt 1 ]; then
        say "STOP: rig-readers status rc=$rc: $(printf '%s' "$out" | tr '\n' ' ')"
        return 1
    fi
    while IFS= read -r line; do
        if [[ "$line" =~ ^([^:]+):\ stopped\ by\ ([A-Za-z0-9._-]+)\ pid=([0-9]+)\ .*\(STOP-[^,]*,\ the\ holder\ runs\)$ ]] &&
            [ "${BASH_REMATCH[3]}" != "$RIG_CELL_SELF" ]; then
            RIG_HELD_BY="$RIG_HELD_BY ${BASH_REMATCH[1]} (${BASH_REMATCH[2]} pid=${BASH_REMATCH[3]})"
        fi
    done <<<"$out"
    # Only once the bench is ours: a refused run must not hand back readers
    # that the holder of the bench stopped for its own run.
    trap rig_cell_exit EXIT
    if [ -n "$RIG_HELD_BY" ]; then
        say "readers held by another holder:$RIG_HELD_BY; rig-cell does not stop them"
    else
        out="$("$LEV_RIG_READERS" stop --by rig-cell "$RIG_CELL_SELF" 2>&1)"
        rc=$?
        [ -n "$out" ] && say "rig-readers stop: $out"
        if [ "$rc" -ne 0 ]; then
            say "STOP: rig-readers stop rc=$rc; the cell does not run"
            return 1
        fi
        say "readers stopped"
    fi
    if ! rig_ports_free; then
        say "STOP: a debug port is held or not a port; the cell does not run"
        return 1
    fi
    for cell in "$@"; do
        log="$LEV_RIG_LOG_DIR/hw-cell-$cell-${sha:-unproved}-$(date -u +%H%M%S).log"
        say "cell=$cell firmware=${sha:-unproved} executor=periculum@$psha log=$log"
        (cd "$snap" && ./periculum-bin run --no-duty-wait-even-when-required \
            "$snap/hardware/$cell.toml") >"$log" 2>&1
        rc=$?
        [ "$rc" -ne 0 ] && worst=$rc
        say "rc=$rc $(grep -hoE 'VERDICT [a-z0-9_]+ [A-Z_]+.*' "$log" | tail -1 | cut -c1-300)"
    done
    return "$worst"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    rig_cell_main "$@"
fi
