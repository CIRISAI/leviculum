#!/usr/bin/env bash
# The oracle of the LFRC reset probe driver (#359, scripts/lfrc-reset-probe.sh).
# It drives the driver's live path against a fake board on a pty; no board,
# no flash.
#
# The fake board behaves like the probe image's log ring
# (leviculum-nrf/src/bin/lfrc-reset-probe.rs):
# - a boot's lines are given out once, as soon as someone holds the port;
#   a boot marked `drained` gave them to another reader before the driver;
# - 0x05 gives the stage lines and the `[FW_BUILD]` line again, each with a
#   new ` t=`, and only 0x05 does; `[BOOT_TRACE]` is not reprinted;
# - CMD holds one byte and is polled every 20 ms, so a later byte inside one
#   poll replaces an earlier one, as on the board;
# - 0x01 to 0x04 write the arm's lines and reset: the by-id link goes, and
#   after the driver lets go the next boot of the plan enumerates on a new
#   pty. A plan without a next boot is a board that never comes back;
# - a boot after an arm D reset skips the SoftDevice probe and gives
#   `stage=sd_up` in its place, unless its kind is `dprobe`; kind `sdup`
#   is such a boot as the first of a plan (the board was not power-cycled
#   after an earlier D run), kind `sdup_ret8` one whose enable failed;
# - a boot whose SoftDevice is up answers every arm byte with
#   `stage=refused` and does not reset.
#
# Cases, by these names (each prints PASS or FAIL with its name):
#  1 flash_drained_first_run              6 verdict_needs_boot_after_last_reset
#  2 back_to_back_runs                    7 unopenable_port_is_anomaly
#  3 final_session_start_only             8 bad_boot_states_refused
#  4 final_session_truncated_sd_disable   9 one_open_raw_on_held_fd
#  5 final_session_sd_enable_ok_last     10 stub_fields_match_firmware
# 11 return_s_fraction_good               17 branch_bad_arm
# 12 boot_field_not_numeric               18 branch_no_reset
# 13 port_gone_eof_flash_drained          19 branch_port_stayed
# 14 port_gone_eof_no_boot_after_last_reset
#                                         20 branch_hang_after_clocks
# 15 branch_sd_enable_ret                 21 final_session_truncated_then_clocks_after
# 16 branch_sd_disable_ret
# Arms C and D (go bytes 0x03, 0x04), the two fix directions of #359:
# 22 arm_c_good_runs                      25 arm_d_good_runs
# 23 arm_c_disable_failed                 26 arm_d_hang_after_reset
# 24 arm_c_hang_in_disable                27 arm_d_probe_stage_present
# Arm D runs one session per driver call, and a boot with the SoftDevice up
# refuses every arm (audit 2560, the relay removed):
# 28 arm_d_boots_not_one_refused          31 arm_c_disable_line_missing
# 29 arm_in_sd_up_boot_refused            32 arm_c_sd_enable_failed
# 30 arm_d_sd_up_ret                      33 arm_c_disable_silent_port_stays
# Case 10 runs last: it reads the lines every case before it made the board
# give out.
#
# With LFRC_FAKE_EOF=1 the board ends a reset the way a cdc-acm port does:
# once the driver has read the arm's lines, it closes the pty master, so the
# held descriptor gives end of file and the device node goes with it.
#
# Usage: bash scripts/test-lfrc-reset-probe.sh [driver]
# Needs python3 (the fake board).

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DRIVER="${1:-$ROOT/scripts/lfrc-reset-probe.sh}"
PROBE="$ROOT/leviculum-nrf/src/bin/lfrc-reset-probe.rs"
SERIAL=0123456789ABCDEF

