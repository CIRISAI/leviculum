//! What one entry of each `MemoryStorage` table costs, measured
//! (+ciris leviculum#124).
//!
//! `TableCaps` documents a figure per entry for every table, and an operator
//! chooses ceilings by them. This binary counts what the allocator hands out:
//! each table is brought to its desktop ceiling with random keys and then
//! turned over three times, as one that has run for a while is. The documented
//! figure has to be the measured one, and the diagnostic dump has to account
//! for every byte.

// The documented figures are a 64-bit host's.
#![cfg(target_pointer_width = "64")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use leviculum_core::constants::{MAX_PATH_REQUEST_TAGS, RANDOM_HASHBYTES, RATCHET_SIZE};
use leviculum_core::memory_storage::{MemoryStorage, TableCaps};
use leviculum_core::storage_types::{
    AnnounceEntry, AnnounceRateEntry, LinkEntry, PacketReceipt, PathEntry, PathState, ReverseEntry,
};
use leviculum_core::traits::Storage;
use leviculum_core::{DestinationHash, Identity};

struct ThreadCounting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

fn note(delta: isize) {
    let _ = LIVE.try_with(|live| live.set(live.get() + delta));
}

// SAFETY: every call is forwarded to `System` unchanged; the counter is a
// const-initialised thread local, which neither allocates nor recurses.
unsafe impl GlobalAlloc for ThreadCounting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            note(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        note(-(layout.size() as isize));
    }
}

#[global_allocator]
static ALLOC: ThreadCounting = ThreadCounting;

type Key = [u8; 16];

/// Random-looking keys, the same in every run.
fn key(n: u64) -> Key {
    let mix = |mut z: u64| {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut key = [0; 16];
    key[..8].copy_from_slice(&mix(2 * n).to_le_bytes());
    key[8..].copy_from_slice(&mix(2 * n + 1).to_le_bytes());
    key
}

/// The figure `TableCaps` documents for one table.
fn documented(table: &str) -> f64 {
    let row = format!("/// | `{table}` | ");
    include_str!("../src/memory_storage.rs")
        .lines()
        .find_map(|line| line.strip_prefix(&row))
        .and_then(|rest| rest.split([' ', ',']).next())
        .and_then(|figure| figure.parse().ok())
        .unwrap_or_else(|| panic!("TableCaps documents no figure for {table}"))
}

/// Holds one table to its documented figure.
fn check(table: &str, cap: usize, insert: impl Fn(&mut MemoryStorage, Key)) {
    let mut storage = MemoryStorage::with_caps(TableCaps::desktop());
    let before = LIVE.with(Cell::get);
    for n in 0..4 * cap as u64 {
        insert(&mut storage, key(n));
    }
    let held = LIVE.with(Cell::get) - before;
    let (_, dumped) = storage.diagnostic_dump();
    assert_eq!(dumped, held as u64, "what the dump says {table} holds");
    let (per_entry, documented) = (held as f64 / cap as f64, documented(table));
    println!("{table:<26} {cap:>7} entries  {per_entry:>7.1} bytes each");
    assert!(
        (per_entry - documented).abs() < 1.0,
        "{table}: {per_entry:.1} bytes an entry, documented {documented}"
    );
}

#[test]
fn a_table_entry_costs_what_table_caps_documents() {
    let caps = TableCaps::desktop();
    let identity = Identity::generate(&mut rand_core::OsRng);
    check("path_table", caps.path_cap, |s, k| {
        s.set_path(
            k,
            PathEntry {
                hops: 1,
                expires_ms: 0,
                interface_index: 0,
                random_blobs: vec![[0; RANDOM_HASHBYTES]; 4],
                next_hop: None,
                via_peer: None,
            },
        )
    });
    check("path_states", caps.path_cap, |s, k| {
        s.set_path_state(k, PathState::Unknown)
    });
    check("path_requests", caps.path_cap, |s, k| {
        s.set_path_request_time(k, 0)
    });
    check("path_request_tags", MAX_PATH_REQUEST_TAGS, |s, k| {
        let mut tag = [0; 32];
        tag[..16].copy_from_slice(&k);
        s.check_path_request_tag(&tag);
    });
    check("discovery_path_requests", caps.path_cap, |s, k| {
        s.set_discovery_path_request(k, 0, 0)
    });
    check("reverse_table", caps.reverse_cap, |s, k| {
        s.set_reverse(
            k,
            ReverseEntry {
                timestamp_ms: 0,
                receiving_interface_index: 0,
                outbound_interface_index: 0,
                received_peer: ReverseEntry::NO_PEER,
            },
        )
    });
    for (name, validated, cap) in [
        ("link_table", true, caps.link_cap),
        ("half_open_links", false, caps.link_cap / 8),
    ] {
        check(name, cap, |s, k| {
            s.set_link_entry(
                k,
                LinkEntry {
                    timestamp_ms: 0,
                    next_hop_interface_index: 0,
                    remaining_hops: 1,
                    received_interface_index: 0,
                    hops: 1,
                    validated,
                    proof_timeout_ms: 0,
                    destination_hash: k,
                    peer_signing_key: None,
                    received_peer: None,
                    next_hop_peer: None,
                },
            )
        });
    }
    check("announce_table", caps.announce_cap, |s, k| {
        s.set_announce(
            k,
            AnnounceEntry {
                timestamp_ms: 0,
                hops: 1,
                retries: 0,
                retransmit_at_ms: None,
                raw_packet: vec![0; 200],
                receiving_interface_index: 0,
                target_interface: None,
                local_rebroadcasts: 0,
                block_rebroadcasts: false,
            },
        )
    });
    check("announce_cache", caps.destination_cap, |s, k| {
        s.set_announce_cache(k, vec![0; 200])
    });
    check("announce_rate_table", caps.destination_cap, |s, k| {
        s.set_announce_rate(
            k,
            AnnounceRateEntry {
                last_ms: 0,
                rate_violations: 0,
                blocked_until_ms: 0,
            },
        )
    });
    check("known_ratchets", caps.destination_cap, |s, k| {
        s.remember_known_ratchet(k, [0; RATCHET_SIZE], 0)
    });
    check("known_dest_use", caps.destination_cap, |s, k| {
        // Only what is known is used.
        s.set_announce_cache(k, Vec::new());
        s.used_known_dest(&k, 0);
        s.remove_announce_cache(&k);
    });
    check("local_client_dest_map", caps.local_dest_cap, |s, k| {
        s.add_local_client_dest(0, k);
    });
    check("local_client_known_dests", caps.local_dest_cap, |s, k| {
        s.set_local_client_known_dest(k, 0)
    });
    check("dest_ratchet_keys", caps.local_dest_cap, |s, k| {
        s.store_dest_ratchet_keys(k, vec![0; 64])
    });
    check("receipts", caps.receipt_cap, |s, k| {
        let mut hash = [0; 32];
        hash[..16].copy_from_slice(&k);
        let mut receipt = PacketReceipt::new(hash, DestinationHash::new(k), 0);
        // Finished, so that a dropped one is gone and not kept for a report.
        receipt.status = leviculum_core::storage_types::ReceiptStatus::Delivered;
        s.set_receipt(k, receipt)
    });
    check("known_identities", caps.identity_cap, |s, k| {
        s.set_identity(k, identity.clone())
    });
}
