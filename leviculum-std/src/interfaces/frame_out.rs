//! +ciris: the frame an interface is writing, so that it reads meanwhile.
//!
//! An interface task that writes a whole frame within one arm of its `select!`
//! does nothing else until the stream has taken the last byte, and the stream
//! takes it only when the other end reads. Two ends that send at once, each
//! more than the stream holds, wait for each other for good. Nor does a timer
//! run that is there to notice a dead stream.

use std::io::{self, Cursor};

use leviculum_core::framing::hdlc::frame;
use tokio::io::{AsyncWrite, AsyncWriteExt};

#[derive(Default)]
pub(crate) struct FrameOut {
    frame: Cursor<Vec<u8>>,
    is_under_way: bool,
}

impl FrameOut {
    /// While this is so, call [`go_on`](Self::go_on) and begin no other frame.
    pub(crate) fn is_under_way(&self) -> bool {
        self.is_under_way
    }

    /// Have `data` go out next. Returns how long its frame is.
    pub(crate) fn begin(&mut self, data: &[u8]) -> usize {
        self.frame.set_position(0);
        frame(data, self.frame.get_mut());
        self.is_under_way = true;
        self.frame.get_ref().len()
    }

    /// Write and flush what is left of the frame. An arm of a `select!` can
    /// lose the race to another one here and go on in the next round.
    pub(crate) async fn go_on(&mut self, writer: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        writer.write_all_buf(&mut self.frame).await?;
        writer.flush().await?;
        self.is_under_way = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Whatever the other arm interrupts, every byte goes out once and in order.
    #[tokio::test]
    async fn a_frame_goes_on_where_it_was_interrupted() {
        let (mut writer, mut peer) = tokio::io::duplex(3);
        let mut out = FrameOut::default();
        let (mut expected, mut got) = (Vec::new(), Vec::new());
        for data in [&b"\x7e the first\x7d"[..], b"", b"another one"] {
            let mut framed = Vec::new();
            frame(data, &mut framed);
            assert_eq!(out.begin(data), framed.len());
            expected.extend(framed);
            while out.is_under_way() {
                let mut buf = [0; 2];
                tokio::select! {
                    result = out.go_on(&mut writer) => result.unwrap(),
                    result = peer.read(&mut buf) => got.extend(&buf[..result.unwrap()]),
                }
            }
        }
        drop(writer);
        peer.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, expected);
    }
}