WORK="$(mktemp -d)"
BPID=""
cleanup() {
    [ -n "$BPID" ] && kill "$BPID" 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT
GIVEN="$WORK/given.log"
: >"$GIVEN"

FAILED_CASES=0
CUR=""
CUR_FAILS=0
begin() {
    CUR="$1"
    CUR_FAILS=0
}
fail() {
    echo "  $CUR: $*"
    CUR_FAILS=$((CUR_FAILS + 1))
}
end() {
    if [ "$CUR_FAILS" -eq 0 ]; then
        echo "PASS $CUR"
    else
        echo "FAIL $CUR"
        FAILED_CASES=$((FAILED_CASES + 1))
    fi
}

cat >"$WORK/fakeboard.py" <<'PY'
import ctypes, fcntl, os, select, struct, sys, termios, time
libc = ctypes.CDLL(None, use_errno=True)
IN_OPEN = 0x20
byid, serial, log, given = sys.argv[1:5]
plan = sys.argv[5:]
EOF_MODE = os.environ.get("LFRC_FAKE_EOF") == "1"
FIONREAD = 0x541B
link = os.path.join(byid, "usb-Heltec_T114_%s-if00" % serial)
out = open(log, "a", buffering=1)
gv = open(given, "a", buffering=1)
T0 = time.monotonic()
END = T0 + 90

def ms():
    return int((time.monotonic() - T0) * 1000) + 1

def stages(kind, boot, prev):
    p = "LFRC_PROBE boot=%d stage=" % boot
    hf = 0 if kind == "hfxo0" else 1
    lf = 0 if kind == "lfrc0" else 1
    sp = p if kind != "badboot" else "LFRC_PROBE boot=%dx stage=" % boot
    s = [sp + "start resetreas=0x%08x prev=%s" % (1 if prev == "-" else 4, prev),
         p + "clocks hfxo_ok=%d hfxo_us=210 lfrc_ok=%d lfrc_us=280" % (hf, lf)]
    if kind == "start_only":
        return s[:1]
    if kind == "clocks_vanish":
        return s
    if prev == "D" and kind != "dprobe":
        return s + [p + "sd_up ret=%d" % (8 if kind == "sdup_ret8" else 0),
                    p + "clocks_after hfxo_ok=1 hfxo_us=0 lfrc_ok=1 lfrc_us=0"]
    if kind == "sd_enable_failed":
        return s + [p + "sd_enable_failed ret=4097",
                    p + "clocks_after hfxo_ok=1 hfxo_us=0 lfrc_ok=1 lfrc_us=0"]
    s.append(p + "sd_enable_ok ret=%d" % (8 if kind == "sd_enable_ret" else 0))
    if kind == "enable_ok_vanish":
        return s
    if kind == "trunc_disable":
        return s + ["CUT[INFO!] " + p + "sd_disable_ok re"]
    if kind == "trunc_then_after":
        s.append("CUT[INFO!] " + p + "sd_disable_ok re")
    elif kind == "trunc_joined":
        s.append("CUTJ[INFO!] " + p + "sd_disable_ok re")
    else:
        s.append(p + "sd_disable_ok ret=%d" % (8 if kind == "sd_disable_ret" else 0))
    s.append(p + "clocks_after hfxo_ok=1 hfxo_us=0 lfrc_ok=%d lfrc_us=0"
             % (0 if kind == "after0" else 1))
    return s

def give(bodies):
    text = ""
    for b in bodies:
        if b == "FW":
            b = "[FW_BUILD] git_sha=0123abcd board=t114"
        elif b == "TRACE":
            b = "[BOOT_TRACE] stage=usb_up"
        if b.startswith("CUTJ"):
            # Cut together with its line end: the next line joins it.
            line = b[4:]
            gv.write("CUT %s\n" % line)
            text += line
            continue
        if b.startswith("CUT"):
            line = b[3:]
            gv.write("CUT %s\n" % line)
        else:
            line = "[INFO!] %s t=%d" % (b, ms())
            gv.write(line + "\n")
        text += line + "\r\n"
    return text.encode()

boot = 0
prev = "-"
for kind in plan:
    if kind == "unopenable":
        os.mkdir(link)
        out.write("unopenable\n")
        while time.monotonic() < END:
            time.sleep(0.1)
        sys.exit(0)
    boot += 1
    if kind == "poweron":
        boot, prev = 1, "-"
    if kind == "sdup":
        prev = "D"
    sd_up = prev == "D" and kind not in ("dprobe", "sdup_ret8")
    body = stages(kind, boot, prev)
    m, s = os.openpty()
    name = os.ttyname(s)
    os.close(s)
    os.set_blocking(m, False)
    p = select.poll()
    p.register(m, select.POLLIN | select.POLLHUP)
    ino = libc.inotify_init1(os.O_NONBLOCK)
    libc.inotify_add_watch(ino, name.encode(), IN_OPEN)
    ring = give(["FW"] + body + ["TRACE"])
    if kind == "drained":
        ring = b""
    os.symlink(name, link)
    opens, cmd, banner, arm, vanished, held = 0, 0, False, None, False, False
    closed = False
    while time.monotonic() < END:
        held = not any(ev & select.POLLHUP for _, ev in p.poll(0))
        try:
            buf = os.read(ino, 4096)
        except BlockingIOError:
            buf = b""
        off = 0
        while off < len(buf):
            _, mask, _, ln = struct.unpack_from("iIII", buf, off)
            off += 16 + ln
            opens += bool(mask & IN_OPEN)
        try:
            rx = os.read(m, 4096)
        except OSError:
            rx = b""
        for c in rx:
            if c in (1, 2, 3, 4, 5):
                cmd = c
            elif c == ord("b"):
                banner = True
        if held and ring:
            n = os.write(m, ring)
            ring = ring[n:]
        if vanished or arm:
            if EOF_MODE and arm and not ring:
                # Close the master only once the driver has read every
                # byte: a pty drops what is unread when its master goes.
                sl = os.open(name, os.O_RDONLY | os.O_NOCTTY | os.O_NONBLOCK)
                left = 5.0
                while left > 0:
                    q = struct.unpack("i", fcntl.ioctl(sl, FIONREAD, b"\0" * 4))[0]
                    if q == 0:
                        break
                    time.sleep(0.02)
                    left -= 0.02
                time.sleep(0.1)
                os.close(m)
                os.close(sl)
                closed = True
                out.write("boot=%d master closed\n" % boot)
                time.sleep(0.5)
                break
            if not ring and not vanished and kind != "stay":
                os.unlink(link)
                vanished = True
            if not held:
                break
        elif kind in ("enable_ok_vanish", "clocks_vanish") and held and not ring:
            os.unlink(link)
            vanished = True
            out.write("boot=%d vanished\n" % boot)
        elif cmd == 5:
            raw = not (termios.tcgetattr(m)[3] & (termios.ICANON | termios.ECHO))
            out.write("boot=%d opens=%d raw=%d cmd=05\n" % (boot, opens, raw))
            ring += give(["FW"] + body)
        elif cmd in (1, 2, 3, 4):
            arm = "-ABCD"[cmd]
            out.write("boot=%d arm=%s\n" % (boot, arm))
            tail = []
            if sd_up:
                # The SoftDevice is up: no arm runs here, the board stays.
                ring += give(["LFRC_PROBE boot=%d stage=refused arm=%s reason=sd-up"
                              % (boot, arm)])
                arm = None
                cmd = 0
                time.sleep(0.02)
                continue
            if arm == "C" and kind == "c_hang":
                # Wedged inside sd_softdevice_disable: no line, the port goes
                # and the board never comes back.
                os.unlink(link)
                vanished, arm = True, None
                cmd = 0
                time.sleep(0.02)
                continue
            if arm == "C" and kind == "c_enfail":
                tail.append("LFRC_PROBE boot=%d stage=sd_enable_failed ret=4097" % boot)
            if arm == "C" and kind != "c_noline":
                tail.append("LFRC_PROBE boot=%d stage=c_disable ret=%d us=1830 wait_ms=4711"
                            % (boot, 8 if kind == "c_ret8" else 0))
            if arm == "B":
                cal = "cal_timeout" if kind == "cal_timeout" else "cal_done"
                tail.append("LFRC_PROBE boot=%d stage=%s us=%d"
                            % (boot, cal, 1000000 if cal == "cal_timeout" else 7900))
            said = arm if kind != "bad_arm" else ("B" if arm == "A" else "A")
            tail.append("LFRC_PROBE boot=%d stage=reset arm=%s hfxo_ok=%d lfrc_ok=1"
                        % (boot, said, 0 if kind == "reset0" else 1))
            if kind == "no_reset":
                # The arm is answered with silence; the board stays.
                arm = None
            else:
                ring += give(tail)
        if banner and not arm:
            ring += give(["FW"])
        cmd, banner = 0, False
        time.sleep(0.02)
    os.close(ino)
    if not closed:
        os.close(m)
    if os.path.lexists(link):
        os.unlink(link)
    if not arm or kind in ("enable_ok_vanish", "clocks_vanish"):
        while time.monotonic() < END:
            time.sleep(0.1)
        sys.exit(0)
    prev = arm
    time.sleep(0.3)
PY

stop_board() {
    kill "$BPID" 2>/dev/null
    wait "$BPID" 2>/dev/null
    BPID=""
}

FAKE_EOF=0
start_board() { # <tag> <plan...>
    local tag="$1"
    shift
    BYID="$WORK/$tag-byid"
    BLOG="$WORK/$tag-board.log"
    mkdir -p "$BYID"
    : >"$BLOG"
    LFRC_FAKE_EOF="$FAKE_EOF" python3 -I "$WORK/fakeboard.py" "$BYID" "$SERIAL" "$BLOG" \
        "$GIVEN" "$@" &
    BPID=$!
}

RETURN_S=2
drive() { # <boots> <arm>; sets OUT and RC
    OUT="$(LFRC_PROBE_BYID="$BYID" LFRC_PROBE_SILENCE_S=1 LFRC_PROBE_RETURN_S="$RETURN_S" \
        LFRC_PROBE_QUIET_S=0.3 timeout 60 bash "$DRIVER" "$SERIAL" "$1" "$2" 2>&1)"
    RC=$?
}

show() {
    printf '%s\n' "$OUT" | sed 's/^/    out| /'
}
expect_rc() {
    [ "$RC" = "$1" ] || { fail "exit $RC, want $1"; show; }
}
expect_line() {
    grep -qxF -- "$1" <<<"$OUT" || { fail "no line '$1'"; show; }
}
expect_none() {
    ! grep -qE -- "$1" <<<"$OUT" || { fail "a line matches '$1'"; show; }
}
expect_board() {
    grep -qxF -- "$1" "$BLOG" ||
        { fail "board log has no line '$1'"; sed 's/^/    board| /' "$BLOG"; }
}

# One driver run of <boots> sessions with arm <arm> on a fresh board.
run() { # <tag> <boots> <arm> <plan...>
    local tag="$1" boots="$2" arm="$3"
    shift 3
    start_board "$tag" "$@"
    drive "$boots" "$arm"
    stop_board
}

# A run that must end in ANOMALY session=<k> reason=<why>, with the reset of
# that session not counted.
expect_anomaly() { # <session> <reason>
    expect_rc 4
    expect_line "ANOMALY session=$1 reason=$2"
    expect_none '^(VERDICT|HANG)'
}

begin flash_drained_first_run
run drained 1 A drained good
expect_rc 0
expect_line "COUNT arm=A resets=1 good_boots=2"
expect_line "VERDICT good"
end

begin back_to_back_runs
start_board b2b good good good
drive 1 A
expect_rc 0
expect_line "VERDICT good"
drive 1 B
expect_rc 0
expect_line "RESULT session=1 boot=2 arm=B next_boot=3 outcome=good"
expect_line "VERDICT good"
stop_board
end

begin final_session_start_only
run startonly 1 A good start_only
expect_anomaly 1 incomplete-boot
expect_line "COUNT arm=A resets=0 good_boots=1"
end

begin final_session_truncated_sd_disable
run trunc 1 A good trunc_disable
expect_anomaly 1 incomplete-boot
expect_line "COUNT arm=A resets=0 good_boots=1"
end

begin final_session_sd_enable_ok_last
run vanish 1 A good enable_ok_vanish
expect_rc 3
expect_line "HANG session=1 boot=2"
expect_none '^(VERDICT|ANOMALY)'
end

begin verdict_needs_boot_after_last_reset
run nolast1 1 A good
expect_rc 3
expect_line "HANG session=1 boot=2"
expect_none '^VERDICT'
run nolast2 2 B good good
expect_rc 3
expect_line "HANG session=2 boot=3"
expect_line "COUNT arm=B resets=1 good_boots=2"
expect_none '^VERDICT'
end

begin unopenable_port_is_anomaly
run unopen1 1 A unopenable
expect_anomaly 1 open-failed
run unopen2 1 A good unopenable
expect_anomaly 1 open-failed
end

begin bad_boot_states_refused
for sub in sd_enable_failed:A:sd-enable-failed hfxo0:A:hfxo-failed \
    lfrc0:A:lfrc-failed cal_timeout:B:cal-timeout after0:A:clocks-after-failed \
    reset0:A:reset-clocks; do
    IFS=: read -r kind arm why <<<"$sub"
    run "bad-$kind" 1 "$arm" "$kind" good
    expect_anomaly 1 "$why"
done
# The same judge holds for the boot after a reset, and a boot that does not
# follow the reset (a power cycle in between) is no outcome of it.
run bad-after 1 A good hfxo0
expect_anomaly 1 hfxo-failed
run bad-poweron 1 A good poweron
expect_anomaly 1 boot-sequence
end

begin one_open_raw_on_held_fd
run once 1 A good good
expect_rc 0
expect_board "boot=1 opens=1 raw=1 cmd=05"
expect_board "boot=1 arm=A"
expect_board "boot=2 opens=1 raw=1 cmd=05"
end

begin return_s_fraction_good
RETURN_S=2.5
run fraction 1 A good good
RETURN_S=2
expect_rc 0
expect_line "VERDICT good"
# A seconds value that is no number is a usage error, not a verdict.
for bad in RETURN_S=2,5 SILENCE_S=x QUIET_S=0.5s; do
    OUT="$(env "LFRC_PROBE_$bad" LFRC_PROBE_BYID="$WORK/none" \
        timeout 10 bash "$DRIVER" "$SERIAL" 1 A 2>&1)"
    RC=$?
    expect_rc 2
    expect_none '^(VERDICT|HANG|ANOMALY)'
done
end

# A boot= that is not all digits is refused by name, whether the first boot
# or the boot after the reset carries it; it is never counted or computed on.
begin boot_field_not_numeric
run badboot1 1 A badboot good
expect_anomaly 1 bad-boot-field
run badboot2 1 A good badboot
expect_anomaly 1 bad-boot-field
end

begin port_gone_eof_flash_drained
FAKE_EOF=1
run eofdrained 1 A drained good
FAKE_EOF=0
expect_rc 0
expect_line "COUNT arm=A resets=1 good_boots=2"
expect_line "VERDICT good"
expect_board "boot=1 master closed"
end

begin port_gone_eof_no_boot_after_last_reset
FAKE_EOF=1
run eofnolast1 1 A good
expect_rc 3
expect_line "HANG session=1 boot=2"
expect_none '^(VERDICT|ANOMALY)'
expect_board "boot=1 master closed"
run eofnolast2 2 B good good
FAKE_EOF=0
expect_rc 3
expect_line "HANG session=2 boot=3"
expect_line "COUNT arm=B resets=1 good_boots=2"
expect_none '^(VERDICT|ANOMALY)'
end

begin branch_sd_enable_ret
run br-enret 1 A sd_enable_ret good
expect_anomaly 1 sd-enable-ret
end

begin branch_sd_disable_ret
run br-disret 1 A sd_disable_ret good
expect_anomaly 1 sd-disable-ret
end

begin branch_bad_arm
run br-badarm 1 A bad_arm good
expect_anomaly 1 bad-arm
end

begin branch_no_reset
run br-noreset 1 B no_reset good
expect_anomaly 1 no-reset
end

begin branch_port_stayed
run br-stayed 1 A stay good
expect_anomaly 1 port-stayed
end

begin branch_hang_after_clocks
run br-clocks 1 A good clocks_vanish
expect_rc 3
expect_line "HANG session=1 boot=2"
expect_none '^(VERDICT|ANOMALY)'
end

# A cut sd_disable_ok line is no sd_disable_ok, also when a complete
# clocks_after follows it: on its own line, or joined to it because the cut
# took the line end too.
begin final_session_truncated_then_clocks_after
run truncafter 1 A good trunc_then_after
expect_anomaly 1 incomplete-boot
expect_line "COUNT arm=A resets=0 good_boots=1"
run truncjoined 1 A good trunc_joined
expect_anomaly 1 incomplete-boot
expect_line "COUNT arm=A resets=0 good_boots=1"
end

# Arm C, direction (a): the firmware disables the SoftDevice before its
# reset. A good C session shows `c_disable ret=0` and a normal good boot after.
begin arm_c_good_runs
run c-good 2 C good good good
expect_rc 0
expect_line "RESULT session=2 boot=2 arm=C next_boot=3 outcome=good"
expect_line "COUNT arm=C resets=2 good_boots=3"
expect_line "VERDICT good"
end

begin arm_c_disable_failed
run c-ret 1 C c_ret8 good
expect_anomaly 1 c-disable-ret
expect_line "COUNT arm=C resets=0 good_boots=1"
end

# The disable never returns: no c_disable line, the port goes and stays gone.
# The hang is in the boot that ran the arm, and the RESULT names the arm.
begin arm_c_hang_in_disable
run c-hang 1 C c_hang
expect_rc 3
expect_line "RESULT session=1 boot=1 arm=C outcome=hang"
expect_line "HANG session=1 boot=1"
expect_none '^(VERDICT|ANOMALY)'
end

# Arm D, direction (b): after a reset during a calibration the next boot
# skips the probe and enables the SoftDevice once.
begin arm_d_good_runs
run d-good 1 D good good
expect_rc 0
expect_line "RESULT session=1 boot=1 arm=D next_boot=2 outcome=good"
expect_line "COUNT arm=D resets=1 good_boots=2"
expect_line "VERDICT good"
end

begin arm_d_hang_after_reset
run d-hang 1 D good clocks_vanish
expect_rc 3
expect_line "HANG session=1 boot=2"
expect_none '^(VERDICT|ANOMALY)'
end

begin arm_d_probe_stage_present
run d-probe 1 D good dprobe
expect_anomaly 1 probe-not-skipped
end

# Arm D is one session per driver call: the boot after a D reset has the
# SoftDevice up and takes no arm, so a second session needs a power cycle,
# which is the bench's, not the driver's.
begin arm_d_boots_not_one_refused
for n in 2 3; do
    OUT="$(LFRC_PROBE_BYID="$WORK/none" timeout 10 bash "$DRIVER" "$SERIAL" "$n" D 2>&1)"
    RC=$?
    expect_rc 2
    expect_none '^(VERDICT|HANG|ANOMALY|RESULT)'
done
end

# A boot with the SoftDevice up (here the first boot is one after a D reset)
# answers any arm byte with `stage=refused` and stays; the driver names it.
begin arm_in_sd_up_boot_refused
for arm in A B C D; do
    run "sdup-$arm" 1 "$arm" sdup good
    expect_anomaly 1 arm-in-sd-up-boot
    expect_line "COUNT arm=$arm resets=0 good_boots=1"
done
end

begin arm_d_sd_up_ret
run d-upret 1 D good sdup_ret8
expect_anomaly 1 sd-up-ret
expect_line "COUNT arm=D resets=0 good_boots=1"
end

begin arm_c_disable_line_missing
run c-noline 1 C c_noline good
expect_anomaly 1 c-disable-missing
end

begin arm_c_sd_enable_failed
run c-enfail 1 C c_enfail good
expect_anomaly 1 sd-enable-failed
end

# The C byte went out, no c_disable line came within the silence window and
# the port stayed: the board may hang inside sd_softdevice_disable with USB
# still enumerated. That is its own outcome, not no-reset.
begin arm_c_disable_silent_port_stays
run c-silent 1 C no_reset good
expect_anomaly 1 c-disable-silent
expect_none 'reason=no-reset'
end

# Every stage line the fake board gave out in the cases above carries exactly
# the fields the header table of the probe source lists for its stage, and
# every stage of the table was given out at least once.
begin stub_fields_match_firmware
declare -A TABLE=()
bt=$'\x60'
while IFS= read -r row; do
    stage="$(sed -E "s/^\/\/! \\| ${bt}stage=([a-z_]+)${bt}.*/\\1/" <<<"$row")"
    TABLE[$stage]="$(awk -F'|' '{print $3}' <<<"$row" | grep -oE "${bt}[a-z_]+=${bt}" |
        tr -d "${bt}=" | sort | tr '\n' ' ')"
