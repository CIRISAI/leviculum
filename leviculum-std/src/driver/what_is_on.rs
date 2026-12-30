//! +ciris: the page "What is on, and what a host turns on" says what the code
//! does.

use std::time::Duration;

use leviculum_core::node::DirectLinkPolicy;
use leviculum_core::relay_routes::{DEFAULT_RELAYS_PER_DESTINATION, DEFAULT_RELAY_DESTINATIONS};
use leviculum_core::resource::WindowPolicy;

use super::{breaker, segments};
use crate::config::ReticulumConfig;
use crate::direct_link::DirectLinkSettings;
use crate::interfaces::{direct_udp, tcp};
use crate::PeerLimits;

const PAGE: &str = include_str!("../../../docs/src/concepts/what-is-on.md");

/// What the page's row says is the default.
fn default_of(row: &str) -> &'static str {
    let mut rows = PAGE.lines().filter_map(|line| {
        let mut cells = line.strip_prefix("| ")?.split(" | ");
        cells.next().filter(|first| first.contains(row))?;
        cells.next()
    });
    let default = rows.next().unwrap_or_else(|| panic!("no row {row}"));
    assert_eq!(rows.next(), None, "two rows {row}");
    default
}

fn on(is: bool) -> &'static str {
    if is {
        "**on**"
    } else {
        "off"
    }
}

fn mib(bytes: usize) -> String {
    assert_eq!(bytes % (1 << 20), 0);
    format!("{} MiB", bytes >> 20)
}

#[test]
fn the_page_says_what_a_node_does_that_nobody_told_anything() {
    let config = ReticulumConfig::default();
    let direct = DirectLinkSettings::default();
    let secs = |time: Duration| format!("{} s", time.as_secs());

    // Whole cells.
    for (row, default) in [
        (
            "Ports that listen",
            on(cfg!(feature = "port-mapping")).into(),
        ),
        (
            "Largest packet on TCP",
            format!("{} bytes", tcp::TCP_HW_MTU),
        ),
        (
            "Asking the host once more",
            on(direct.confirm_address).into(),
        ),
        (
            "A port at the router for each",
            on(direct.punch_port_mapping).into(),
        ),
        (
            "Being a facilitator",
            on(direct.facilitator_port.is_some()).into(),
        ),
        (
            "Sign of life",
            [
                direct_udp::FAST_KEEPALIVE_INTERVAL,
                direct_udp::FAST_INACTIVITY_TIMEOUT,
            ]
            .map(secs)
            .join(", "),
        ),
        ("Memory for streams", mib(crate::bulk::MEMORY as usize)),
        (
            "How long a datagram waits",
            format!("{} ms", crate::egress::DEFAULT_MEDIA_AGE_BOUND.as_millis()),
        ),
        ("Finding that out", on(crate::egress::FINDS_RATE).into()),
    ] {
        assert_eq!(default_of(row), default, "{row}");
    }

    // What a cell begins or ends with.
    assert_eq!(direct.policy, DirectLinkPolicy::Reject);
    assert!(default_of("Agreeing to a peer's").starts_with("**off**"));
    assert!(direct.facilitator.is_none() && direct.facilitators.is_empty());
    assert_eq!(default_of("The facilitators that are asked"), "none");
    assert_eq!(WindowPolicy::default(), WindowPolicy::Current);
    assert!(default_of("window by the kind of medium").starts_with("off"));
    assert!(default_of("Passing on what is for others").starts_with(on(config.enable_transport)));
    assert_eq!(config.max_links, None);
    assert_eq!(default_of("The most links at once"), "no limit");
    let whole = mib(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE);
    assert!(default_of("A long resource delivered").ends_with(&format!("up to {whole}")));

    let limits = PeerLimits::new()
        .key_work(1_000)
        .block_for(Duration::from_secs(10 * 60), Duration::from_secs(60 * 60))
        .private_addresses(false);
    assert_eq!(PeerLimits::default(), limits);
    let sends = default_of("What one neighbour may send](");
    assert!(sends.starts_with("**on**: 1,000 packets a second"));
    assert_eq!(
        default_of("Blocking an address that floods"),
        "**on**, 10 minutes to an hour; not for private addresses"
    );
    assert_eq!(
        (DEFAULT_RELAYS_PER_DESTINATION, DEFAULT_RELAY_DESTINATIONS),
        (4, 1_024)
    );
    assert_eq!(
        default_of("Relays remembered"),
        "four, for 1,024 destinations"
    );

    assert_eq!(breaker::BREAKER_TRIP_THRESHOLD, 3);
    assert_eq!(breaker::BREAKER_COOLDOWN_BASE_MS, 500);
    assert_eq!(breaker::BREAKER_COOLDOWN_MAX_MS, 5 * 60_000);
    let words = PAGE.split_whitespace().collect::<Vec<_>>().join(" ");
    let left_alone = "after three refused sends for half a second, and for up to 5 minutes.";
    assert!(words.contains(left_alone));
}
