//! LV-1006 order A2: the board of the heap instrument is the firmware's.
//!
//! `leviculum-core/tests/board_call_transient.rs` measures one core call on
//! `make_capped_board`, which makes every registration the nRF firmware
//! makes on its node: the interface setup and the loop's mirrors in
//! `leviculum-nrf/src/node_loop.rs`, the ingress table in
//! `leviculum-nrf/firmware/src/iface_bytes.rs`, and the announce cap in
//! `leviculum-nrf/src/lora.rs`. Audit 2516 found the instrument measuring a
//! board without that cap, the cheap branch of every relay rebroadcast.
//! This pins that each nRF board's firmware and `make_capped_board` make
//! every `node.register_*` and `node.set_interface_*` call equally often,
//! unless the call is listed here with the reason it needs none: a call the
//! firmware gains, or a second call of a known name on another interface
//! (audit 2526 finding 3), turns it red. The boards are rak4631 and t114
//! (the shared `node_loop.rs`), `solarnode` and `t1000e` (their own copies
//! of the setup, audit 2526 finding 4), each read together with `lora.rs`
//! and `iface_bytes.rs`. The builder chain and the arguments are not
//! compared.
//!
//! Lives in leviculum-std because leviculum-nrf cross-compiles to thumbv7em
//! and cannot run host tests, as `nrf_boot_no_spin.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Firmware calls the instrument deliberately does not make, with why.
const NOT_MIRRORED: &[(&str, &str)] = &[(
    "set_interface_duty_hold",
    "lora.rs mirrors the duty hold only on a change and it starts off, so a \
     board that has not run out of airtime has made no such call",
)];

/// How often each `node.register_*` and `node.set_interface_*` call is made
/// in the text of `src`, by name, comment lines skipped.
fn node_calls(src: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for line in src.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find("node.") {
            let after = &rest[at + "node.".len()..];
            let name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if (name.starts_with("register_") || name.starts_with("set_interface_"))
                && after[name.len()..].starts_with('(')
            {
                *found.entry(name).or_insert(0) += 1;
            }
            rest = after;
        }
    }
    found
}

/// The body of `fn name` in `src`, from its signature to its closing brace.
fn fn_body<'a>(src: &'a str, name: &str) -> &'a str {
    let sig = format!("fn {name}(");
    let start = src
        .find(&sig)
        .unwrap_or_else(|| panic!("no `{sig}` in the instrument"));
    let open = start + src[start..].find('{').expect("a body");
    let mut depth = 0usize;
    for (i, c) in src[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[start..open + i + 1];
                }
            }
            _ => {}
        }
    }
    panic!("`{sig}` has no closing brace");
}

