//! A file from one node to another over WebSocket (+ciris): the server listens
//! for links, the client dials it and sends 256 MiB in a bulk stream.
//!
//! ```sh
//! cargo run --release -p leviculum-std --example bulk_websocket
//! ```

use leviculum_core::node::NodeEvent;
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::driver::ReticulumNodeBuilder;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const FILE: usize = 256 << 20;

#[tokio::main]
async fn main() -> Result<()> {
    // The server: a transport node, reachable at a WebSocket address.
    let mut server = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .add_websocket_server("127.0.0.1:0".parse()?)
        .storage_path(std::env::temp_dir().join("bulk-ws-server"))
        .build()
        .await?;
    server.start().await?;
    let identity = Identity::generate(&mut rand_core::OsRng);
    let signing_key: [u8; 32] = identity.public_key_bytes()[32..].try_into()?;
    let mut files = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "example",
        &["files"],
    )
    .map_err(|e| format!("{e:?}"))?;
    files.set_accepts_links(true);
    let address = *files.hash();
    server.register_destination(files);

    // The client: dials it, and learns the destination from its announce.
    let url = format!("ws://{}/", server.websocket_listen_addrs()[0]);
    let mut client = ReticulumNodeBuilder::new()
        .add_websocket_interface(url)
        .storage_path(std::env::temp_dir().join("bulk-ws-client"))
        .build()
        .await?;
    client.start().await?;
    let mut events = client.take_event_receiver().ok_or("no events")?;
    while !client.has_path(&address) {
        server.announce_destination(&address, None).await?;
        let wait = std::time::Duration::from_secs(1);
        while let Ok(Some(event)) = tokio::time::timeout(wait, events.recv()).await {
            if matches!(event, NodeEvent::PathFound { .. }) {
                break;
            }
        }
    }
    let link = *client.connect(&address, &signing_key).await?.link_id();
    client.await_link_established(&link).await?;

    // Sending returns once the last byte is delivered.
    let mut incoming = server.bulk_incoming();
    let receive = tokio::spawn(async move {
        let mut stream = incoming.next().await.expect("a stream");
        let mut bytes = 0;
        while let Some(chunk) = stream.chunk().await.expect("a chunk") {
            bytes += chunk.len();
        }
        bytes
    });
    let started = std::time::Instant::now();
    let mut stream = client.open_bulk(&link, b"holiday.mov").await?;
    stream.write(vec![7; FILE]).await?;
    stream.finish().await?;
    let took = started.elapsed().as_secs_f64();
    let received = receive.await?;
    println!(
        "{received} bytes in {took:.2} s, {:.1} Gbit/s",
        received as f64 * 8e-9 / took
    );
    Ok(())
}
