//! The bidirectional HDLC I/O loop for a byte-channel interface.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use leviculum_core::framing::hdlc::{DeframeResult, Deframer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use super::super::frame_out::FrameOut;
use super::super::{max_frame, IncomingPacket, InterfaceCounters, OutgoingPacket};
use super::BYTE_CHANNEL_HW_MTU;

/// Read buffer size for pulling bytes off the caller's stream.
const READ_BUF_SIZE: usize = 1024;

/// Await an optional shutdown signal, or pend forever when there is none.
async fn wait_shutdown(shutdown: &mut Option<oneshot::Receiver<()>>) {
    match shutdown.as_mut() {
        Some(rx) => {
            let _ = rx.await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Read path:  stream → HDLC deframe → incoming channel
/// Write path: outgoing channel → HDLC frame → stream → flush
///
/// Enforces `HW_MTU` by handing it, with room for an access code, to the
/// deframer, which discards a frame growing past the limit — bounding memory on
/// a misbehaving peer (matching the pipe interface).
pub(super) async fn run<R, W>(
    name: String,
    mut read: R,
    mut write: W,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    mut outgoing_rx: mpsc::Receiver<OutgoingPacket>,
    counters: Arc<InterfaceCounters>,
    mut shutdown: Option<oneshot::Receiver<()>>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut deframer = Deframer::with_max_frame(max_frame(BYTE_CHANNEL_HW_MTU));
    let mut read_buf = vec![0u8; READ_BUF_SIZE];
    let mut out = FrameOut::default();

    loop {
        tokio::select! {
            _ = wait_shutdown(&mut shutdown) => {
                tracing::debug!("Byte-channel interface {}: detached", name);
                return;
            }

            result = read.read(&mut read_buf) => {
                match result {
                    Ok(0) => {
                        tracing::debug!("Byte-channel interface {}: stream EOF", name);
                        return;
                    }
                    Ok(n) => {
                        for r in deframer.process(&read_buf[..n]) {
                            match r {
                                DeframeResult::Frame(data) => {
                                    counters.rx_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                                    if incoming_tx.send(IncomingPacket { data, peer: None, radio: None }).await.is_err() {
                                        return;
                                    }
                                }
                                // HW_MTU enforcement lives in the deframer now.
                                DeframeResult::Oversized => tracing::trace!(
                                    "Byte-channel {}: frame exceeds HW_MTU, discarded", name
                                ),
                                _ => {}
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!("Byte-channel interface {}: read error: {}", name, e);
                        return;
                    }
                }
            }

            msg = outgoing_rx.recv(), if !out.is_under_way() => {
                counters.made_room(msg.as_slice());
                match msg {
                    Some(pkt) => {
                        let len = out.begin(&pkt.data);
                        counters.tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    }
                    None => {
                        tracing::debug!("Byte-channel interface {}: outgoing channel closed", name);
                        return;
                    }
                }
            }

            result = out.go_on(&mut write), if out.is_under_way() => {
                if let Err(e) = result {
                    tracing::debug!("Byte-channel interface {}: write error: {}", name, e);
                    return;
                }
            }
        }
    }
}
