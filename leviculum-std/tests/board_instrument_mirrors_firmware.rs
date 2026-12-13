//! LV-1006 order A2: the board of the heap instrument is the firmware's.
//!
//! `leviculum-core/tests/board_call_transient.rs` measures one core call on
//! `make_capped_board`, which makes every registration the nRF firmware
//! makes on its node: the interface setup and the loop's mirrors in
//! `leviculum-nrf/src/node_loop.rs`, the ingress table in
//! `leviculum-nrf/firmware/src/iface_bytes.rs`, and the announce cap in
//! `leviculum-nrf/src/lora.rs`. Audit 2516 found the instrument measuring a
//! board without that cap, the cheap branch of every relay rebroadcast.
//! This pins that a `node.register_*` or `node.set_interface_*` call the
//! firmware gains has a counterpart in `make_capped_board`, or is listed
//! here with the reason it needs none.
//!
//! Lives in leviculum-std because leviculum-nrf cross-compiles to thumbv7em
//! and cannot run host tests, as `nrf_boot_no_spin.rs`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Firmware calls the instrument deliberately does not make, with why.
const NOT_MIRRORED: &[(&str, &str)] = &[(
    "set_interface_duty_hold",
    "lora.rs mirrors the duty hold only on a change and it starts off, so a \
     board that has not run out of airtime has made no such call",
)];

/// The names of the `node.register_*` and `node.set_interface_*` calls in
/// `src`, comment lines skipped.
fn node_calls(src: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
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
                found.insert(name);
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

/// The firmware's calls that `instrument` (the body of `make_capped_board`)
/// does not make and `NOT_MIRRORED` does not excuse.
fn unmirrored(firmware: &BTreeSet<String>, instrument: &str) -> Vec<String> {
    let mirrored = node_calls(instrument);
    firmware
        .iter()
        .filter(|c| !mirrored.contains(*c) && !NOT_MIRRORED.iter().any(|(n, _)| n == c))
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

/// The firmware files whose node calls the instrument mirrors.
const FIRMWARE: [&str; 3] = [
    "leviculum-nrf/src/node_loop.rs",
    "leviculum-nrf/src/lora.rs",
    "leviculum-nrf/firmware/src/iface_bytes.rs",
];

#[test]
fn every_firmware_node_registration_has_its_counterpart_in_the_instrument() {
    let mut firmware = BTreeSet::new();
    for rel in FIRMWARE {
        firmware.extend(node_calls(&read(rel)));
    }
    // The calls this test was written against: an empty or moved file must
    // not pass by reading nothing.
    for known in [
        "set_interface_name",
        "set_interface_online",
        "register_interface_bitrate",
        "set_interface_ingress_control",
    ] {
        assert!(
            firmware.contains(known),
            "the firmware files no longer make `node.{known}`: {firmware:?}"
        );
    }
    let instrument = read("leviculum-core/tests/board_call_transient.rs");
    let missing = unmirrored(&firmware, fn_body(&instrument, "make_capped_board"));
    assert!(
        missing.is_empty(),
        "the firmware configures its node with calls `make_capped_board` \
         (leviculum-core/tests/board_call_transient.rs) does not make; add them \
         there, or list them in NOT_MIRRORED with the reason: {missing:?}"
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