done < <(grep -E "^//! \\| ${bt}stage=[a-z_]+${bt}" "$PROBE")
[ "${#TABLE[@]}" -ge 12 ] || fail "read ${#TABLE[@]} stage rows from $PROBE, want 12"
# The fields of one given line, sorted, without stage= and t=.
fields_of() {
    sed -E 's/^.*LFRC_PROBE //; s/ t=[0-9]+$//' <<<"$1" | tr ' ' '\n' |
        grep -oE '^[a-z_]+=' | tr -d '=' | grep -vx stage | sort | tr '\n' ' '
}
check_line() { # <line>; 0 when it matches the table
    local st
    st="$(grep -oE 'stage=[a-z_]+' <<<"$1" | head -n1)"
    st="${st#stage=}"
    [ -n "${TABLE[$st]+set}" ] && [ "$(fields_of "$1")" = "${TABLE[$st]}" ]
}
# Positive control: the comparison sees a field too many and one missing.
check_line "[INFO!] LFRC_PROBE boot=1 stage=start resetreas=0x1 prev=- arm=A t=5" &&
    fail "the comparison accepts a field the table does not list"
check_line "[INFO!] LFRC_PROBE boot=1 stage=clocks hfxo_ok=1 lfrc_ok=1 t=5" &&
    fail "the comparison accepts a line without two table fields"
declare -A SEEN=()
while IFS= read -r line; do
    case "$line" in CUT\ * | *"LFRC_PROBE "*) ;; *) continue ;; esac
    [ "${line#CUT }" = "$line" ] || continue
    st="$(grep -oE 'stage=[a-z_]+' <<<"$line" | head -n1)"
    SEEN[${st#stage=}]=1
    check_line "$line" || fail "fields differ from the table: $line (table: ${TABLE[${st#stage=}]:-none})"
done <"$GIVEN"
for st in "${!TABLE[@]}"; do
    [ -n "${SEEN[$st]+set}" ] || fail "no case made the board give a stage=$st line"
done
end

if [ "$FAILED_CASES" -ne 0 ]; then
    echo "test-lfrc-reset-probe: $FAILED_CASES case(s) failed"
    exit 1
fi
echo "test-lfrc-reset-probe: all cases passed"
