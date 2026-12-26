//! What a bulk packet holds, once the link has opened it.
//!
//! ```text
//! packet = role:1 number:varint frame+
//! ```
//!
//! `role` says which end of the link sealed the packet. Both ends of a
//! Reticulum link use one key for both directions, so a packet sent back to
//! the end that sealed it opens there too; the role is how that end knows
//! its own. `number` counts the packets one end has sealed and is never used
//! twice, whatever the packet repeats.
//!
//! Integers are the variable-length ones of RFC 9000 §16: the top two bits of
//! the first byte say how many bytes there are (1, 2, 4 or 8), the rest is
//! the number, big-endian.

/// The protocol version [`Frame::Hello`] names. A peer of an older one takes a
/// packet with a frame it does not know for no packet at all, so it is sent
/// none.
pub(super) const VERSION: u64 = 2;
/// The first version that knows [`Frame::Traffic`] and [`Frame::Arrived`].
pub(super) const VERSION_TRAFFIC: u64 = 2;

/// The largest number a varint holds.
pub(super) const VARINT_MAX: u64 = (1 << 62) - 1;

/// The most ranges one ACK names. What is left out was named by earlier ones.
pub(super) const ACK_RANGES_MAX: usize = 32;

/// What a frame other than `STREAM` and `ACK` takes at most.
#[cfg(test)]
const CONTROL_FRAME_MAX: usize = 1 + 4 * 8;

mod kind {
    pub(super) const HELLO: u8 = 0x01;
    pub(super) const STREAM: u8 = 0x02;
    pub(super) const STREAM_FIN: u8 = 0x03;
    pub(super) const ACK: u8 = 0x04;
    pub(super) const MAX_DATA: u8 = 0x05;
    pub(super) const MAX_STREAM_DATA: u8 = 0x06;
    pub(super) const MAX_STREAMS: u8 = 0x07;
    pub(super) const RESET: u8 = 0x08;
    pub(super) const STOP: u8 = 0x09;
    pub(super) const PING: u8 = 0x0A;
    pub(super) const CLOSE: u8 = 0x0B;
    pub(super) const TRAFFIC: u8 = 0x0C;
    pub(super) const ARRIVED: u8 = 0x0D;
}

/// One thing a packet says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Frame<'a> {
    /// The sender's version and what it is ready to take: bytes in all, bytes
    /// on each stream, and streams. Sent until it is acknowledged.
    Hello {
        version: u64,
        max_data: u64,
        max_stream_data: u64,
        max_streams: u64,
    },
    /// Bytes of a stream, from `offset` on; `fin` when they are its last.
    Stream {
        id: u64,
        offset: u64,
        fin: bool,
        data: &'a [u8],
    },
    /// The packets received, newest range first, and how long the newest had
    /// waited for this frame.
    Ack {
        largest: u64,
        delay_us: u64,
        ranges: AckRanges<'a>,
    },
    /// The sender takes this many bytes in all.
    MaxData { max: u64 },
    /// The sender takes this many bytes on one stream.
    MaxStreamData { id: u64, max: u64 },
    /// The sender takes this many streams in all.
    MaxStreams { max: u64 },
    /// The sender gave a stream up after `size` bytes.
    Reset { id: u64, code: u64, size: u64 },
    /// The sender of this wants no more of a stream.
    Stop { id: u64, code: u64 },
    /// The sender has ended the session: the other end broke its rules.
    Close { code: u64 },
    /// Nothing but a reason to acknowledge.
    Ping,
    /// What the sender has under way to this peer, and what reaches it from
    /// others: a bit for each priority, and another four for those that are
    /// short.
    Traffic { sends: u64, gets: u64 },
    /// When the newest packet of the ACK behind this arrived, in microseconds
    /// on a clock of the sender's own. Two of them tell how much longer one
    /// packet was on its way than another.
    Arrived { at_us: u64 },
}

/// The packets one ACK names, as inclusive ranges `(first, last)`, newest
/// first. Read from the packet, which [`Reader::frame`] has checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AckRanges<'a> {
    /// The newest range, until it was handed out.
    newest: Option<(u64, u64)>,
    /// The first packet of the range handed out last.
    newer: u64,
    /// The encoded gap and length of every older one.
    rest: &'a [u8],
}

