#!/usr/bin/env bash
# Source check for the LFRC reset probe (#359): the probe is no_std firmware,
# so its host-side test reads its source. One case, lfrc_probe_source_check:
#
#   1. No string literal in leviculum-nrf/src/bin/lfrc-reset-probe.rs carries
#      a go byte (0x01 to 0x04 arms A to D, 0x05 reprint), neither as the
#      raw byte nor as an escape. A tty that echoes would otherwise hand the
#      probe's own text back to it as a command (audit 2551 finding 5). A
#      positive control shows the check sees each of the five escaped.
#   2. Every row of the header table that names a `stage=<name>` line is
#      emitted by the code: some code line (not a comment) holds a string
#      literal with `stage=<name>`, and that same line carries every field
#      the row lists. The table is the contract the host driver is tested
#      against (audit 2551 finding 7), so a field the code does not print
#      fails here, not on the bench.
#   3. The Justfile has the recipe `flash-t114-lfrc-reset-probe PORT`.
#   4. The header's command table has a row for each go byte 0x01 to 0x05,
#      the code defines each of them, and the line table has a row for every
#      stage the driver (scripts/lfrc-reset-probe.sh) reads, arm C's
#      `c_disable`, arm D's `sd_up` and the refusal `refused` among them.
#
# Usage: bash scripts/test-lfrc-probe-source.sh [probe.rs] [Justfile]
# The two arguments let a case run against other files; the defaults are
# the tree's own.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
probe="${1:-$ROOT/leviculum-nrf/src/bin/lfrc-reset-probe.rs}"
justfile="${2:-$ROOT/Justfile}"

fails=0
fail() {
    echo "FAIL lfrc_probe_source_check: $*"
    fails=$((fails + 1))
}

if [ ! -f "$probe" ]; then
    fail "no probe source at $probe"
else
    # 1. Go bytes, raw anywhere in the file, or escaped inside a literal.
    raw="$(LC_ALL=C grep -c $'[\x01-\x05]' "$probe")"
    [ "$raw" = 0 ] || fail "$raw line(s) of $probe carry a raw go byte"
    escaped_in() { LC_ALL=C grep -nE '"[^"]*\\(x0[1-5]|u\{0*[1-5]\})' "$1"; }
    escaped="$(escaped_in "$probe")"
    [ -z "$escaped" ] || fail "a string literal escapes a go byte: $escaped"
    ctl="$(mktemp)"
    for n in 1 2 3 4 5; do
        printf 'let s = "go\\x0%s";\n' "$n" >"$ctl"
        [ -n "$(escaped_in "$ctl")" ] || fail "positive control: \\x0$n in a literal not seen"
    done
    rm -f "$ctl"

    # 2. The header table's stage rows against the code lines. `bt` is the
    # backtick the table quotes its names with.
    bt=$'\x60'
    rows="$(grep -E "^//! \\| ${bt}stage=[a-z_]+${bt}" "$probe")"
    [ -n "$rows" ] || fail "the header has no table row of the form //! | \`stage=<name>\` | ..."
    code="$(grep -vE '^[[:space:]]*//' "$probe")"
    while IFS= read -r row; do
        [ -n "$row" ] || continue
        stage="$(sed -E "s/^\/\/! \\| ${bt}stage=([a-z_]+)${bt}.*/\\1/" <<<"$row")"
        fields_col="$(awk -F'|' '{print $3}' <<<"$row")"
        mapfile -t fields < <(grep -oE "${bt}[a-z_]+=${bt}" <<<"$fields_col" | tr -d "$bt")
        lines="$(grep -E "\"[^\"]*stage=${stage}( |\")" <<<"$code")"
        if [ -z "$lines" ]; then
            fail "stage=$stage is in the table but no code line prints it"
            continue
        fi
        for f in "${fields[@]}"; do
            grep -qF -- "$f" <<<"$lines" ||
                fail "stage=$stage: the table lists $f, the line that prints it does not"
        done
    done <<<"$rows"
fi

# 4. Every go byte has its command row and its constant, and every stage
# the driver reads has its line row.
if [ -f "$probe" ]; then
    for n in 1 2 3 4 5; do
        grep -qE "^//! \\| 0x0$n \\|" "$probe" || fail "the command table has no row 0x0$n"
        grep -qE "^const CMD_[A-Z_]+: u8 = 0x0$n;" "$probe" || fail "no command constant = 0x0$n"
    done
    for st in start clocks sd_enable_ok sd_enable_failed sd_disable_ok clocks_after \
        cal_done cal_timeout reset c_disable sd_up refused; do
        grep -qE "^//! \\| \`stage=$st\` \\|" "$probe" || fail "the line table has no row stage=$st"
    done
fi

# 3. The recipe.
grep -qE '^flash-t114-lfrc-reset-probe PORT:' "$justfile" ||
    fail "$justfile has no recipe flash-t114-lfrc-reset-probe PORT"

if [ "$fails" -ne 0 ]; then
    echo "lfrc_probe_source_check: FAILED ($fails)"
    exit 1
fi
echo "lfrc_probe_source_check: ok"
