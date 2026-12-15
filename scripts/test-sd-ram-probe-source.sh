#!/usr/bin/env bash
# Source checks for the SD RAM probe's shipped-config measurements (#359).
# The probe is no_std firmware, so its host-side test reads its source.
# Five cases, each named on its FAIL line:
#
#   sd_ram_probe_uses_the_shipped_config
#       ble/mod.rs has `pub fn shipped_ble_cfgs`, built from the same
#       CONN_GAP / CONN_GATT / role_count_cfg() / gap_device_name_cfg() /
#       ATTR_TAB_SIZE the firmware's sd_config() enables with, each value
#       in the entry of its own config id (a value under the wrong id makes
#       sd_ble_cfg_set read it as another struct), both conn configs under
#       APP_CONN_CFG_TAG (the tag nrf-softdevice opens connections on), and the
#       probe's `fn measure_shipped` takes its configs from it and from
#       `ble::CLOCK_CFG`, with no config struct literal or value field
#       of its own.
#   sd_ram_probe_measures_at_sretained
#       a code line prints `SD_MEASURE case=shipped_at_sretained` with
#       base_in=, ret= and base_out=; measure_shipped hands the in-out
#       parameter, seeded from its base_in, to sd_ble_enable; main runs it
#       with the base linked_ram_origin() (= __sretained).
#   sd_ram_probe_measures_below_requirement
#       a code line prints `SD_MEASURE case=shipped_below_requirement`
#       with the same fields; main runs measure_shipped with
#       below_requirement(..) of the first reading, which steps 0x100 below
#       base_out on success and below 0x20005da0 otherwise.
#   sd_ram_probe_recipe_exists
#       the Justfile has `flash-t114-sd-ram-probe PORT` running
#       `LEVICULUM_FLASH_ONLY={{PORT}} bash scripts/nrf-flash.sh sd-ram-probe bsp-t114`.
#   sd_ram_probe_source_check_is_gated
#       `nrf-shellcheck` lists this script, and a recipe that `guards` depends
#       on runs `bash scripts/test-sd-ram-probe-source.sh`: a check no gate
#       calls holds nothing.
#
# Usage: bash scripts/test-sd-ram-probe-source.sh [probe.rs] [ble/mod.rs] [Justfile]

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
probe="${1:-$ROOT/leviculum-nrf/src/bin/sd-ram-probe.rs}"
ble="${2:-$ROOT/leviculum-nrf/src/ble/mod.rs}"
justfile="${3:-$ROOT/Justfile}"

fails=0
fail() {
    echo "FAIL $1: $2"
    fails=$((fails + 1))
}

# The body of a top-level `fn NAME`, from its signature to the first `}` in
# column 0, comment lines dropped.
fn_body() {
    awk -v name="$2" '
        $0 ~ "^(pub )?fn " name "\\(" { on = 1 }
        on { print }
        on && /^}/ { exit }
    ' "$1" | grep -vE '^[[:space:]]*//'
}

code_of() { grep -vE '^[[:space:]]*//' "$1"; }

# --- sd_ram_probe_uses_the_shipped_config
c=sd_ram_probe_uses_the_shipped_config
acc="$(fn_body "$ble" shipped_ble_cfgs)"
if [ -z "$acc" ]; then
    fail $c "ble/mod.rs has no pub fn shipped_ble_cfgs"
