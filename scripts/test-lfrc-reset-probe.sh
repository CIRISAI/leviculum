#!/usr/bin/env bash
# Stub test for the host side of the LFRC reset probe (#359,
# scripts/lfrc-reset-probe.sh). No board. Two kinds of case:
#
# - Replay cases replay recorded debug port sessions through
#   LFRC_PROBE_REPLAY, one file per USB session, and assert the verdict the
#   driver reaches and the exit code it ends with. A missing session file is
#   the port not coming back after a reset, which is what a board that hangs
#   in the next boot's SoftDevice probe looks like: the probe runs before USB
#   enumerates, so a hung boot never shows its own lines. After its <n>
#   sessions the driver reads one more, the boot that follows the last reset,
#   without sending a go byte.
# - Port cases run the driver's live path against a fake board on a pty
#   (python3), linked into a by-id directory through LFRC_PROBE_BYID: how the
#   port is opened, held, set raw, and told apart from a port that is there
#   but cannot be opened.
#
# Plus one source check: the go bytes the driver sends are the ones the
# probe accepts, and the probe never prints any of them.
#
# Usage: bash scripts/test-lfrc-reset-probe.sh

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
DRIVER="$SCRIPT_DIR/lfrc-reset-probe.sh"
PROBE_RS="$SCRIPT_DIR/../leviculum-nrf/src/bin/lfrc-reset-probe.rs"
SERIAL=DEC9947DAD9D2869

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILS=0
fail() {
    echo "FAIL: $*"
    FAILS=$((FAILS + 1))
}

# One complete probe boot as the firmware prints it, CRLF and t= stamp
# included; the clocks line carries exactly the fields of `clocks_up`.
# Args: <boot> <planned arm> <prev arm> <arm taken>
good_boot() {
    local b="$1" planned="$2" prev="$3" arm="$4"
    boot_head "$b" "$planned" "$prev"
    boot_tail "$b" "$arm"
}

# The lines a boot prints before USB enumerates: start, the SoftDevice
# probe, the clocks. Args: <boot> <planned arm> <prev arm>
boot_head() {
    local b="$1" planned="$2" prev="$3"
    printf '[INFO!] LFRC_PROBE boot=%s arm=%s resetreas=0x00000004 prev=%s stage=start t=12\r\n' "$b" "$planned" "$prev"
    printf '[INFO!] LFRC_PROBE boot=%s stage=sd_enable_ok ret=0 t=13\r\n' "$b"
    printf '[INFO!] LFRC_PROBE boot=%s stage=sd_disable_ok ret=0 t=14\r\n' "$b"
    printf '[INFO!] LFRC_PROBE boot=%s stage=clocks hf_before=xtal hfxo_ok=1 hfxo_us=310 lf_before=rc lfrc_ok=1 lfrc_us=420 t=15\r\n' "$b"
}

# The lines after the go byte. Args: <boot> <arm taken>
boot_tail() {
    local b="$1" arm="$2"
    printf '[INFO!] LFRC_PROBE pin=none t=900\r\n'
    if [ "$arm" = B ]; then
        printf '[INFO!] LFRC_PROBE boot=%s stage=cal_done us=7812 t=1500\r\n' "$b"
    fi
    printf '[INFO!] LFRC_PROBE boot=%s stage=reset arm=%s t=1501\r\n' "$b" "$arm"
}