impl Iterator for AckRanges<'_> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        let (first, last) = match self.newest.take() {
            Some(newest) => newest,
            None => {
                let mut r = Reader { rest: self.rest };
                // At least one packet lies between two ranges.
                let last = self.newer.checked_sub(r.varint()?)?.checked_sub(2)?;
                let first = last.checked_sub(r.varint()?)?;
                self.rest = r.rest;
                (first, last)
            }
        };
        self.newer = first;
        Some((first, last))
    }
}

/// Bytes `value` takes as a varint.
pub(super) const fn varint_len(value: u64) -> usize {
    match value {
        0..=0x3F => 1,
        0x40..=0x3FFF => 2,
        0x4000..=0x3FFF_FFFF => 4,
        _ => 8,
    }
}

/// Appends frames to a packet of a fixed size, never past its end.
pub(super) struct Writer<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    /// A packet's head. `None` when `buf` cannot hold it.
    pub(super) fn new(buf: &'a mut [u8], role: u8, number: u64) -> Option<Self> {
        let mut w = Writer { buf, at: 0 };
        if w.room() < 1 + varint_len(number) {
            return None;
        }
        w.byte(role);
        w.varint(number);
        Some(w)
    }

    pub(super) fn len(&self) -> usize {
        self.at
    }

    pub(super) fn room(&self) -> usize {
        self.buf.len() - self.at
    }

    fn byte(&mut self, b: u8) {
        self.buf[self.at] = b;
        self.at += 1;
    }

    fn varint(&mut self, value: u64) {
        debug_assert!(value <= VARINT_MAX);
        let len = varint_len(value);
        let tag = (len.trailing_zeros() as u64) << (len * 8 - 2);
        let bytes = (value | tag).to_be_bytes();
        self.buf[self.at..self.at + len].copy_from_slice(&bytes[8 - len..]);
        self.at += len;
    }

    fn numbers(&mut self, kind: u8, numbers: &[u64]) -> bool {
        let need = 1 + numbers.iter().map(|n| varint_len(*n)).sum::<usize>();
        if self.room() < need {
            return false;
        }
        self.byte(kind);
        for n in numbers {
            self.varint(*n);
        }
        true
    }

    /// Append a frame that is only numbers. `false`, and nothing written,
    /// when it does not fit.
    pub(super) fn control(&mut self, frame: &Frame<'_>) -> bool {
        match *frame {
            Frame::Hello {
                version,
                max_data,
                max_stream_data,
                max_streams,
            } => self.numbers(
                kind::HELLO,
                &[version, max_data, max_stream_data, max_streams],
            ),
            Frame::MaxData { max } => self.numbers(kind::MAX_DATA, &[max]),
            Frame::MaxStreamData { id, max } => self.numbers(kind::MAX_STREAM_DATA, &[id, max]),
            Frame::MaxStreams { max } => self.numbers(kind::MAX_STREAMS, &[max]),
            Frame::Reset { id, code, size } => self.numbers(kind::RESET, &[id, code, size]),
            Frame::Stop { id, code } => self.numbers(kind::STOP, &[id, code]),
            Frame::Ping => self.numbers(kind::PING, &[]),
            Frame::Close { code } => self.numbers(kind::CLOSE, &[code]),
            Frame::Traffic { sends, gets } => self.numbers(kind::TRAFFIC, &[sends, gets]),
            Frame::Arrived { at_us } => self.numbers(kind::ARRIVED, &[at_us]),
            Frame::Stream { .. } | Frame::Ack { .. } => {
                debug_assert!(false, "not a control frame");
                false
            }
        }
    }

    /// How many bytes of stream `id` from `offset` on still fit; `None` when
    /// not even an empty frame does.
    pub(super) fn stream_room(&self, id: u64, offset: u64) -> Option<usize> {
        let head = 1 + varint_len(id) + varint_len(offset);
        // The length takes 1, 2 or 4 bytes itself.
        match self.room().checked_sub(head)? {
            0 => None,
            room @ 1..=64 => Some(room - 1),
            room @ 65..=16_385 => Some(room - 2),
            room => Some(room - 4),
        }
    }

    /// Append `len` bytes of a stream, which `fill` puts in place. The caller
    /// asked [`Self::stream_room`] first.
    pub(super) fn stream(
        &mut self,
        id: u64,
        offset: u64,
        len: usize,
        fin: bool,
        fill: impl FnOnce(&mut [u8]),
    ) {
        self.byte(if fin { kind::STREAM_FIN } else { kind::STREAM });
        self.varint(id);
        self.varint(offset);
        self.varint(len as u64);
        fill(&mut self.buf[self.at..self.at + len]);
        self.at += len;
    }

    /// Append an ACK of `ranges`, inclusive and newest first, as many as fit.
    /// `false`, and nothing written, when not even the first does.
    pub(super) fn ack(&mut self, delay_us: u64, ranges: impl Iterator<Item = (u64, u64)>) -> bool {
        // Room for the largest count there can be, which always takes 1 byte.
        const _: () = assert!(ACK_RANGES_MAX <= 64);
        let mut ranges = ranges.take(ACK_RANGES_MAX);
        let Some((mut first, last)) = ranges.next() else {
            return false;
        };
        if self.room() < 2 + varint_len(last) + varint_len(delay_us) + varint_len(last - first) {
            return false;
        }
        self.byte(kind::ACK);
        self.varint(last);
        self.varint(delay_us);
        let more = self.at;
        self.varint(0);
        self.varint(last - first);
        for (next, last) in ranges {
            // At least one packet lies between two ranges.
            let gap = first - last - 2;
            if self.room() < varint_len(gap) + varint_len(last - next) {
                break;
            }
            self.varint(gap);
            self.varint(last - next);
            self.buf[more] += 1;
            first = next;
        }
        true
    }
}