else
    grep -qE '^pub fn shipped_ble_cfgs\(' <<<"$acc" || fail $c "shipped_ble_cfgs is not pub"
    # The five shipped values, in the order nrf-softdevice registers them.
    prev=0
    for item in CONN_GAP CONN_GATT 'role_count_cfg()' 'gap_device_name_cfg()' ATTR_TAB_SIZE; do
        n="$(grep -nF -- "$item" <<<"$acc" | head -1 | cut -d: -f1)"
        if [ -z "$n" ]; then
            fail $c "shipped_ble_cfgs does not use $item"
        elif [ "$n" -le "$prev" ]; then
            fail $c "shipped_ble_cfgs uses $item out of registration order"
        else
            prev="$n"
        fi
    done
    # Each entry of the array, keyed by the config id that opens it: the id
    # on a line of its own, then the struct up to the next id.
    entries="$(awk '
        /^[[:space:]]*raw::BLE_[A-Z_]+,[[:space:]]*$/ { id = $0; sub(/^[[:space:]]*raw::/, "", id); sub(/,.*/, "", id); next }
        id != "" { print id "\t" $0 }
    ' <<<"$acc")"
    entry_of() { awk -F'\t' -v id="$1" '$1 == id { print $2 }' <<<"$entries"; }
    for pair in \
        'BLE_CONN_CFGS_BLE_CONN_CFG_GAP|gap_conn_cfg: CONN_GAP,' \
        'BLE_CONN_CFGS_BLE_CONN_CFG_GATT|gatt_conn_cfg: CONN_GATT,' \
        'BLE_GAP_CFGS_BLE_GAP_CFG_ROLE_COUNT|role_count_cfg: role_count_cfg(),' \
        'BLE_GAP_CFGS_BLE_GAP_CFG_DEVICE_NAME|device_name_cfg: gap_device_name_cfg(),' \
        'BLE_GATTS_CFGS_BLE_GATTS_CFG_ATTR_TAB_SIZE|attr_tab_size: ATTR_TAB_SIZE,'; do
        id="${pair%%|*}"
        want="${pair#*|}"
        n="$(grep -cE "^[[:space:]]*raw::$id,[[:space:]]*\$" <<<"$acc")"
        if [ "$n" -ne 1 ]; then
            fail $c "shipped_ble_cfgs names raw::$id $n times, not once"
            continue
        fi
        grep -qF -- "$want" <<<"$(entry_of "$id")" || fail $c "the $id entry does not carry $want"
    done
    for id in BLE_CONN_CFGS_BLE_CONN_CFG_GAP BLE_CONN_CFGS_BLE_CONN_CFG_GATT; do
        grep -qF 'conn_cfg_tag: APP_CONN_CFG_TAG,' <<<"$(entry_of "$id")" ||
            fail $c "the $id entry is not under conn_cfg_tag: APP_CONN_CFG_TAG"
    done
fi
sdc="$(fn_body "$ble" sd_config)"
for item in 'Some(CONN_GAP)' 'Some(CONN_GATT)' 'Some(ATTR_TAB_SIZE)' 'Some(role_count_cfg())' 'Some(gap_device_name_cfg())'; do
    grep -qF -- "$item" <<<"$sdc" || fail $c "sd_config no longer enables $item, the accessor's source"
done
ms="$(fn_body "$probe" measure_shipped)"
if [ -z "$ms" ]; then
    fail $c "the probe has no fn measure_shipped"
else
    grep -qF 'ble::shipped_ble_cfgs()' <<<"$ms" || fail $c "measure_shipped does not take its configs from ble::shipped_ble_cfgs()"
    grep -qF 'ble::CLOCK_CFG' <<<"$ms" || fail $c "measure_shipped does not enable with ble::CLOCK_CFG"
    own="$(grep -nE 'raw::(ble_[a-z_]*_t|nrf_clock_lf_cfg_t)[[:space:]]*\{|(conn_count|event_length|att_mtu|attr_tab_size|periph_role_count|central_role_count|central_sec_count|adv_set_count|max_len|rc_ctiv|source)[[:space:]]*:' <<<"$ms")"
    [ -z "$own" ] || fail $c "measure_shipped defines config values of its own: $own"
fi

# --- the line checks share this
line_has() { # case-name label
    local cname="$1" label="$2" lines
    lines="$(code_of "$probe" | grep -F "\"SD_MEASURE case=$cname ")"
    if [ -z "$lines" ]; then
        fail "$label" "no code line prints SD_MEASURE case=$cname"
        return
    fi
    for f in base_in= ret= base_out=; do
        grep -qF -- " $f" <<<"$lines" || fail "$label" "the case=$cname line does not print $f"
    done
}

main_body="$(awk '/^async fn main\(/ { on = 1 } on { print } on && /^}/ { exit }' "$probe" | grep -vE '^[[:space:]]*//')"