/// The calls that `firmware` and `instrument` (the body of
/// `make_capped_board`) make a different number of times, `NOT_MIRRORED`
/// excused: a call the instrument does not make, makes less often (a second
/// call of a known name on another interface), or makes more often.
fn unmirrored(firmware: &BTreeMap<String, usize>, instrument: &str) -> Vec<String> {
    let mirrored = node_calls(instrument);
    let count = |calls: &BTreeMap<String, usize>, name: &str| calls.get(name).copied().unwrap_or(0);
    let mut names: Vec<&String> = firmware.keys().chain(mirrored.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|c| {
            count(firmware, c) != count(&mirrored, c) && !NOT_MIRRORED.iter().any(|(n, _)| n == c)
        })
        .cloned()
        .collect()
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The files every nRF board's node setup shares: the announce cap and the
/// ingress table.
const SHARED: [&str; 2] = [
    "leviculum-nrf/src/lora.rs",
    "leviculum-nrf/firmware/src/iface_bytes.rs",
];

/// Each nRF board and the file that configures its node: rak4631 and t114
/// go through `node_loop::build_node`, solarnode and t1000e carry their own
/// copy of the setup.
const BOARDS: [(&str, &str); 3] = [
    ("rak4631+t114", "leviculum-nrf/src/node_loop.rs"),
    ("solarnode", "leviculum-nrf/src/bin/solarnode.rs"),
    ("t1000e", "leviculum-nrf/src/bin/t1000e.rs"),
];

/// The calls of one board's firmware: its own file and the shared ones.
fn board_calls(own: &str) -> BTreeMap<String, usize> {
    let mut firmware = BTreeMap::new();
    for rel in std::iter::once(own).chain(SHARED) {
        for (name, n) in node_calls(&read(rel)) {
            *firmware.entry(name).or_insert(0) += n;
        }
    }
    firmware
}

#[test]
fn every_firmware_node_registration_has_its_counterpart_in_the_instrument() {
    let instrument = read("leviculum-core/tests/board_call_transient.rs");
    let instrument = fn_body(&instrument, "make_capped_board");
    let mut faults = Vec::new();
    for (board, own) in BOARDS {
        let firmware = board_calls(own);
        // The calls this test was written against: an empty or moved file
        // must not pass by reading nothing.
        for known in [
            "set_interface_name",
            "set_interface_online",
            "register_interface_bitrate",
            "set_interface_ingress_control",
        ] {
            assert!(
                firmware.contains_key(known),
                "{board}: the firmware files no longer make `node.{known}`: {firmware:?}"
            );
        }
        let differ = unmirrored(&firmware, instrument);
        if !differ.is_empty() {
            let mirrored = node_calls(instrument);
            let counts: Vec<String> = differ
                .iter()
                .map(|c| {
                    format!(
                        "{c}: firmware {} instrument {}",
                        firmware.get(c).copied().unwrap_or(0),
                        mirrored.get(c).copied().unwrap_or(0)
                    )
                })
                .collect();
            faults.push(format!("{board} ({own}): {counts:?}"));
        }
    }
    assert!(
        faults.is_empty(),
        "the firmware configures its node with calls `make_capped_board` \
         (leviculum-core/tests/board_call_transient.rs) does not make equally often; \
         make them there, or list them in NOT_MIRRORED with the reason: {faults:#?}"
    );
}

/// Positive control: a call the firmware gains is found, and one the
/// instrument makes or `NOT_MIRRORED` excuses is not reported.
#[test]
fn a_new_firmware_registration_is_reported() {
    let firmware = node_calls(
        "    node.set_interface_name(0, n);\n    // node.set_interface_mtu(0, 1);\n    \
         node.set_interface_new_knob(1, true);\n    node.set_interface_duty_hold(1, h);\n",
    );
    let instrument = "fn make_capped_board() {\n    node.set_interface_name(SERIAL, s);\n}\n";
    assert_eq!(
        unmirrored(&firmware, fn_body(instrument, "make_capped_board")),
        vec!["set_interface_new_knob".to_string()]
    );
}

/// Control of order 2531: the firmware registers a bitrate for interfaces 1
/// and 2, the instrument only LoRa's; the name is known to both, so only
/// the count tells, and the extra call is reported by name. The other way
/// round, an instrument that makes a call more often than the firmware, is
/// reported too.
#[test]
fn a_known_call_made_more_often_is_reported() {
    let firmware = node_calls(
        "    node.register_interface_bitrate(1, lora);\n    \
         node.register_interface_bitrate(2, ble);\n",
    );
    assert_eq!(firmware.get("register_interface_bitrate"), Some(&2));
    let instrument = "fn make_capped_board() {\n    node.register_interface_bitrate(LORA, b);\n}\n";
    assert_eq!(
        unmirrored(&firmware, fn_body(instrument, "make_capped_board")),
        vec!["register_interface_bitrate".to_string()]
    );
    let one = node_calls("    node.register_interface_bitrate(1, lora);\n");
    let twice = "fn make_capped_board() {\n    node.register_interface_bitrate(LORA, b);\n    \
                 node.register_interface_bitrate(BLE, b);\n}\n";
    assert_eq!(
        unmirrored(&one, fn_body(twice, "make_capped_board")),
        vec!["register_interface_bitrate".to_string()]
    );
}

/// The firmware gains a cap on a second interface; the instrument registers
/// only LoRa's. The check must report the new call.
#[test]
fn audit_a_second_bitrate_registration_is_reported() {
    let firmware = node_calls(
        "    node.register_interface_bitrate(1, lora);\n    \
         node.register_interface_bitrate(2, ble);\n",
    );
    let instrument = "fn make_capped_board() {\n    node.register_interface_bitrate(LORA, b);\n}\n";
    assert!(
        !unmirrored(&firmware, fn_body(instrument, "make_capped_board")).is_empty(),
        "a second announce cap in the firmware went unreported"
    );
}
