//! leviculum#95 (+ciris): removing a config-loaded TCP client stops it.
//!
//! The witness from the issue: a TCP client interface added through the
//! builder is removed with `remove_interface` while its peer is up. The peer
//! sees exactly one connection close, and no reconnect attempt follows.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use leviculum_std::driver::ReticulumNodeBuilder;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_builder_client_does_not_reconnect() {
    run(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_config_client_does_not_reconnect() {
    run(true).await;
}

async fn run(from_config: bool) {
    // A bare TCP peer that counts connections and keeps each one open.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let closes = Arc::new(AtomicUsize::new(0));
    {
        let (accepts, closes) = (Arc::clone(&accepts), Arc::clone(&closes));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                accepts.fetch_add(1, Ordering::SeqCst);
                let closes = Arc::clone(&closes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    use tokio::io::AsyncReadExt;
                    while let Ok(n) = sock.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                    }
                    closes.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
    }

    let storage = tempfile::tempdir().expect("tempdir");
    let builder = ReticulumNodeBuilder::new().enable_transport(false);
    let builder = if from_config {
        builder.add_interface_config(leviculum_std::config::InterfaceConfig {
            name: "Config TCP Client".to_string(),
            interface_type: "TCPClientInterface".to_string(),
            target_host: Some("127.0.0.1".to_string()),
            target_port: Some(addr.port()),
            ..Default::default()
        })
    } else {
        builder.add_tcp_client(addr)
    };
    let mut node = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build");
    node.start().await.expect("start");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while accepts.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client connects"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let id = node
        .interface_stats()
        .into_iter()
        .find(|s| !s.is_local_client)
        .expect("the TCP client")
        .interface_id;

    node.remove_interface(id).expect("remove");
    tokio::time::sleep(Duration::from_secs(8)).await;

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "no reconnect after removal"
    );
    assert_eq!(
        closes.load(Ordering::SeqCst),
        1,
        "the peer sees exactly one close"
    );
    assert!(
        node.interface_stats().iter().all(|s| s.interface_id != id),
        "the interface is gone"
    );
    node.stop().await.expect("stop");
}