# --- sd_ram_probe_measures_at_sretained
c=sd_ram_probe_measures_at_sretained
line_has shipped_at_sretained $c
grep -qE 'let mut base_out: u32 = base_in;' <<<"$ms" || fail $c "measure_shipped does not seed the in-out parameter from base_in"
grep -qF 'sd_ble_enable(&mut base_out)' <<<"$ms" || fail $c "measure_shipped does not hand base_out to sd_ble_enable"
grep -qF 'sd_ble_cfg_set(id, cfg, base_in)' <<<"$ms" || fail $c "measure_shipped does not register the configs against base_in"
grep -qE 'let at_sretained = measure_shipped\(linked_ram_origin\(\)\);' <<<"$main_body" || fail $c "main does not measure at linked_ram_origin() (= __sretained)"
lro="$(fn_body "$probe" linked_ram_origin)"
grep -qF 'addr_of!(__sretained)' <<<"$lro" || fail $c "linked_ram_origin is not __sretained"

# --- sd_ram_probe_measures_below_requirement
c=sd_ram_probe_measures_below_requirement
line_has shipped_below_requirement $c
grep -qE 'let below = measure_shipped\(below_requirement\(&at_sretained\)\);' <<<"$main_body" || fail $c "main does not measure at below_requirement(&at_sretained)"
grep -qE '^const BELOW_STEP: u32 = 0x100;' "$probe" || fail $c "no const BELOW_STEP: u32 = 0x100"
grep -qE '^const REQUIREMENT_FALLBACK: u32 = 0x2000_5da0;' "$probe" || fail $c "no const REQUIREMENT_FALLBACK: u32 = 0x2000_5da0"
br="$(fn_body "$probe" below_requirement)"
if [ -z "$br" ]; then
    fail $c "the probe has no fn below_requirement"
else
    grep -qE 'if r\.ret == raw::NRF_SUCCESS' <<<"$br" || fail $c "below_requirement does not take the printed requirement on success"
    grep -qF 'r.base_out' <<<"$br" || fail $c "below_requirement does not read base_out"
    grep -qF 'REQUIREMENT_FALLBACK' <<<"$br" || fail $c "below_requirement has no fallback for a failed first measurement"
    grep -qF 'BELOW_STEP' <<<"$br" || fail $c "below_requirement does not step BELOW_STEP down"
fi

# --- sd_ram_probe_recipe_exists
c=sd_ram_probe_recipe_exists
recipe="$(awk '/^flash-t114-sd-ram-probe PORT:/ { on = 1; print; next } on && /^[^[:space:]]/ { exit } on { print }' "$justfile")"
if [ -z "$recipe" ]; then
    fail $c "the Justfile has no recipe flash-t114-sd-ram-probe PORT"
else
    grep -qF 'LEVICULUM_FLASH_ONLY={{PORT}} bash scripts/nrf-flash.sh sd-ram-probe bsp-t114' <<<"$recipe" ||
        fail $c "the recipe does not run nrf-flash.sh sd-ram-probe bsp-t114 for {{PORT}}"
fi

# --- sd_ram_probe_source_check_is_gated
c=sd_ram_probe_source_check_is_gated
me=scripts/test-sd-ram-probe-source.sh
# Recipe bodies as "recipe<TAB>line", the recipe being the last header seen.
bodies="$(awk '
    /^[a-z][a-z0-9-]*( [^:]*)?:/ { r = $0; sub(/[ :].*/, "", r); print r "\t" $0; next }
    /^[^[:space:]#]/ { r = "" }
    r != "" && /^[[:space:]]/ { print r "\t" $0 }
' "$justfile")"
awk -F'\t' '$1 == "nrf-shellcheck" { print $2 }' <<<"$bodies" | grep -qE "(^|[[:space:]])$me([[:space:]]|\$)" ||
    fail $c "nrf-shellcheck does not list $me"
guard_deps=" $(awk -F'\t' '$1 == "guards" && $2 ~ /^guards:/ { sub(/^guards:/, "", $2); print $2; exit }' <<<"$bodies") "
callers="$(awk -F'\t' -v me="bash $me" 'index($2, me) && $2 !~ /^[[:space:]]*#/ { print $1 }' <<<"$bodies" | sort -u)"
gated=""
for r in $callers; do
    case "$guard_deps" in *" $r "*) gated="$r" ;; esac
done
[ -n "$gated" ] || fail $c "no recipe that guards runs calls bash $me (callers: ${callers:-none})"

if [ "$fails" -gt 0 ]; then
    echo "test-sd-ram-probe-source: $fails failure(s)"
    exit 1
fi
echo "test-sd-ram-probe-source: 5 cases ok"
