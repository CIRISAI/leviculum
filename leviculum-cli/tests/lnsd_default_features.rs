//! What `lnsd` can do as `cargo build -p leviculum-cli` builds it (+ciris,
//! leviculum#109).
//!
//! The programs choose leviculum-std's features themselves, so one that the
//! library has by default can be missing in them. `lnsd` had neither WebSocket
//! nor port mapping up to 0.36.0+ciris.3, and refused a config that the docs
//! describe. A build of the whole workspace hid it: there every crate gets the
//! features that any of them asks for.

use std::path::Path;

#[cfg(feature = "websocket")]
#[path = "../../leviculum-std/tests/support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

fn manifest(name: &str) -> toml::Table {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let text = std::fs::read_to_string(root.join(name).join("Cargo.toml")).expect("a manifest");
    text.parse().expect("a manifest that parses")
}

fn list(value: Option<&toml::Value>) -> Vec<&str> {
    let list = value.and_then(|v| v.as_array()).into_iter().flatten();
    list.filter_map(|v| v.as_str()).collect()
}

/// Each program that picks the library's features itself has all of its default
/// ones, by a feature of the same name or for good.
#[test]
fn a_program_has_what_the_library_has_by_default() {
    let library = manifest("leviculum-std");
    let by_default = list(library["features"].get("default"));
    assert!(by_default.contains(&"websocket"), "{by_default:?}");
    for program in ["leviculum-cli", "lnpnd", "lnomad"] {
        let own = manifest(program);
        let uses = &own["dependencies"]["leviculum-std"];
        assert_eq!(uses["default-features"].as_bool(), Some(false), "{program}");
        let (features, for_good) = (&own["features"], list(uses.get("features")));
        for feature in &by_default {
            let forwards = format!("leviculum-std/{feature}");
            assert!(
                for_good.contains(feature)
                    || list(features.get("default")).contains(feature)
                        && list(features.get(feature)).contains(&&*forwards),
                "{program} is built without {feature}"
            );
        }
    }
}

/// And `lnsd` takes a WebSocket server from its config.
#[cfg(feature = "websocket")]
#[test]
fn lnsd_listens_for_websocket_connections() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    // Port 0 would leave the test without the number.
    let port = port_alloc::free_tcp_port();
    let dir = tempfile::tempdir().expect("a directory");
    let config = format!(
        "[reticulum]\n  enable_transport = No\n  share_instance = No\n\
         [interfaces]\n  [[Web]]\n    type = WebSocketServerInterface\n    enabled = yes\n    \
         listen_ip = 127.0.0.1\n    listen_port = {port}\n"
    );
    std::fs::write(dir.path().join("config"), config).expect("a config");
    let mut lnsd = Command::new(env!("CARGO_BIN_EXE_lnsd"));
    lnsd.arg("--config")
        .arg(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut lnsd = leviculum_std::process::spawn_supervised(lnsd).expect("lnsd");

    let until = Instant::now() + Duration::from_secs(20);
    let mut connection = loop {
        if let Ok(connection) = TcpStream::connect(("127.0.0.1", port)) {
            break connection;
        }
        let ended = lnsd.try_wait().expect("lnsd's state");
        assert!(ended.is_none(), "lnsd ended: {ended:?}");
        assert!(Instant::now() < until, "nobody listens");
        std::thread::sleep(Duration::from_millis(50));
    };
    let hello = "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Protocol: rns.raw\r\n\r\n";
    connection.write_all(hello.as_bytes()).expect("a request");
    connection
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut answer = [0; 12];
    connection.read_exact(&mut answer).expect("an answer");
    assert_eq!(&answer, b"HTTP/1.1 101");
    let _ = lnsd.kill();
    let _ = lnsd.wait();
}
