//! +ciris (leviculum#122): `punch-probe dial` accounts for every attempt.
//!
//! The runs it was written for lost 9 of 173 proposals with their link, and
//! the log could not say why: an attempt whose relay link did not open left
//! no record, and one whose link closed on it left no reason.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::process::Command;
use std::time::Duration;

use leviculum_core::node::DirectLinkPolicy;
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::direct_link::DirectLinkSettings;
use leviculum_std::driver::ReticulumNodeBuilder;
use leviculum_std::NodeEvent;
use serde_json::Value;

#[path = "../../leviculum-std/tests/support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

/// The listener's destination, answering link requests or not.
fn listener(identity: &Identity, answers: bool) -> Destination {
    let identity = Identity::from_private_key_bytes(&identity.private_key_bytes().unwrap());
    let mut dest = Destination::new(
        Some(identity.unwrap()),
        Direction::In,
        DestinationType::Single,
        "ciris",
        &["punchprobe"],
    )
    .unwrap();
    dest.set_accepts_links(answers);
    dest
}

/// The first attempt's link does not open, the second one's is closed by the
/// listener as soon as it is asked for a direct link.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_attempt_is_recorded_with_what_became_of_it() {
    let dir = tempfile::tempdir().unwrap();
    // The tool asks the relay's own port for its address, over UDP.
    let port = port_alloc::free_tcp_port();
    let relay: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut settings = DirectLinkSettings::default();
    settings.facilitator_port = Some(port);
    let mut hub = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .add_interface_config(leviculum_std::config::InterfaceConfig {
            name: "Relay".to_string(),
            interface_type: "TCPServerInterface".to_string(),
            listen_ip: Some("127.0.0.1".to_string()),
            listen_port: Some(port),
            ingress_control: Some(false),
            ..Default::default()
        })
        .direct_link(settings)
        .storage_path(dir.path().join("hub"))
        .build()
        .await
        .unwrap();
    hub.start().await.unwrap();

    let mut settings = DirectLinkSettings::default();
    settings.policy = DirectLinkPolicy::AskHost;
    settings.facilitator = Some(relay.to_string());
    let mut host = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .add_tcp_client(relay)
        .direct_link(settings)
        .storage_path(dir.path().join("host"))
        .build()
        .await
        .unwrap();
    host.start().await.unwrap();
    let mut events = host.take_event_receiver().unwrap();
    let identity = Identity::generate(&mut rand_core::OsRng);
    let deaf = listener(&identity, false);
    let to = *deaf.hash();
    let key: String = identity.public_key_bytes()[32..64]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    host.register_destination(deaf);
    tokio::time::sleep(Duration::from_millis(500)).await;
    host.announce_destination(&to, Some(b"punchprobe"))
        .await
        .unwrap();

    let key_file = dir.path().join("dialer.key");
    let tool = env!("CARGO_BIN_EXE_punch-probe");
    let made = Command::new(tool)
        .args(["--relay", &relay.to_string(), "keygen", "--out"])
        .arg(&key_file)
        .status()
        .unwrap();
    assert!(made.success());
    let mut dial = Command::new(tool);
    dial.args(["--relay", &relay.to_string(), "dial", "--attempts", "2"])
        .args(["--to", &to.to_string(), "--key", &key])
        .arg("--identity-file")
        .arg(&key_file);
    let mut dialled = tokio::task::spawn_blocking(move || dial.output());

    // Deaf until the first link request was given up, then rude.
    tokio::time::sleep(Duration::from_secs(8)).await;
    host.register_destination(listener(&identity, true));
    let output = loop {
        tokio::select! {
            output = &mut dialled => break output.unwrap().unwrap(),
            Some(event) = events.recv() => {
                if let NodeEvent::DirectLinkRequested { link_id, .. } = event {
                    host.close_link(&link_id).await.unwrap();
                }
            }
        }
    };

    let printed = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = printed
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let attempts: Vec<(u64, &str, &str)> = lines
        .iter()
        .filter(|line| line["kind"] == "attempt")
        .map(|line| {
            (
                line["attempt"].as_u64().unwrap(),
                line["outcome"].as_str().unwrap_or("none"),
                line["failure"].as_str().unwrap_or("none"),
            )
        })
        .collect();
    let numbers: HashSet<u64> = attempts.iter().map(|(n, _, _)| *n).collect();
    assert_eq!(numbers, HashSet::from([1, 2]), "{printed}");
    assert_eq!(attempts[0].1, "no_link", "{printed}");
    assert_ne!(attempts[0].2, "none", "why it did not open: {printed}");
    assert_eq!(attempts[1].1, "link_closed", "{printed}");
    assert_eq!(attempts[1].2, "PeerClosed", "{printed}");
}