/// Reads a packet from its start.
pub(super) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// The role and the number, and the frames behind them.
    pub(super) fn new(packet: &'a [u8]) -> Option<(u8, u64, Self)> {
        let (role, rest) = packet.split_first()?;
        let mut r = Reader { rest };
        let number = r.varint()?;
        Some((*role, number, r))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// Bytes not read yet.
    pub(super) fn left(&self) -> usize {
        self.rest.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let first = *self.rest.first()?;
        let len = 1usize << (first >> 6);
        let (bytes, rest) = self.rest.split_at_checked(len)?;
        self.rest = rest;
        let value = bytes.iter().fold(0u64, |v, b| v << 8 | u64::from(*b));
        Some(value & (VARINT_MAX >> (62 - (len * 8 - 2))))
    }

    /// The next frame, or `None` when the packet does not parse from here.
    pub(super) fn frame(&mut self) -> Option<Frame<'a>> {
        let (kind, rest) = self.rest.split_first()?;
        self.rest = rest;
        Some(match *kind {
            kind::HELLO => Frame::Hello {
                version: self.varint()?,
                max_data: self.varint()?,
                max_stream_data: self.varint()?,
                max_streams: self.varint()?,
            },
            kind::STREAM | kind::STREAM_FIN => {
                let id = self.varint()?;
                let offset = self.varint()?;
                let len = usize::try_from(self.varint()?).ok()?;
                let (data, rest) = self.rest.split_at_checked(len)?;
                self.rest = rest;
                // An offset past what a varint names could not be acknowledged
                // or credited.
                offset
                    .checked_add(len as u64)
                    .filter(|e| *e <= VARINT_MAX)?;
                Frame::Stream {
                    id,
                    offset,
                    fin: *kind == kind::STREAM_FIN,
                    data,
                }
            }
            kind::ACK => {
                let largest = self.varint()?;
                let delay_us = self.varint()?;
                let more = self.varint()?;
                if more >= ACK_RANGES_MAX as u64 {
                    return None;
                }
                let first = largest.checked_sub(self.varint()?)?;
                let mut ranges = AckRanges {
                    newest: Some((first, largest)),
                    newer: first,
                    rest: self.rest,
                };
                let mut walk = ranges.clone();
                for _ in 0..=more {
                    walk.next()?;
                }
                let len = self.rest.len() - walk.rest.len();
                (ranges.rest, self.rest) = self.rest.split_at(len);
                Frame::Ack {
                    largest,
                    delay_us,
                    ranges,
                }
            }
            kind::MAX_DATA => Frame::MaxData {
                max: self.varint()?,
            },
            kind::MAX_STREAM_DATA => Frame::MaxStreamData {
                id: self.varint()?,
                max: self.varint()?,
            },
            kind::MAX_STREAMS => Frame::MaxStreams {
                max: self.varint()?,
            },
            kind::RESET => Frame::Reset {
                id: self.varint()?,
                code: self.varint()?,
                size: self.varint()?,
            },
            kind::STOP => Frame::Stop {
                id: self.varint()?,
                code: self.varint()?,
            },
            kind::PING => Frame::Ping,
            kind::CLOSE => Frame::Close {
                code: self.varint()?,
            },
            kind::TRAFFIC => Frame::Traffic {
                sends: self.varint()?,
                gets: self.varint()?,
            },
            kind::ARRIVED => Frame::Arrived {
                at_us: self.varint()?,
            },
            _ => return None,
        })
    }

    /// Whether there is a frame and every one parses. A packet is
    /// acknowledged as a whole, so it is taken as a whole or not at all.
    pub(super) fn is_whole(&self) -> bool {
        let mut r = Reader { rest: self.rest };
        while !r.is_empty() {
            if r.frame().is_none() {
                return false;
            }
        }
        !self.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use proptest::prelude::*;

    fn all<'a>(r: &Reader<'a>) -> Vec<Frame<'a>> {
        let mut r = Reader { rest: r.rest };
        let mut out = Vec::new();
        while !r.is_empty() {
            out.push(r.frame().expect("a frame"));
        }
        out
    }

    fn number() -> impl Strategy<Value = u64> {
        prop_oneof![
            0u64..70,
            0x3F0u64..0x4010,
            0x3FFF_FFF0u64..0x4000_0010,
            0u64..=VARINT_MAX
        ]
    }

    /// The four examples of RFC 9000, appendix A.1.
    #[test]
    fn varints_are_the_ones_of_rfc_9000() {
        for (bytes, value) in [
            (
                &[0xC2, 0x19, 0x7C, 0x5E, 0xFF, 0x14, 0xE8, 0x8C][..],
                151_288_809_941_952_652u64,
            ),
            (&[0x9D, 0x7F, 0x3E, 0x7D], 494_878_333),
            (&[0x7B, 0xBD], 15_293),
            (&[0x25], 37),
        ] {
            let mut r = Reader { rest: bytes };
            assert_eq!(r.varint(), Some(value));
            assert!(r.is_empty());
            let mut buf = [0u8; 8];
            let mut w = Writer {
                buf: &mut buf,
                at: 0,
            };
            w.varint(value);
            let len = w.len();
            assert_eq!(&buf[..len], bytes);
        }
        // Two bytes may carry what one could: also from the RFC.
        assert_eq!(
            Reader {
                rest: &[0x40, 0x25]
            }
            .varint(),
            Some(37)
        );
    }

    fn frame() -> impl Strategy<Value = Frame<'static>> {
        let n = number;
        prop_oneof![
            (n(), n(), n(), n()).prop_map(|(version, max_data, max_stream_data, max_streams)| {
                Frame::Hello {
                    version,
                    max_data,
                    max_stream_data,
                    max_streams,
                }
            }),
            n().prop_map(|max| Frame::MaxData { max }),
            (n(), n()).prop_map(|(id, max)| Frame::MaxStreamData { id, max }),
            n().prop_map(|max| Frame::MaxStreams { max }),
            (n(), n(), n()).prop_map(|(id, code, size)| Frame::Reset { id, code, size }),
            (n(), n()).prop_map(|(id, code)| Frame::Stop { id, code }),
            Just(Frame::Ping),
            n().prop_map(|code| Frame::Close { code }),
        ]
    }

    proptest! {
        #[test]
        fn control_frames_come_back(
            role in 0u8..2,
            num in number(),
            frames in proptest::collection::vec(frame(), 1..12),
            size in 0usize..400,
        ) {
            let mut buf = alloc::vec![0u8; size];
            let Some(mut w) = Writer::new(&mut buf, role, num) else {
                prop_assert!(size < 9);
                return Ok(());
            };
            let mut written = Vec::new();
            for f in &frames {
                let before = w.len();
                if w.control(f) {
                    prop_assert!(w.len() - before <= CONTROL_FRAME_MAX);
                    written.push(f.clone());
                } else {
                    prop_assert_eq!(w.len(), before);
                    prop_assert!(w.room() < CONTROL_FRAME_MAX);
                }
            }
            let len = w.len();
            let (got_role, got_num, r) = Reader::new(&buf[..len]).unwrap();
            prop_assert_eq!((got_role, got_num), (role, num));
            prop_assert_eq!(r.is_whole(), !written.is_empty());
            prop_assert_eq!(all(&r), written);
        }

        /// What `stream_room` promises fits, one byte more would not have
        /// been worth asking for, and the bytes come back.
        #[test]
        fn stream_frames_fill_the_room_there_is(
            id in number(),
            offset in 0u64..(VARINT_MAX - 100_000),
            size in 2usize..20_000,
            fin in any::<bool>(),
        ) {
            let mut buf = alloc::vec![0u8; size];
            let mut w = Writer::new(&mut buf, 0, 1).unwrap();
            let Some(len) = w.stream_room(id, offset) else {
                prop_assert!(size < 2 + 1 + 16 + 1);
                return Ok(());
            };
            w.stream(id, offset, len, fin, |b| b.fill(0xA5));
            prop_assert!(w.room() <= 2, "{} bytes left over", w.room());
            let end = w.len();
            let (_, _, mut r) = Reader::new(&buf[..end]).unwrap();
            let want = alloc::vec![0xA5u8; len];
            prop_assert_eq!(
                r.frame(),
                Some(Frame::Stream { id, offset, fin, data: &want })
            );
            prop_assert!(r.is_empty());
        }

        /// The ranges an ACK had room for come back, newest first, and it
        /// left none out that would have fitted.
        #[test]
        fn acks_name_the_newest_ranges_that_fit(
            steps in proptest::collection::vec((2u64..5000, 0u64..5000), 1..60),
            delay in number(),
            size in 3usize..300,
        ) {
            let mut ranges = Vec::new();
            let mut at = 0u64;
            for (gap, run) in steps {
                let first = at + gap;
                ranges.push((first, first + run));
                at = first + run;
            }
            ranges.reverse();
            let mut buf = alloc::vec![0u8; size];
            let mut w = Writer::new(&mut buf, 1, 0).unwrap();
            if !w.ack(delay, ranges.iter().copied()) {
                prop_assert!(size < 2 + 1 + 4 + 8 + 1 + 4);
                return Ok(());
            }
            let left = w.room();
            let len = w.len();
            let (_, _, mut r) = Reader::new(&buf[..len]).unwrap();
            let Some(Frame::Ack { largest, delay_us, ranges: got }) = r.frame() else {
                panic!("an ACK");
            };
            prop_assert!(r.is_empty());
            prop_assert_eq!((largest, delay_us), (ranges[0].1, delay));
            let got: Vec<_> = got.collect();
            prop_assert_eq!(&got[..], &ranges[..got.len()]);
            prop_assert!(
                got.len() == ranges.len() || got.len() == ACK_RANGES_MAX || left < 8,
                "{} of {} ranges with {} bytes left",
                got.len(), ranges.len(), left
            );
        }

        /// Whatever an authenticated but broken peer sends is read without a
        /// panic, and nothing read lies outside the packet.
        #[test]
        fn any_bytes_are_read_without_a_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
            if let Some((_, _, r)) = Reader::new(&bytes).filter(|(_, _, r)| r.is_whole()) {
                for f in all(&r) {
                    match f {
                        Frame::Ack { ranges, .. } => {
                            let mut newer = u64::MAX;
                            for (first, last) in ranges {
                                prop_assert!(first <= last && last < newer);
                                newer = first;
                            }
                        }
                        Frame::Stream { offset, data, .. } => {
                            prop_assert!(offset + data.len() as u64 <= VARINT_MAX);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