# Run the driver over the session files in <dir>. Sets OUT and RC.
run_driver() {
    local dir="$1" n="$2"
    OUT="$(LFRC_PROBE_REPLAY="$dir" bash "$DRIVER" "$SERIAL" "$n" 2>&1)"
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

# --- Case 1: four good boots, alternating A, B, A, B, and the fifth seen ---
D="$WORK/good"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
good_boot 2 B A B > "$D/session-2.log"
good_boot 3 A B A > "$D/session-3.log"
good_boot 4 B A B > "$D/session-4.log"
boot_head 5 A B > "$D/session-5.log"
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

# --- Case 2c: the last reset is judged too ---------------------------------
# One good arm A session and no further one: the reset that ended it led
# into a boot that never enumerated. That is a hang, not a good run.
D="$WORK/hang-last"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
run_driver "$D" 1
expect_rc hang-last 3
expect_line hang-last "HANG boot=2 arm=A"
expect_no_line hang-last '^VERDICT good'

# --- Case 2d: the boot after the last reset hangs in its probe -------------
D="$WORK/hang-last-line"; mkdir -p "$D"
good_boot 1 A - A > "$D/session-1.log"
{
    printf '[INFO!] LFRC_PROBE boot=2 arm=B resetreas=0x00000004 prev=A stage=start t=12\r\n'
    printf '[INFO!] LFRC_PROBE boot=2 stage=sd_enable_ok ret=0 t=13\r\n'
} > "$D/session-2.log"
run_driver "$D" 1
expect_rc hang-last-line 3
expect_line hang-last-line "HANG boot=2 arm=A"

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
boot_head 3 A B > "$D/session-3.log"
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

# --- Case 5: a boot that did not test what it claims is not good -----------
# One case per reason: session 2 carries the fault, session 1 is good, and
# session 3 is the boot after the last reset.
# Args: <reason> <sed expression that turns a good boot 2 into the fault>
anomaly_case() {
    local reason="$1" expr="$2" d="$WORK/anomaly-$1"
    mkdir -p "$d"
    good_boot 1 A - A > "$d/session-1.log"
    good_boot 2 B A B | sed -e "$expr" > "$d/session-2.log"
    boot_head 3 A B > "$d/session-3.log"
    run_driver "$d" 2
    expect_rc "anomaly-$reason" 4
    expect_line "anomaly-$reason" "ANOMALY session=2 reason=$reason"
    expect_no_line "anomaly-$reason" '^VERDICT good'
}
anomaly_case sd-enable-failed \
    '/stage=sd_enable_ok/{s/stage=sd_enable_ok ret=0/stage=sd_enable_failed ret=8/;}; /stage=sd_disable_ok/d'
anomaly_case sd-enable-ret 's/stage=sd_enable_ok ret=0/stage=sd_enable_ok ret=3/'
anomaly_case sd-disable-ret 's/stage=sd_disable_ok ret=0/stage=sd_disable_ok ret=8/'
anomaly_case hfxo-failed 's/hfxo_ok=1/hfxo_ok=0/'
anomaly_case lfrc-failed 's/lfrc_ok=1/lfrc_ok=0/'
anomaly_case cal-timeout 's/stage=cal_done us=7812/stage=cal_timeout us=1000000/'

# --- Case 6: the go bytes are never printed by the probe -------------------
# The probe takes its go bytes from constants; the driver sends the same
# bytes; every one of them is a control byte that no log line can carry
# (none is a line ending or a tab, and the probe's source has no escape or
# raw byte that could put one into a string it prints).
go_rs() { sed -n "s/^const $1: u8 = 0x\([0-9A-Fa-f][0-9A-Fa-f]\);.*/\1/p" "$PROBE_RS"; }
go_sh() { sed -n "s/^$1='\\\\x\([0-9A-Fa-f][0-9A-Fa-f]\)'\$/\1/p" "$DRIVER"; }
for name in GO_PIN_A GO_PIN_B GO_UNPIN; do
    rs="$(go_rs "$name")"
    sh="$(go_sh "$name")"
    if [ -z "$rs" ] || [ -z "$sh" ]; then
        fail "go-bytes: $name not found as a constant (probe '${rs}', driver '${sh}')"
        continue
    fi
    [ "${rs,,}" = "${sh,,}" ] || fail "go-bytes: $name is 0x$rs in the probe and 0x$sh in the driver"
    v=$((16#$rs))
    if [ "$v" -ge 32 ] || [ "$v" -eq 9 ] || [ "$v" -eq 10 ] || [ "$v" -eq 13 ]; then
        fail "go-bytes: $name 0x$rs is a byte a log line can carry"
    fi
done
if grep -nE '\\x[0-9A-Fa-f]{2}|\\u\{' "$PROBE_RS"; then
    fail "go-bytes: the probe's source has a byte escape a printed string could carry"
fi
if LC_ALL=C grep -nP '[\x00-\x08\x0b\x0c\x0e-\x1f]' "$PROBE_RS"; then
    fail "go-bytes: the probe's source has a raw control byte"
fi

# --- Port cases: the live path against a fake board on a pty ---------------
#
# The fake board makes one pty per session and links its slave into a by-id
# directory under the name the driver looks for. It counts the opens of the
# slave by inotify, sees whether someone holds it (the master sees POLLHUP
# exactly while no one does), and writes the session's head lines the moment
# it is held, as the board's writer does when it sees DTR. A session with a
# tail waits for the go byte, writes the tail and takes the by-id link away
# (the reset); the tty stays until the driver lets go after its silence
# (LFRC_PROBE_HANG_S), because closing the master first would flush what the
# driver has not read yet. A session without a tail is the boot after the
# last reset: the board waits until the driver lets go. The token
# `unopenable` puts a directory where the link was: a path that exists and
# that no open succeeds on, root or not.
#
# `stty` is shimmed for these cases: given -F it opens the named port and
# holds it for 0.3 s before the real stty runs, so an open by stty's own path
# is one the fake board sees.
cat > "$WORK/fakeboard.py" <<'PY'
import ctypes, os, select, sys, time, struct
libc = ctypes.CDLL(None, use_errno=True)
IN_OPEN, IN_CLOSE = 0x20, 0x08 | 0x10
byid, serial, log = sys.argv[1], sys.argv[2], sys.argv[3]
plan = sys.argv[4:]
link = os.path.join(byid, "usb-Heltec_T114_%s-if00" % serial)
out = open(log, "w", buffering=1)
GO = {0x01: "A", 0x02: "B", 0x05: "U"}

def wait(cond, secs, what, k):
    deadline = time.monotonic() + secs
    while time.monotonic() < deadline:
        if cond():
            return True
        time.sleep(0.005)
    out.write("session=%d timeout=%s\n" % (k, what))
    return False

for k, step in enumerate(plan, 1):
    if step == "unopenable":
        os.mkdir(link)
        out.write("session=%d unopenable\n" % k)
        break
    head, _, tail = step.partition(":")
    m, s = os.openpty()
    name = os.ttyname(s)
    os.close(s)
    os.set_blocking(m, False)
    p = select.poll()
    p.register(m, select.POLLIN | select.POLLHUP)
    st = {"open": False, "opens": 0, "rx": b""}
    # Every open of the slave, by inotify: an open and close quicker than
    # the poll below is still counted. Closes are watched too, so the
    # kernel cannot merge two opens into one event.
    ino = libc.inotify_init1(os.O_NONBLOCK)
    libc.inotify_add_watch(ino, name.encode(), IN_OPEN | IN_CLOSE)

    def opens_seen():
        n = 0
        while True:
            try:
                buf = os.read(ino, 4096)
            except BlockingIOError:
                return n
            off = 0
            while off < len(buf):
                _, mask, _, ln = struct.unpack_from("iIII", buf, off)
                off += 16 + ln
                n += bool(mask & IN_OPEN)

    def tick():
        hup = False
        for _, ev in p.poll(0):
            hup = hup or bool(ev & select.POLLHUP)
        try:
            st["rx"] += os.read(m, 4096)
        except OSError:
            pass
        st["open"] = not hup

    os.symlink(name, link)
    ok = wait(lambda: (tick(), st["open"])[1], 30, "never-opened", k)
    if ok:
        os.write(m, open(head, "rb").read())
        if tail:
            # A driver that lets go before its go byte ends the session.
            ok = wait(lambda: (tick(), any(b in GO for b in st["rx"]) or not st["open"])[1],
                      15, "no-go-byte", k) and st["open"]
            if ok:
                os.write(m, open(tail, "rb").read())
                # The reset: the by-id link goes at once. The tty itself
                # stays until the driver lets go after its silence, since
                # closing the master would flush what it has not read yet.
                os.unlink(link)
        if ok:
            ok = wait(lambda: (tick(), not st["open"])[1], 15, "not-closed", k)
    tick()
    st["opens"] = opens_seen()
    os.close(ino)
    gos = "".join(GO[b] for b in st["rx"] if b in GO)
    out.write("session=%d opens=%d go=%s\n" % (k, st["opens"], gos or "-"))
    if os.path.lexists(link):
        os.unlink(link)
    os.close(m)
    if not ok:
        sys.exit(1)
PY

REAL_STTY="$(command -v stty)"
mkdir -p "$WORK/bin"
cat > "$WORK/bin/stty" <<SH
#!/usr/bin/env bash
dev=""
prev=""
for a in "\$@"; do
    [ "\$prev" = -F ] && dev="\$a"
    prev="\$a"
done
if [ -n "\$dev" ]; then
    exec 9<>"\$dev"
    sleep 0.3
fi
[ -n "\${STTY_FAIL:-}" ] && exit 1
exec "$REAL_STTY" "\$@"
SH
chmod +x "$WORK/bin/stty"

# Run the driver live against the fake board. Args: <case> <n> <plan...>.
# Sets OUT, RC and BOARD (the fake board's own log).
run_port_case() {
    local case="$1" n="$2"
    shift 2
    local byid="$WORK/$case-byid" log="$WORK/$case-board.log" pid
    mkdir -p "$byid"
    python3 -I "$WORK/fakeboard.py" "$byid" "$SERIAL" "$log" "$@" &
    pid=$!
    OUT="$(PATH="$WORK/bin:$PATH" LFRC_PROBE_BYID="$byid" LFRC_PROBE_HANG_S=2 \
        LFRC_PROBE_RETURN_S=3 bash "$DRIVER" "$SERIAL" "$n" 2>&1)"
    RC=$?
    wait "$pid"
    BOARD="$(cat "$log" 2>/dev/null)"
}

expect_board() {
    local case="$1" want="$2"
    if ! grep -qxF -- "$want" <<<"$BOARD"; then
        fail "$case: the fake board has no line '$want'; its log:"
        printf '%s\n' "$BOARD" | sed 's/^/    /'
    fi
}

P="$WORK/plan"; mkdir -p "$P"
boot_head 1 A - > "$P/head-1"
boot_tail 1 A > "$P/tail-1"
boot_head 2 B A > "$P/head-2"

# --- Case 7: one open per session, raw on that descriptor ------------------
# The board writes its start line the moment the port is opened. The driver
# must read it on the descriptor it opened, so it may open the port once
# only: an earlier open by stty that is closed again loses what the board
# wrote into it, on a real CDC-ACM with the DTR drop that close causes.
run_port_case once 1 "$P/head-1:$P/tail-1" "$P/head-2"
expect_rc once 0
expect_line once "BOOT 1 planned=A arm=A prev=- last=reset"
expect_line once "VERDICT good boots=1 truncated=0"
expect_board once "session=1 opens=1 go=U"
expect_board once "session=2 opens=1 go=-"

# --- Case 8: raw mode that cannot be set is an anomaly ---------------------
export STTY_FAIL=1
run_port_case raw-fail 1 "$P/head-1:$P/tail-1"
unset STTY_FAIL
expect_rc raw-fail 4
expect_line raw-fail "ANOMALY session=1 reason=raw-mode"
expect_no_line raw-fail '^VERDICT good'

# --- Case 9: a port that is there but cannot be opened is not a hang -------
run_port_case unopenable 1 "$P/head-1:$P/tail-1" unopenable
expect_rc unopenable 4
expect_line unopenable "ANOMALY session=2 reason=open-failed"
expect_no_line unopenable '^HANG'

if [ "$FAILS" -ne 0 ]; then
    echo "test-lfrc-reset-probe: $FAILS failure(s)"
    exit 1
fi
echo "test-lfrc-reset-probe: all cases passed"
