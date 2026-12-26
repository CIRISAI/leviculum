//! Byte formats of the direct-link upgrade (leviculum#70).
//!
//! Three families, all fixed by the rns-rs DirectLink protocol so a
//! leviculum node and an rns-rs node can upgrade a link between them and
//! share a facilitator. Wire-compatible with rns-rs through rns-net v0.13.0
//! (rns-rs changed its wire in v0.14; that later wire is not implemented):
//!
//! - **Signals**: channel messages on the existing link, MSGTYPE
//!   `0xFE00..=0xFE04`, each body a msgpack map keyed by one-letter strings.
//! - **Probes**: raw UDP to the facilitator, outside Reticulum framing. Either
//!   the 21-byte `RNSP` request, or a plain RFC 5389 STUN Binding Request so
//!   any public STUN server can stand in for the facilitator.
//! - **Punch frames**: 56-byte `RNSH` / `RNSA` datagrams the two peers trade
//!   to open the NAT pinholes, and that later keep them open.
//!
//! Everything here is pure: encoders return bytes, decoders return `None`
//! (or [`WireError`]) on anything malformed, and nothing touches a socket.

use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::crypto::derive_key;
use crate::msgpack;

/// Initiator to responder: "upgrade this link", with the facilitator to probe
/// and the initiator's reflexive address.
pub const MSG_UPGRADE_REQUEST: u16 = 0xFE00;
/// Responder to initiator: the request is taken, the responder is probing.
pub const MSG_UPGRADE_ACCEPT: u16 = 0xFE01;
/// Responder to initiator: no upgrade, with a reason byte.
pub const MSG_UPGRADE_REJECT: u16 = 0xFE02;
/// Responder to initiator: the responder's reflexive address; both punch now.
pub const MSG_UPGRADE_READY: u16 = 0xFE03;
/// Defined by the protocol; rns-rs never sends one. +ciris: under the
/// two-sided commit (leviculum#89) each side's word that its punch succeeded;
/// for the session that made the link direct, its sender's word that it went
/// back to the relay (leviculum#131).
pub const MSG_UPGRADE_COMPLETE: u16 = 0xFE04;
/// +ciris (leviculum#133): either end to the other, on a link that is direct:
/// the path from the sender turned out to carry more than its COMPLETE said.
/// Sent only to a peer whose COMPLETE said that it takes it.
pub const MSG_UPGRADE_PATH_MTU: u16 = 0xFE05;

/// Whether a channel MSGTYPE belongs to the direct-link upgrade.
pub fn is_signal_msgtype(msgtype: u16) -> bool {
    (MSG_UPGRADE_REQUEST..=MSG_UPGRADE_PATH_MTU).contains(&msgtype)
}

/// The responder's policy refused the upgrade.
pub const REJECT_POLICY: u8 = 0x01;
/// The responder already has an upgrade running on this link.
pub const REJECT_BUSY: u8 = 0x02;
/// The responder cannot take part (here: it has no facilitator configured).
pub const REJECT_UNSUPPORTED: u8 = 0x03;

/// +ciris: the most host candidates a signal carries or a decoder keeps.
pub const MAX_LOCAL_CANDIDATES: usize = 4;

/// +ciris: the most predicted ports a REQUEST or READY carries (`"q"`). The
/// sender's NAT allocates a new port per destination (endpoint-dependent
/// mapping) in steps it measured; these are where its mapping toward the
/// peer will likely land, on its public IP. The peer punches each, so the
/// bound is also the most extra targets one session can make it punch.
pub const MAX_PREDICTED_PORTS: usize = 16;

/// +ciris: the most distinct ports one punch sprays on a peer's public IP
/// when the peer asked for it (`"b"`): its NAT allocates at random, and the
/// peer holds [`MAX_BIRTHDAY_SOCKETS`] mappings open toward this node. Over
/// a full 16-bit range a spray this wide hits one with probability
/// 1 - exp(-256 * 1750 / 64512), about 99.9% (more on a NAT with a narrower
/// pool), once all [`MAX_BIRTHDAY_SOCKETS`] are open. A hard cap, as
/// approved (Eric, matching HyperDHT's birthday caps): no more than this,
/// and only on the direct path.
pub const MAX_SPRAY_PORTS: usize = 1_750;

/// +ciris: the most extra sockets a node behind a random NAT opens toward
/// the peer for one punch, each one mapping. A hard cap; the punch opens
/// them in tranches while it hears nothing (see leviculum-std).
pub const MAX_BIRTHDAY_SOCKETS: usize = 256;

/// +ciris (leviculum#88): the largest host payload a REQUEST carries. Big
/// enough for a hybrid-signed CIRIS contact grant (ML-DSA-65, about 6-8 KiB);
/// the REQUEST must still fit the link's channel MDU.
pub const MAX_HOST_PAYLOAD: usize = 16 * 1024;

/// +ciris (leviculum#89): REJECT reason after a punch, meaning "my side of
/// the punch failed, do not move the link". Sent only to a peer that offered
/// the two-sided commit.
pub const REJECT_PUNCH_FAILED: u8 = 0x10;

/// +ciris (leviculum#96): REJECT reason from a link's initiator to a REQUEST
/// that crossed its own proposal: "mine stands, take the one I sent". A peer
/// that knows it gives way and waits for that REQUEST; one that does not
/// reads it as any other refusal.
pub const REJECT_GLARE: u8 = 0x11;

/// +ciris (leviculum#98): REJECT reason sent after a COMPLETE, by a side that
/// is holding its move for a transfer: "not a refusal, but until I move, my
/// traffic comes over the relay and does not mean I fell back". Sent only to
/// a peer on the two-sided commit, which by then holds no session, so one
/// that does not know the reason ignores it.
pub const REJECT_HOLDING: u8 = 0x12;

/// +ciris: REJECT reason of a host that cannot say yes yet: whoever decides
/// there has not decided about this peer. Not a no. The proposal cooldown is
/// lifted for it at both ends, so whichever end learns the yes first can
/// propose at once; how often is bounded
/// ([`MAX_NOT_YET_LIFTS`](crate::node::MAX_NOT_YET_LIFTS)).
pub const REJECT_NOT_YET: u8 = 0x13;

/// +ciris: REJECT reason of a proposal that came inside the cooldown of the
/// last one on the link: not now.
pub const REJECT_COOLING_DOWN: u8 = 0x14;

/// +ciris: REJECT reason of a node whose facilitator is configured but not
/// resolved yet (startup, a DNS outage): not now. One with none configured
/// refuses [`REJECT_UNSUPPORTED`].
pub const REJECT_NO_FACILITATOR_YET: u8 = 0x15;

/// +ciris: REJECT reason of a host that holds as many undecided requests as it
/// takes, or a node that has as many attempts under way: not now.
pub const REJECT_TOO_MANY: u8 = 0x16;

/// +ciris: REJECT reason of a request the host did not answer in time
/// ([`ASK_HOST_TIMEOUT_MS`](crate::node::ASK_HOST_TIMEOUT_MS)): not now.
pub const REJECT_NO_ANSWER: u8 = 0x17;

/// +ciris: REJECT reason of a responder that accepted and then got no answer
/// from its own facilitator: not now.
pub const REJECT_PROBE_FAILED: u8 = 0x18;

/// +ciris: whether a REJECT reason says "not now" rather than "no": what it
/// names passes by itself, so a later proposal may be taken.
pub const fn reject_is_not_now(reason: u8) -> bool {
    matches!(
        reason,
        REJECT_BUSY
            | REJECT_PUNCH_FAILED
            | REJECT_NOT_YET
            | REJECT_COOLING_DOWN
            | REJECT_NO_FACILITATOR_YET
            | REJECT_TOO_MANY
            | REJECT_NO_ANSWER
            | REJECT_PROBE_FAILED
    )
}

/// HKDF `info` for the punch token. Shared with rns-rs; a different label
/// would make every punch frame fail the other side's check.
const PUNCH_TOKEN_INFO: &[u8] = b"rns-holepunch-v1";

/// A 16-byte upgrade session id, drawn by the initiator.
pub type SessionId = [u8; 16];

/// How a node learns its reflexive address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProbeProtocol {
    /// The `RNSP` request, answered by a facilitator node.
    #[default]
    Rnsp,
    /// An RFC 5389 Binding Request, answered by any STUN server.
    Stun,
}

impl ProbeProtocol {
    fn wire_value(self) -> u64 {
        match self {
            ProbeProtocol::Rnsp => 0,
            ProbeProtocol::Stun => 1,
        }
    }

    fn from_wire(value: u64) -> Self {
        // An unknown value falls back to RNSP, the protocol's original probe.
        if value == 1 {
            ProbeProtocol::Stun
        } else {
            ProbeProtocol::Rnsp
        }
    }
}

/// Why a signal body did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// The MSGTYPE is not one of the upgrade signals.
    UnknownMsgtype,
    /// The body is not a map carrying the fields this signal requires.
    Malformed,
}

/// One upgrade signal, as carried on the link's channel.
///
/// +ciris: REQUEST and READY are `#[non_exhaustive]`, since the fork keeps
/// adding keys an rns-rs decoder skips: outside this crate build them with
/// [`Signal::request`] and [`Signal::ready`], and match them with `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    #[non_exhaustive]
    Request {
        session: SessionId,
        facilitator: SocketAddr,
        initiator_public: SocketAddr,
        protocol: ProbeProtocol,
        /// +ciris: the initiator's host candidates ([`MAX_LOCAL_CANDIDATES`]
        /// at most), punched when both ends turn out to share a NAT.
        initiator_local: Vec<SocketAddr>,
        /// +ciris (leviculum#89): the initiator offers the two-sided commit.
        commit: bool,
        /// +ciris (leviculum#88): opaque bytes for the responder's host to
        /// decide on (CIRIS: the requester's signed contact grant).
        host_payload: Option<Vec<u8>>,
        /// +ciris: ports the initiator predicts its NAT will map toward the
        /// responder, on `initiator_public`'s IP ([`MAX_PREDICTED_PORTS`] at
        /// most); empty when its NAT kept one mapping or showed no steady
        /// step.
        initiator_predicted: Vec<u16>,
        /// +ciris: the initiator's NAT maps per destination at random, so
        /// no port can be predicted: it opens extra sockets toward the
        /// responder and asks the responder to spray its public IP
        /// ([`MAX_SPRAY_PORTS`] at most) to hit one of them.
        initiator_birthday: bool,
        /// +ciris (pair agreement): the initiator offers nomination (`"n"`):
        /// it names the pair both ends use by a flagged punch on it
        /// ([`punch_seq`]), and a responder that agrees settles only on that.
        initiator_nominates: bool,
        /// +ciris (pair agreement, `"k"`): the nomination secret. It travels
        /// only here, inside the encrypted link, never on the punch path; a
        /// nomination proves it ([`nomination_frame`]). Sent with `"n"`.
        nomination_secret: Option<NominationSecret>,
        /// +ciris (gap 1, `"e"`): where the initiator's session socket is
        /// reachable from anywhere: the external address its router mapped
        /// for that socket (PCP, NAT-PMP or UPnP-IGD), or its own address
        /// when it sits on no NAT. Sent only by a node whose host turned
        /// punch port mapping on. The responder punches it beside
        /// `initiator_public`, and connection reversal keys on it.
        initiator_reachable: Option<SocketAddr>,
        /// +ciris (gap 1, `"w"`): the initiator understands `"e"` and
        /// connection reversal. Without it from both ends, both punch.
        initiator_reverses: bool,
    },
    Accept {
        session: SessionId,
    },
    Reject {
        session: SessionId,
        reason: u8,
    },
    #[non_exhaustive]
    Ready {
        session: SessionId,
        responder_public: SocketAddr,
        /// +ciris: the responder's host candidates.
        responder_local: Vec<SocketAddr>,
        /// +ciris (leviculum#89): the responder agrees to the two-sided
        /// commit (it offers it only when the REQUEST did).
        commit: bool,
        /// +ciris: the responder's predicted ports, as in REQUEST.
        responder_predicted: Vec<u16>,
        /// +ciris: the responder's NAT is random, as in REQUEST.
        responder_birthday: bool,
        /// +ciris (pair agreement): the responder agrees to nomination (only
        /// when the REQUEST offered it).
        responder_nominated: bool,
        /// +ciris (review 6 finding 8, `"v"`): the responder holds the
        /// nomination secret the REQUEST carried ("k"), so it parses the
        /// 72-byte nominated punch frame. A responder from a build that knew
        /// "n" but not "k" answers "n" without this; the initiator then
        /// punches plain instead of sending frames it would drop.
        responder_holds_secret: bool,
        /// +ciris (gap 1, `"e"`): the responder's reachable address, as in
        /// REQUEST.
        responder_reachable: Option<SocketAddr>,
        /// +ciris (gap 1, `"w"`): the responder understands reversal, as in
        /// REQUEST.
        responder_reverses: bool,
    },
    Complete {
        session: SessionId,
        /// +ciris (leviculum#107): the path MTU this side's probe found
        /// (`"m"`), so the link moves at the smaller of both ends' finds.
        /// `None` is what every older peer sends: the link moves at
        /// [`super::DIRECT_LINK_MTU`], as before.
        mtu: Option<u32>,
        /// +ciris (leviculum#133, `"u"`): the sender takes a [`Self::PathMtu`]
        /// later, and until then a resource cut for any size the path may
        /// turn out to carry.
        takes_path_mtu: bool,
    },
    /// +ciris (leviculum#133): the path from the sender carries `mtu`, which
    /// it did not know when it sent its COMPLETE.
    PathMtu {
        session: SessionId,
        mtu: u32,
    },
}

impl Signal {
    /// +ciris: a REQUEST as rns-rs sends it: none of the fork's keys.
    pub fn request(
        session: SessionId,
        facilitator: SocketAddr,
        initiator_public: SocketAddr,
        protocol: ProbeProtocol,
    ) -> Self {
        Signal::Request {
            session,
            facilitator,
            initiator_public,
            protocol,
            initiator_local: Vec::new(),
            commit: false,
            host_payload: None,
            initiator_predicted: Vec::new(),
            initiator_birthday: false,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        }
    }

    /// +ciris: a READY as rns-rs sends it: none of the fork's keys.
    pub fn ready(session: SessionId, responder_public: SocketAddr) -> Self {
        Signal::Ready {
            session,
            responder_public,
            responder_local: Vec::new(),
            commit: false,
            responder_predicted: Vec::new(),
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        }
    }

    /// The channel MSGTYPE this signal travels under.
    pub fn msgtype(&self) -> u16 {
        match self {
            Signal::Request { .. } => MSG_UPGRADE_REQUEST,
            Signal::Accept { .. } => MSG_UPGRADE_ACCEPT,
            Signal::Reject { .. } => MSG_UPGRADE_REJECT,
            Signal::Ready { .. } => MSG_UPGRADE_READY,
            Signal::Complete { .. } => MSG_UPGRADE_COMPLETE,
            Signal::PathMtu { .. } => MSG_UPGRADE_PATH_MTU,
        }
    }

    /// The session this signal belongs to.
    pub fn session(&self) -> &SessionId {
        match self {
            Signal::Request { session, .. }
            | Signal::Accept { session }
            | Signal::Reject { session, .. }
            | Signal::Ready { session, .. }
            | Signal::Complete { session, .. }
            | Signal::PathMtu { session, .. } => session,
        }
    }

    /// Encode the body.
    ///
    /// Field order and integer widths follow rns-rs, so the bytes match
    /// theirs exactly, not just their decoder's tolerance (pinned in tests).
    /// `"p"` is written only for STUN: RNSP is the value an absent key means.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        match self {
            Signal::Request {
                session,
                facilitator,
                initiator_public,
                protocol,
                initiator_local,
                commit,
                host_payload,
                initiator_predicted,
                initiator_birthday,
                initiator_nominates,
                nomination_secret,
                initiator_reachable,
                initiator_reverses,
            } => {
                let stun = *protocol != ProbeProtocol::Rnsp;
                let local = !initiator_local.is_empty();
                msgpack::write_fixmap_header(
                    &mut buf,
                    3 + u8::from(stun)
                        + u8::from(local)
                        + u8::from(*commit)
                        + u8::from(host_payload.is_some())
                        + u8::from(!initiator_predicted.is_empty())
                        + u8::from(*initiator_birthday)
                        + u8::from(*initiator_nominates)
                        + u8::from(nomination_secret.is_some())
                        + u8::from(initiator_reachable.is_some())
                        + u8::from(*initiator_reverses),
                );
                write_session(&mut buf, session);
                msgpack::write_fixstr(&mut buf, "f");
                write_endpoint(&mut buf, facilitator);
                msgpack::write_fixstr(&mut buf, "a");
                write_endpoint(&mut buf, initiator_public);
                if stun {
                    msgpack::write_fixstr(&mut buf, "p");
                    msgpack::write_uint(&mut buf, protocol.wire_value());
                }
                if local {
                    write_local(&mut buf, initiator_local);
                }
                write_extras(&mut buf, *commit, host_payload.as_deref());
                write_predicted(&mut buf, initiator_predicted);
                write_birthday(&mut buf, *initiator_birthday);
                write_flag(&mut buf, "n", *initiator_nominates);
                if let Some(secret) = nomination_secret {
                    msgpack::write_fixstr(&mut buf, "k");
                    msgpack::write_bin(&mut buf, &secret.0);
                }
                write_reachable(&mut buf, *initiator_reachable, *initiator_reverses);
            }
            Signal::Accept { session } => {
                msgpack::write_fixmap_header(&mut buf, 1);
                write_session(&mut buf, session);
            }
            Signal::Complete {
                session,
                mtu,
                takes_path_mtu,
            } => {
                msgpack::write_fixmap_header(
                    &mut buf,
                    1 + u8::from(mtu.is_some()) + u8::from(*takes_path_mtu),
                );
                write_session(&mut buf, session);
                write_path_mtu(&mut buf, *mtu);
                write_flag(&mut buf, "u", *takes_path_mtu);
            }
            Signal::PathMtu { session, mtu } => {
                msgpack::write_fixmap_header(&mut buf, 2);
                write_session(&mut buf, session);
                write_path_mtu(&mut buf, Some(*mtu));
            }
            Signal::Reject { session, reason } => {
                msgpack::write_fixmap_header(&mut buf, 2);
                write_session(&mut buf, session);
                msgpack::write_fixstr(&mut buf, "r");
                msgpack::write_uint(&mut buf, u64::from(*reason));
            }
            Signal::Ready {
                session,
                responder_public,
                responder_local,
                commit,
                responder_predicted,
                responder_birthday,
                responder_nominated,
                responder_holds_secret,
                responder_reachable,
                responder_reverses,
            } => {
                let local = !responder_local.is_empty();
                msgpack::write_fixmap_header(
                    &mut buf,
                    2 + u8::from(local)
                        + u8::from(*commit)
                        + u8::from(!responder_predicted.is_empty())
                        + u8::from(*responder_birthday)
                        + u8::from(*responder_nominated)
                        + u8::from(*responder_holds_secret)
                        + u8::from(responder_reachable.is_some())
                        + u8::from(*responder_reverses),
                );
                write_session(&mut buf, session);
                msgpack::write_fixstr(&mut buf, "a");
                write_endpoint(&mut buf, responder_public);
                if local {
                    write_local(&mut buf, responder_local);
                }
                write_extras(&mut buf, *commit, None);
                write_predicted(&mut buf, responder_predicted);
                write_birthday(&mut buf, *responder_birthday);
                write_flag(&mut buf, "n", *responder_nominated);
                write_flag(&mut buf, "v", *responder_holds_secret);
                write_reachable(&mut buf, *responder_reachable, *responder_reverses);
            }
        }
        buf
    }

    /// Decode a body received under `msgtype`.
    ///
    /// Keys may come in any order and unknown keys are skipped, so a peer
    /// that adds fields later still decodes here.
    pub fn decode(msgtype: u16, data: &[u8]) -> Result<Self, WireError> {
        if !is_signal_msgtype(msgtype) {
            return Err(WireError::UnknownMsgtype);
        }
        let fields = Fields::parse(data).ok_or(WireError::Malformed)?;
        let session = fields.session.ok_or(WireError::Malformed)?;
        let signal = match msgtype {
            MSG_UPGRADE_REQUEST => Signal::Request {
                session,
                facilitator: fields.facilitator.ok_or(WireError::Malformed)?,
                initiator_public: fields.address.ok_or(WireError::Malformed)?,
                protocol: fields
                    .protocol
                    .map(ProbeProtocol::from_wire)
                    .unwrap_or(ProbeProtocol::Rnsp),
                initiator_local: fields.local,
                commit: fields.commit,
                host_payload: fields.host_payload,
                initiator_predicted: fields.predicted,
                initiator_birthday: fields.birthday,
                initiator_nominates: fields.nominate,
                nomination_secret: fields.nomination_secret,
                initiator_reachable: fields.reachable,
                initiator_reverses: fields.reverses,
            },
            MSG_UPGRADE_ACCEPT => Signal::Accept { session },
            MSG_UPGRADE_REJECT => Signal::Reject {
                session,
                reason: fields
                    .reason
                    .and_then(|r| u8::try_from(r).ok())
                    .ok_or(WireError::Malformed)?,
            },
            MSG_UPGRADE_READY => Signal::Ready {
                session,
                responder_public: fields.address.ok_or(WireError::Malformed)?,
                responder_local: fields.local,
                commit: fields.commit,
                responder_predicted: fields.predicted,
                responder_birthday: fields.birthday,
                responder_nominated: fields.nominate,
                responder_holds_secret: fields.holds_secret,
                responder_reachable: fields.reachable,
                responder_reverses: fields.reverses,
            },
            MSG_UPGRADE_PATH_MTU => Signal::PathMtu {
                session,
                mtu: fields.mtu.ok_or(WireError::Malformed)?,
            },
            _ => Signal::Complete {
                session,
                mtu: fields.mtu,
                takes_path_mtu: fields.takes_path_mtu,
            },
        };
        Ok(signal)
    }
}

/// The union of fields any signal may carry, as found in one body.
#[derive(Default)]
struct Fields {
    session: Option<SessionId>,
    facilitator: Option<SocketAddr>,
    address: Option<SocketAddr>,
    protocol: Option<u64>,
    reason: Option<u64>,
    local: Vec<SocketAddr>,
    commit: bool,
    host_payload: Option<Vec<u8>>,
    mtu: Option<u32>,
    takes_path_mtu: bool,
    predicted: Vec<u16>,
    birthday: bool,
    nominate: bool,
    holds_secret: bool,
    nomination_secret: Option<NominationSecret>,
    reachable: Option<SocketAddr>,
    reverses: bool,
}

impl Fields {
    fn parse(data: &[u8]) -> Option<Self> {
        let mut pos = 0;
        let count = msgpack::read_map_len(data, &mut pos)?;
        let mut fields = Fields::default();
        for _ in 0..count {
            let key = msgpack::read_msgpack_str(data, &mut pos)?;
            match key {
                b"s" => {
                    let bin = msgpack::read_msgpack_bin(data, &mut pos)?;
                    fields.session = Some(bin.try_into().ok()?);
                }
                b"f" => fields.facilitator = Some(read_endpoint(data, &mut pos)?),
                b"a" => fields.address = Some(read_endpoint(data, &mut pos)?),
                b"p" => fields.protocol = Some(msgpack::read_msgpack_uint(data, &mut pos)?),
                b"r" => fields.reason = Some(msgpack::read_msgpack_uint(data, &mut pos)?),
                b"l" => fields.local = read_local(data, &mut pos)?,
                b"c" => fields.commit = msgpack::read_bool(data, &mut pos)?,
                b"q" => fields.predicted = read_predicted(data, &mut pos)?,
                b"b" => fields.birthday = msgpack::read_bool(data, &mut pos)?,
                b"n" => fields.nominate = msgpack::read_bool(data, &mut pos)?,
                b"v" => fields.holds_secret = msgpack::read_bool(data, &mut pos)?,
                b"e" => fields.reachable = read_reachable(data, &mut pos)?,
                b"w" => fields.reverses = msgpack::read_bool(data, &mut pos)?,
                b"k" => {
                    let bin = msgpack::read_msgpack_bin(data, &mut pos)?;
                    fields.nomination_secret = Some(NominationSecret(bin.try_into().ok()?));
                }
                b"h" => {
                    let bin = msgpack::read_msgpack_bin(data, &mut pos)?;
                    if bin.len() > MAX_HOST_PAYLOAD {
                        return None;
                    }
                    fields.host_payload = Some(bin.to_vec());
                }
                b"m" => fields.mtu = read_path_mtu(data, &mut pos)?,
                b"u" => fields.takes_path_mtu = msgpack::read_bool(data, &mut pos)?,
                _ => msgpack::skip_msgpack_value(data, &mut pos)?,
            }
        }
        Some(fields)
    }
}

fn write_session(buf: &mut Vec<u8>, session: &SessionId) {
    msgpack::write_fixstr(buf, "s");
    msgpack::write_bin(buf, session);
}

/// An endpoint is `[addr_bytes, port]`: 4 bytes for IPv4, 16 for IPv6.
fn write_endpoint(buf: &mut Vec<u8>, addr: &SocketAddr) {
    msgpack::write_fixarray_header(buf, 2);
    match addr.ip() {
        IpAddr::V4(ip) => msgpack::write_bin(buf, &ip.octets()),
        IpAddr::V6(ip) => msgpack::write_bin(buf, &ip.octets()),
    }
    msgpack::write_uint(buf, u64::from(addr.port()));
}

/// +ciris: `"c"` (the two-sided commit, leviculum#89) and `"h"` (the host
/// payload, leviculum#88), each written only when set, so a signal without
/// them is byte for byte what rns-rs sends; an rns-rs decoder skips both.
fn write_extras(buf: &mut Vec<u8>, commit: bool, host_payload: Option<&[u8]>) {
    if commit {
        msgpack::write_fixstr(buf, "c");
        msgpack::write_bool(buf, true);
    }
    if let Some(payload) = host_payload {
        msgpack::write_fixstr(buf, "h");
        msgpack::write_bin(buf, payload);
    }
}

/// +ciris: `"q"`, the sender's predicted ports, as an array of uints.
/// Written only when there are any, so a signal without them is byte for
/// byte what it was; an older decoder skips the unknown key.
fn write_predicted(buf: &mut Vec<u8>, ports: &[u16]) {
    if ports.is_empty() {
        return;
    }
    let ports = &ports[..ports.len().min(MAX_PREDICTED_PORTS)];
    msgpack::write_fixstr(buf, "q");
    // Not a fixarray: that holds 15 at most, under the cap.
    msgpack::write_array_header(buf, ports.len());
    for port in ports {
        msgpack::write_uint(buf, u64::from(*port));
    }
}

/// +ciris: `"b"`, written only when set (see [`Signal::Request`]'s
/// `initiator_birthday`); an older decoder skips it.
fn write_birthday(buf: &mut Vec<u8>, birthday: bool) {
    if birthday {
        msgpack::write_fixstr(buf, "b");
        msgpack::write_bool(buf, true);
    }
}

/// +ciris: a boolean key, written only when set; an older decoder skips it.
fn write_flag(buf: &mut Vec<u8>, key: &str, value: bool) {
    if value {
        msgpack::write_fixstr(buf, key);
        msgpack::write_bool(buf, true);
    }
}

/// +ciris (gap 1): `"e"` (the sender's reachable address) and `"w"` (it
/// understands reversal), each written only when set; an older decoder
/// skips both.
fn write_reachable(buf: &mut Vec<u8>, reachable: Option<SocketAddr>, reverses: bool) {
    if let Some(addr) = reachable {
        msgpack::write_fixstr(buf, "e");
        write_endpoint(buf, &addr);
    }
    write_flag(buf, "w", reverses);
}

/// +ciris (gap 1): `"e"`, kept only when it can be punched: port 0 and an
/// unspecified address are dropped (the key is skipped, not an error).
fn read_reachable(data: &[u8], pos: &mut usize) -> Option<Option<SocketAddr>> {
    let addr = read_endpoint(data, pos)?;
    Some((addr.port() != 0 && !addr.ip().is_unspecified()).then_some(addr))
}

/// Ports past [`MAX_PREDICTED_PORTS`], below 1024 (well-known, never a NAT
/// mapping worth knocking on) and over 65535 are skipped, not kept.
fn read_predicted(data: &[u8], pos: &mut usize) -> Option<Vec<u16>> {
    let len = msgpack::read_array_len(data, pos)?;
    let mut out = Vec::new();
    for _ in 0..len {
        let port = msgpack::read_msgpack_uint(data, pos)?;
        if out.len() < MAX_PREDICTED_PORTS {
            if let Ok(port) = u16::try_from(port) {
                // +ciris (review item 2): never a well-known port.
                if port >= 1024 && !out.contains(&port) {
                    out.push(port);
                }
            }
        }
    }
    Some(out)
}

/// +ciris: `"l"`, the sender's host candidates, as an array of endpoints.
/// Written only when there are any, so a signal without them is byte for
/// byte what rns-rs sends; an rns-rs decoder skips the unknown key.
fn write_local(buf: &mut Vec<u8>, local: &[SocketAddr]) {
    let local = &local[..local.len().min(MAX_LOCAL_CANDIDATES)];
    msgpack::write_fixstr(buf, "l");
    msgpack::write_fixarray_header(buf, local.len());
    for addr in local {
        write_endpoint(buf, addr);
    }
}

/// The candidates past [`MAX_LOCAL_CANDIDATES`] are skipped, not kept.
fn read_local(data: &[u8], pos: &mut usize) -> Option<Vec<SocketAddr>> {
    let len = msgpack::read_array_len(data, pos)?;
    let mut out = Vec::new();
    for _ in 0..len {
        if out.len() < MAX_LOCAL_CANDIDATES {
            out.push(read_endpoint(data, pos)?);
        } else {
            msgpack::skip_msgpack_value(data, pos)?;
        }
    }
    Some(out)
}

fn read_endpoint(data: &[u8], pos: &mut usize) -> Option<SocketAddr> {
    let len = msgpack::read_array_len(data, pos)?;
    if len < 2 {
        return None;
    }
    let ip = ip_from_bytes(msgpack::read_msgpack_bin(data, pos)?)?;
    let port = u16::try_from(msgpack::read_msgpack_uint(data, pos)?).ok()?;
    for _ in 2..len {
        msgpack::skip_msgpack_value(data, pos)?;
    }
    Some(SocketAddr::new(ip, port))
}

fn ip_from_bytes(bytes: &[u8]) -> Option<IpAddr> {
    if let Ok(v4) = <[u8; 4]>::try_from(bytes) {
        Some(IpAddr::V4(Ipv4Addr::from(v4)))
    } else if let Ok(v6) = <[u8; 16]>::try_from(bytes) {
        Some(IpAddr::V6(Ipv6Addr::from(v6)))
    } else {
        None
    }
}

/// The secret both punch frames carry, bound to this link and this session.
///
/// `HKDF-SHA256(ikm = link key, salt = session id, info = "rns-holepunch-v1")`,
/// 32 bytes. The link key is the 64-byte key both ends derived at link
/// establishment, so only the two link endpoints can compute it, and a fresh
/// session id gives a fresh token.
pub fn punch_token(link_key: &[u8], session: &SessionId) -> [u8; 32] {
    let mut token = [0u8; 32];
    derive_key(link_key, Some(session), Some(PUNCH_TOKEN_INFO), &mut token);
    token
}

// RNSP probe

const RNSP_MAGIC: &[u8; 4] = b"RNSP";
const RNSP_VERSION: u8 = 1;
/// Length of an RNSP request: magic, version, nonce.
pub const RNSP_REQUEST_LEN: usize = 4 + 1 + 16;
const FAMILY_V4: u8 = 4;
const FAMILY_V6: u8 = 6;

/// An RNSP request carrying `nonce`, which the facilitator echoes.
pub fn rnsp_request(nonce: &[u8; 16]) -> [u8; RNSP_REQUEST_LEN] {
    let mut out = [0u8; RNSP_REQUEST_LEN];
    out[..4].copy_from_slice(RNSP_MAGIC);
    out[4] = RNSP_VERSION;
    out[5..].copy_from_slice(nonce);
    out
}

/// Facilitator side: the nonce of a well-formed RNSP request.
pub fn parse_rnsp_request(data: &[u8]) -> Option<[u8; 16]> {
    if data.len() != RNSP_REQUEST_LEN || &data[..4] != RNSP_MAGIC || data[4] != RNSP_VERSION {
        return None;
    }
    data[5..].try_into().ok()
}

/// Facilitator side: the answer telling the prober where it was seen from.
pub fn rnsp_response(nonce: &[u8; 16], observed: &SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(RNSP_REQUEST_LEN + 1 + 16 + 2);
    out.extend_from_slice(RNSP_MAGIC);
    out.push(RNSP_VERSION);
    out.extend_from_slice(nonce);
    match observed.ip() {
        IpAddr::V4(ip) => {
            out.push(FAMILY_V4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(FAMILY_V6);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&observed.port().to_be_bytes());
    out
}

/// Prober side: the observed address in an RNSP answer to `nonce`.
pub fn parse_rnsp_response(data: &[u8], nonce: &[u8; 16]) -> Option<SocketAddr> {
    if data.len() < RNSP_REQUEST_LEN + 1
        || &data[..4] != RNSP_MAGIC
        || data[4] != RNSP_VERSION
        || &data[5..RNSP_REQUEST_LEN] != nonce
    {
        return None;
    }
    let rest = &data[RNSP_REQUEST_LEN + 1..];
    let addr_len = match data[RNSP_REQUEST_LEN] {
        FAMILY_V4 => 4,
        FAMILY_V6 => 16,
        _ => return None,
    };
    if rest.len() < addr_len + 2 {
        return None;
    }
    let ip = ip_from_bytes(&rest[..addr_len])?;
    let port = u16::from_be_bytes([rest[addr_len], rest[addr_len + 1]]);
    Some(SocketAddr::new(ip, port))
}

// RNSP change request (+ciris, gap 5): the filtering test

/// A change request asks for an answer from another port of the facilitator.
pub const RNSP_CHANGE_PORT: u8 = 0x01;
/// A change request asks for an answer from another IP of the facilitator.
pub const RNSP_CHANGE_IP: u8 = 0x02;
/// Every change a request may ask for.
pub const RNSP_CHANGE_ALL: u8 = RNSP_CHANGE_PORT | RNSP_CHANGE_IP;
/// Marks the facilitator's confirmation, sent from the address probed; its
/// low bits say which changed answers it sent.
pub const RNSP_CHANGE_CONFIRM: u8 = 0x80;
/// The largest answer to a change request: an RNSP answer for an IPv6
/// address and one byte saying what it is.
pub const RNSP_CHANGE_RESPONSE_MAX: usize = RNSP_REQUEST_LEN + 1 + 16 + 2 + 1;
/// Length of a change request: an RNSP request, the change byte, and zeros,
/// as long as the three answers it can draw together (the confirmation and
/// two changed answers), so a forged source is never amplified (RFC 5780
/// section 9).
pub const RNSP_CHANGE_REQUEST_LEN: usize = 3 * RNSP_CHANGE_RESPONSE_MAX;

/// +ciris (gap 5): an RNSP change request for `nonce`, asking for the
/// answers `changes` names ([`RNSP_CHANGE_PORT`], [`RNSP_CHANGE_IP`]). A
/// facilitator that does not know it ignores it: it is not the 21-byte
/// request [`parse_rnsp_request`] takes.
pub fn rnsp_change_request(nonce: &[u8; 16], changes: u8) -> [u8; RNSP_CHANGE_REQUEST_LEN] {
    let mut out = [0u8; RNSP_CHANGE_REQUEST_LEN];
    out[..RNSP_REQUEST_LEN].copy_from_slice(&rnsp_request(nonce));
    out[RNSP_REQUEST_LEN] = changes & RNSP_CHANGE_ALL;
    out
}

/// Facilitator side: the nonce and the changes asked for by a well-formed
/// change request (full length, a known non-empty change byte, zero padding).
pub fn parse_rnsp_change_request(data: &[u8]) -> Option<([u8; 16], u8)> {
    if data.len() != RNSP_CHANGE_REQUEST_LEN {
        return None;
    }
    let changes = data[RNSP_REQUEST_LEN];
    if changes == 0
        || changes & !RNSP_CHANGE_ALL != 0
        || data[RNSP_REQUEST_LEN + 1..].iter().any(|b| *b != 0)
    {
        return None;
    }
    Some((parse_rnsp_request(&data[..RNSP_REQUEST_LEN])?, changes))
}

/// Facilitator side: an answer to a change request: the RNSP answer, then
/// `kind` ([`RNSP_CHANGE_CONFIRM`] with the changes sent, or the one change
/// this answer is).
pub fn rnsp_change_response(nonce: &[u8; 16], observed: &SocketAddr, kind: u8) -> Vec<u8> {
    let mut out = rnsp_response(nonce, observed);
    out.push(kind);
    out
}

/// Prober side: the observed address and the kind byte of an answer to the
/// change request for `nonce`.
pub fn parse_rnsp_change_response(data: &[u8], nonce: &[u8; 16]) -> Option<(SocketAddr, u8)> {
    let observed = parse_rnsp_response(data, nonce)?;
    let base = rnsp_response(nonce, &observed).len();
    if data.len() != base + 1 {
        return None;
    }
    Some((observed, data[base]))
}

// STUN (RFC 5389), the subset a Binding exchange needs

const STUN_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const STUN_HEADER_LEN: usize = 20;

/// A Binding Request with no attributes.
pub fn stun_binding_request(txn: &[u8; 12]) -> [u8; STUN_HEADER_LEN] {
    let mut out = [0u8; STUN_HEADER_LEN];
    out[..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    // Bytes 2..4 stay zero: no attributes.
    out[4..8].copy_from_slice(&STUN_COOKIE.to_be_bytes());
    out[8..].copy_from_slice(txn);
    out
}

/// Facilitator side: the transaction id of a Binding Request.
///
/// A facilitator answers STUN as well as RNSP, so a peer configured for
/// either protocol can probe a leviculum facilitator.
pub fn parse_stun_binding_request(data: &[u8]) -> Option<[u8; 12]> {
    if data.len() < STUN_HEADER_LEN
        || u16::from_be_bytes([data[0], data[1]]) != STUN_BINDING_REQUEST
        || u32::from_be_bytes([data[4], data[5], data[6], data[7]]) != STUN_COOKIE
    {
        return None;
    }
    data[8..STUN_HEADER_LEN].try_into().ok()
}

/// Facilitator side: a Binding Success carrying XOR-MAPPED-ADDRESS.
pub fn stun_binding_response(txn: &[u8; 12], observed: &SocketAddr) -> Vec<u8> {
    let mut value = Vec::with_capacity(20);
    value.push(0);
    let port = observed.port() ^ (STUN_COOKIE >> 16) as u16;
    match observed.ip() {
        IpAddr::V4(ip) => {
            value.push(0x01);
            value.extend_from_slice(&port.to_be_bytes());
            value.extend_from_slice(&xor_address(&ip.octets(), txn));
        }
        IpAddr::V6(ip) => {
            value.push(0x02);
            value.extend_from_slice(&port.to_be_bytes());
            value.extend_from_slice(&xor_address(&ip.octets(), txn));
        }
    }
    let mut out = Vec::with_capacity(STUN_HEADER_LEN + 4 + value.len());
    out.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    out.extend_from_slice(&((4 + value.len()) as u16).to_be_bytes());
    out.extend_from_slice(&STUN_COOKIE.to_be_bytes());
    out.extend_from_slice(txn);
    out.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(&value);
    out
}

/// Prober side: the reflexive address in a Binding Success for `txn`.
///
/// XOR-MAPPED-ADDRESS wins; plain MAPPED-ADDRESS is read only when the
/// server sent no XOR form (RFC 3489-era servers).
pub fn parse_stun_binding_response(data: &[u8], txn: &[u8; 12]) -> Option<SocketAddr> {
    if data.len() < STUN_HEADER_LEN
        || u16::from_be_bytes([data[0], data[1]]) != STUN_BINDING_SUCCESS
        || u32::from_be_bytes([data[4], data[5], data[6], data[7]]) != STUN_COOKIE
        || &data[8..STUN_HEADER_LEN] != txn
    {
        return None;
    }
    let body_len = usize::from(u16::from_be_bytes([data[2], data[3]]));
    let body = data.get(STUN_HEADER_LEN..STUN_HEADER_LEN + body_len)?;

    let mut plain = None;
    let mut rest = body;
    while rest.len() >= 4 {
        let kind = u16::from_be_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        let value = rest.get(4..4 + len)?;
        match kind {
            STUN_ATTR_XOR_MAPPED_ADDRESS => return parse_stun_address(value, Some(txn)),
            STUN_ATTR_MAPPED_ADDRESS if plain.is_none() => {
                plain = parse_stun_address(value, None);
            }
            _ => {}
        }
        // Attribute values are padded to a 4-byte boundary.
        let advance = 4 + len.div_ceil(4) * 4;
        rest = rest.get(advance..).unwrap_or(&[]);
    }
    plain
}

/// A (XOR-)MAPPED-ADDRESS value; `txn` is `Some` for the XOR form.
fn parse_stun_address(value: &[u8], txn: Option<&[u8; 12]>) -> Option<SocketAddr> {
    if value.len() < 4 {
        return None;
    }
    let mut port = u16::from_be_bytes([value[2], value[3]]);
    let addr_len = match value[1] {
        0x01 => 4,
        0x02 => 16,
        _ => return None,
    };
    let raw = value.get(4..4 + addr_len)?;
    let ip = match txn {
        Some(txn) => {
            port ^= (STUN_COOKIE >> 16) as u16;
            ip_from_bytes(&xor_address(raw, txn))?
        }
        None => ip_from_bytes(raw)?,
    };
    Some(SocketAddr::new(ip, port))
}

/// XOR an address with the cookie, then (IPv6 only) the transaction id.
fn xor_address(addr: &[u8], txn: &[u8; 12]) -> Vec<u8> {
    let cookie = STUN_COOKIE.to_be_bytes();
    addr.iter()
        .enumerate()
        .map(|(i, b)| {
            let mask = if i < 4 { cookie[i] } else { txn[i - 4] };
            b ^ mask
        })
        .collect()
}

// Punch frames

const PUNCH_MAGIC: &[u8; 4] = b"RNSH";
const ACK_MAGIC: &[u8; 4] = b"RNSA";
/// Length of every punch and ack frame.
pub const PUNCH_FRAME_LEN: usize = 4 + 16 + 32 + 4;
/// The sequence number a keepalive carries; ordinary punches count up from 0.
pub const KEEPALIVE_SEQ: u32 = u32::MAX;

/// +ciris (pair agreement): how many low bits of a punch's sequence number
/// name the target it was sent to (an index into the sender's own target
/// list). The ack echoes the number, so the sender can tell an ack for a
/// punch it sent to THAT address (a symmetric pair, RFC 8445 7.2.5.2.1) from
/// one for a punch it sent elsewhere.
pub const PUNCH_TARGET_BITS: u32 = 5;
/// +ciris (pair agreement): the most targets a punch can name.
pub const PUNCH_TARGETS_MAX: usize = 1 << PUNCH_TARGET_BITS;
/// +ciris (pair agreement): the bit that makes a punch a NOMINATION: the
/// initiator, once settled, sends it on the pair it chose, and a responder
/// that agreed to nomination takes the address it arrived from. Bit 31 stays
/// clear in every punch sequence number, so none is ever [`KEEPALIVE_SEQ`]
/// or an MTU probe's.
pub const NOMINATE_BIT: u32 = 1 << 30;
const PUNCH_COUNTER_MAX: u32 = 1 << (30 - PUNCH_TARGET_BITS);

/// +ciris (pair agreement): the sequence number of a punch: `counter` (taken
/// modulo its width), the index of the target it goes to, and whether it
/// nominates. A peer that predates this echoes it like any other number.
pub const fn punch_seq(counter: u32, target: usize, nominate: bool) -> u32 {
    let index = (target as u32) & (PUNCH_TARGETS_MAX as u32 - 1);
    let flag = if nominate { NOMINATE_BIT } else { 0 };
    flag | ((counter % PUNCH_COUNTER_MAX) << PUNCH_TARGET_BITS) | index
}

/// +ciris (pair agreement): the target index a punch's (or its ack's)
/// sequence number names.
pub const fn punch_seq_target(seq: u32) -> usize {
    (seq & (PUNCH_TARGETS_MAX as u32 - 1)) as usize
}

/// +ciris (pair agreement): whether a punch's (or its ack's) sequence
/// number nominates. Never true for a keepalive or an MTU probe.
pub const fn punch_seq_nominates(seq: u32) -> bool {
    seq & (1 << 31) == 0 && seq & NOMINATE_BIT != 0
}

/// Which of the two punch frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchKind {
    /// "I am sending to you" (also the keepalive).
    Punch,
    /// "Your punch reached me", echoing its sequence number.
    Ack,
}

/// A punch or ack frame for this session.
pub fn punch_frame(
    kind: PunchKind,
    session: &SessionId,
    token: &[u8; 32],
    seq: u32,
) -> [u8; PUNCH_FRAME_LEN] {
    let mut out = [0u8; PUNCH_FRAME_LEN];
    out[..4].copy_from_slice(match kind {
        PunchKind::Punch => PUNCH_MAGIC,
        PunchKind::Ack => ACK_MAGIC,
    });
    out[4..20].copy_from_slice(session);
    out[20..52].copy_from_slice(token);
    out[52..].copy_from_slice(&seq.to_be_bytes());
    out
}

/// +ciris (pair agreement): the nomination secret's length (`"k"`).
pub const NOMINATION_SECRET_LEN: usize = 16;

/// +ciris (pair agreement): the nomination secret (`"k"`). Its `Debug` says
/// only that one is there, so no log line, diagnostic or panic message can
/// print it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NominationSecret(pub [u8; NOMINATION_SECRET_LEN]);

impl core::fmt::Debug for NominationSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("NominationSecret(..)")
    }
}
/// +ciris (pair agreement): a nomination: a punch frame (its token, its
/// nominate-flagged sequence number) and a 16-byte proof of the nomination
/// secret over those 56 bytes. Parsed as a punch by every leviculum parser,
/// so a direct interface acks it like one.
pub const NOMINATION_FRAME_LEN: usize = PUNCH_FRAME_LEN + 16;
const NOMINATION_INFO: &[u8] = b"leviculum direct-link nomination";

fn nomination_proof(frame: &[u8], secret: &NominationSecret) -> [u8; 16] {
    let mut proof = [0u8; 16];
    derive_key(&secret.0, Some(frame), Some(NOMINATION_INFO), &mut proof);
    proof
}

/// +ciris (pair agreement): the nomination for `seq` (which carries
/// [`NOMINATE_BIT`]): the punch frame, then the proof of `secret` over it.
pub fn nomination_frame(
    session: &SessionId,
    token: &[u8; 32],
    seq: u32,
    secret: &NominationSecret,
) -> [u8; NOMINATION_FRAME_LEN] {
    let punch = punch_frame(PunchKind::Punch, session, token, seq);
    let mut out = [0u8; NOMINATION_FRAME_LEN];
    out[..PUNCH_FRAME_LEN].copy_from_slice(&punch);
    out[PUNCH_FRAME_LEN..].copy_from_slice(&nomination_proof(&punch, secret));
    out
}

/// +ciris (pair agreement): whether `frame` is a nomination that proves
/// `secret`. A punch with the nominate bit and no (or a wrong) proof is not.
pub fn nomination_proven(frame: &[u8], secret: &NominationSecret) -> bool {
    if frame.len() != NOMINATION_FRAME_LEN {
        return false;
    }
    // Compared in constant time: how far a guess matched never shows.
    let expected = nomination_proof(&frame[..PUNCH_FRAME_LEN], secret);
    frame[PUNCH_FRAME_LEN..]
        .iter()
        .zip(expected.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// The kind and sequence of a frame that belongs to this session.
pub fn parse_punch_frame(
    data: &[u8],
    session: &SessionId,
    token: &[u8; 32],
) -> Option<(PunchKind, u32)> {
    let kind = punch_frame_kind(data)?;
    if &data[4..20] != session || &data[20..52] != token {
        return None;
    }
    Some((
        kind,
        u32::from_be_bytes([data[52], data[53], data[54], data[55]]),
    ))
}

/// The kind of a punch-shaped frame, whatever session it claims.
///
/// A direct interface drops every such frame instead of handing it to
/// transport. No Reticulum packet can look like one: its second byte would
/// be a hop count of 78.
pub fn punch_frame_kind(data: &[u8]) -> Option<PunchKind> {
    // +ciris (pair agreement): a nomination is a punch frame with a proof
    // appended; only a peer that negotiated "n" is ever sent one.
    let nomination = data.len() == NOMINATION_FRAME_LEN && &data[..4] == PUNCH_MAGIC;
    if data.len() != PUNCH_FRAME_LEN && !nomination {
        return None;
    }
    match &data[..4] {
        m if m == PUNCH_MAGIC => Some(PunchKind::Punch),
        m if m == ACK_MAGIC => Some(PunchKind::Ack),
        _ => None,
    }
}

/// +ciris: length of a knock: 16 random bytes. Recognised by its length
/// alone, which no other datagram on a punch or direct socket has: a punch or
/// ack frame is [`PUNCH_FRAME_LEN`] (56), an MTU probe larger, an RNSP
/// request 21, a STUN request 20, and no Reticulum packet is shorter than 19
/// (a 2-byte header, a 16-byte address, the context byte).
pub const KNOCK_LEN: usize = 16;

/// +ciris (review items 1, D/E): a knock, sent to ports that may belong to
/// anyone on the peer's NAT (the spray, the predicted ports). Its only job is
/// to open this node's own NAT filter toward that port, so the peer's tokened
/// punch from it gets in. It is `pad`, 16 random bytes: no session id, no
/// token and no fixed magic, nothing a stranger on that IP could tie to a
/// session, replay or fingerprint as leviculum. A peer ignores it.
pub fn knock_frame(pad: &[u8; KNOCK_LEN]) -> [u8; KNOCK_LEN] {
    *pad
}

/// +ciris: whether `data` is a knock (never a punch, an ack or data).
pub fn is_knock(data: &[u8]) -> bool {
    data.len() == KNOCK_LEN
}

/// +ciris (leviculum#104): the magic of a path-MTU probe.
const MTU_PROBE_MAGIC: &[u8; 4] = b"RNSM";

/// +ciris (leviculum#104): the probe sizes, largest first. Each is the size
/// of the UDP payload, which is what a Reticulum packet at that MTU fills:
/// `DIRECT_LINK_MTU`, then the IPv6 minimum link MTU, then (leviculum#107)
/// what an IPv6 path of exactly that minimum carries once its 40-byte IPv6
/// and 8-byte UDP headers are paid. A path that carries none (a tunnel, an
/// APN or 464XLAT clamping below it) signals no MTU, so links over it hold
/// the base 500. A peer that answers probes acks any size it receives
/// whole, so a step added here needs nothing new from it.
pub const MTU_PROBE_STEPS: [u32; 3] = [super::DIRECT_LINK_MTU, 1280, 1232];

/// The high half of the sequence number a probe carries, and its ack echoes.
const MTU_PROBE_SEQ_TAG: u32 = 0xFFFE_0000;

/// +ciris (leviculum#104): a path-MTU probe of `size` bytes for this
/// session: a punch frame with its own magic, the probe's size in its
/// sequence number, zero-padded to `size`. The peer answers with an ordinary
/// [`PunchKind::Ack`] echoing that sequence number. A peer that predates
/// probes does not recognise the frame (its length is not
/// [`PUNCH_FRAME_LEN`]), hands it to transport, which drops it as a
/// malformed packet, and never acks, which reads as "too large".
pub fn mtu_probe_frame(session: &SessionId, token: &[u8; 32], size: u32) -> alloc::vec::Vec<u8> {
    let size = (size as usize).max(PUNCH_FRAME_LEN);
    let mut out = alloc::vec![0u8; size];
    out[..4].copy_from_slice(MTU_PROBE_MAGIC);
    out[4..20].copy_from_slice(session);
    out[20..52].copy_from_slice(token);
    out[52..56].copy_from_slice(&mtu_probe_seq(size as u32).to_be_bytes());
    out
}

/// The sequence number a probe of `size` bytes carries.
pub const fn mtu_probe_seq(size: u32) -> u32 {
    MTU_PROBE_SEQ_TAG | (size & 0xFFFF)
}

/// Whether `data` is probe-shaped, whatever session it claims. A direct
/// interface never hands one to transport.
pub fn is_mtu_probe(data: &[u8]) -> bool {
    data.len() >= PUNCH_FRAME_LEN && &data[..4] == MTU_PROBE_MAGIC
}

/// The sequence number to ack for a probe that belongs to this session and
/// arrived whole: its length matches the size it names.
pub fn parse_mtu_probe(data: &[u8], session: &SessionId, token: &[u8; 32]) -> Option<u32> {
    if !is_mtu_probe(data) || &data[4..20] != session || &data[20..52] != token {
        return None;
    }
    let seq = u32::from_be_bytes([data[52], data[53], data[54], data[55]]);
    (seq == mtu_probe_seq(data.len() as u32)).then_some(seq)
}

/// The probe size an ack's sequence number confirms, if it is a probe ack.
pub const fn mtu_probe_acked_size(seq: u32) -> Option<u32> {
    if seq & 0xFFFF_0000 == MTU_PROBE_SEQ_TAG {
        Some(seq & 0xFFFF)
    } else {
        None
    }
}

/// +ciris (leviculum#107): `"m"`, the path MTU a COMPLETE carries, written
/// only when set. A COMPLETE goes only to a peer on the two-sided commit
/// (leviculum#89), so rns-rs never sees one; a leviculum peer from before
/// this field skips the unknown key (its decoder always has), and so would
/// rns-rs's, which looks keys up by name in a decoded map.
fn write_path_mtu(buf: &mut Vec<u8>, mtu: Option<u32>) {
    if let Some(mtu) = mtu {
        msgpack::write_fixstr(buf, "m");
        msgpack::write_uint(buf, u64::from(mtu));
    }
}

/// `"m"` as sent, or `None` when it is not an unsigned integer that fits a
/// `u32`: such a value is skipped rather than refusing the signal, so a later
/// encoding of the field reads here as absent.
fn read_path_mtu(data: &[u8], pos: &mut usize) -> Option<Option<u32>> {
    let mut at = *pos;
    if let Some(value) = msgpack::read_msgpack_uint(data, &mut at) {
        *pos = at;
        return Some(u32::try_from(value).ok());
    }
    msgpack::skip_msgpack_value(data, pos)?;
    Some(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const SESSION: SessionId = [0x11; 16];

    fn facilitator() -> SocketAddr {
        "203.0.113.7:4343".parse().unwrap()
    }

    fn public_v4() -> SocketAddr {
        "198.51.100.23:40000".parse().unwrap()
    }

    fn public_v6() -> SocketAddr {
        "[2001:db8::1]:5".parse().unwrap()
    }

    // The golden bodies below were produced by rns-rs 0.7.3's own encoder
    // (`rns-core/src/holepunch/engine.rs`, commit 98205ea) for the same
    // inputs, so equality here is equality with their wire.

    #[test]
    fn request_rnsp_matches_rns_rs_bytes() {
        let signal = Signal::Request {
            session: SESSION,
            facilitator: facilitator(),
            initiator_public: public_v4(),
            protocol: ProbeProtocol::Rnsp,
            initiator_local: Vec::new(),
            commit: false,
            initiator_predicted: alloc::vec::Vec::new(),
            host_payload: None,
            initiator_birthday: false,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        };
        let golden = hex(
            "83a173c41011111111111111111111111111111111a16692c404cb007107cd10f7a16192c404c6336417cd9c40",
        );
        assert_eq!(signal.encode(), golden);
        assert_eq!(Signal::decode(MSG_UPGRADE_REQUEST, &golden), Ok(signal));
    }

    #[test]
    fn request_stun_v6_matches_rns_rs_bytes() {
        let signal = Signal::Request {
            session: SESSION,
            facilitator: facilitator(),
            initiator_public: public_v6(),
            protocol: ProbeProtocol::Stun,
            initiator_local: Vec::new(),
            commit: false,
            initiator_predicted: alloc::vec::Vec::new(),
            host_payload: None,
            initiator_birthday: false,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        };
        let golden = hex(
            "84a173c41011111111111111111111111111111111a16692c404cb007107cd10f7a16192c41020010db800000000000000000000000105a17001",
        );
        assert_eq!(signal.encode(), golden);
        assert_eq!(Signal::decode(MSG_UPGRADE_REQUEST, &golden), Ok(signal));
    }

    #[test]
    fn short_signals_match_rns_rs_bytes() {
        let cases = [
            (
                Signal::Accept { session: SESSION },
                "81a173c41011111111111111111111111111111111",
            ),
            (
                Signal::Reject {
                    session: SESSION,
                    reason: REJECT_BUSY,
                },
                "82a173c41011111111111111111111111111111111a17202",
            ),
            (
                Signal::Ready {
                    session: SESSION,
                    responder_public: public_v4(),
                    responder_local: Vec::new(),
                    commit: false,
                    responder_predicted: alloc::vec::Vec::new(),
                    responder_birthday: false,
                    responder_nominated: false,
                    responder_holds_secret: false,
                    responder_reachable: None,
                    responder_reverses: false,
                },
                "82a173c41011111111111111111111111111111111a16192c404c6336417cd9c40",
            ),
            (
                Signal::Complete {
                    session: SESSION,
                    mtu: None,
                    takes_path_mtu: false,
                },
                "81a173c41011111111111111111111111111111111",
            ),
        ];
        for (signal, golden) in cases {
            let golden = hex(golden);
            assert_eq!(signal.encode(), golden, "{signal:?}");
            assert_eq!(Signal::decode(signal.msgtype(), &golden), Ok(signal));
        }
    }

    #[test]
    fn punch_token_matches_rns_rs() {
        let key: Vec<u8> = (0u8..64).collect();
        assert_eq!(
            punch_token(&key, &SESSION).to_vec(),
            hex("7f73b9da94a1bf8f00e01f7322a12b221245a3b8e853a122e9464e17cb872019")
        );
    }

    #[test]
    fn decode_tolerates_key_order_and_unknown_keys() {
        // {"x": nil, "a": [..], "s": .., } for READY: reordered, one extra key.
        let mut body = Vec::new();
        msgpack::write_fixmap_header(&mut body, 3);
        msgpack::write_fixstr(&mut body, "x");
        msgpack::write_nil(&mut body);
        msgpack::write_fixstr(&mut body, "a");
        write_endpoint(&mut body, &public_v6());
        write_session(&mut body, &SESSION);
        assert_eq!(
            Signal::decode(MSG_UPGRADE_READY, &body),
            Ok(Signal::Ready {
                session: SESSION,
                responder_public: public_v6(),
                responder_local: Vec::new(),
                commit: false,
                responder_predicted: alloc::vec::Vec::new(),
                responder_birthday: false,
                responder_nominated: false,
                responder_holds_secret: false,
                responder_reachable: None,
                responder_reverses: false,
            })
        );
    }

    /// +ciris: predicted ports ride `"q"` on REQUEST and READY, round-trip,
    /// are capped at [`MAX_PREDICTED_PORTS`], and drop port 0 and repeats.
    #[test]
    fn predicted_ports_round_trip_and_are_capped() {
        let many: Vec<u16> = (40_000..40_000 + 2 * MAX_PREDICTED_PORTS as u16).collect();
        let request = Signal::Request {
            session: SESSION,
            facilitator: public_v6(),
            initiator_public: public_v6(),
            protocol: ProbeProtocol::Rnsp,
            initiator_local: Vec::new(),
            commit: true,
            host_payload: None,
            initiator_predicted: many.clone(),
            initiator_birthday: false,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        };
        let Ok(Signal::Request {
            initiator_predicted,
            ..
        }) = Signal::decode(MSG_UPGRADE_REQUEST, &request.encode())
        else {
            panic!("decodes");
        };
        assert_eq!(initiator_predicted, many[..MAX_PREDICTED_PORTS]);
        let ready = Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: Vec::new(),
            commit: false,
            // Port 0, a well-known port and a repeat are all dropped.
            responder_predicted: alloc::vec![0, 80, 41_000, 41_000, 41_001],
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        let Ok(Signal::Ready {
            responder_predicted,
            ..
        }) = Signal::decode(MSG_UPGRADE_READY, &ready.encode())
        else {
            panic!("decodes");
        };
        assert_eq!(responder_predicted, [41_000, 41_001]);
    }

    /// +ciris (review item 1): a knock carries neither the session nor the
    /// token, parses as no punch frame, and is told apart.
    #[test]
    fn a_knock_carries_no_session_and_no_token() {
        let token = [0xA7u8; 32];
        let pad = [0x5Cu8; KNOCK_LEN];
        let knock = knock_frame(&pad);
        // Nothing but the random pad: no session, no token, no magic.
        assert_eq!(knock, pad);
        assert!(is_knock(&knock));
        assert_eq!(punch_frame_kind(&knock), None);
        assert_eq!(parse_punch_frame(&knock, &SESSION, &token), None);
        // Told apart by length from every other frame on these sockets.
        let punch = punch_frame(PunchKind::Punch, &SESSION, &token, 1);
        assert!(!is_knock(&punch));
        assert!(!is_knock(&rnsp_request(&[1u8; 16])));
        assert!(!is_knock(&stun_binding_request(&[1u8; 12])));
        assert!(!is_knock(&[0u8; 19]), "the shortest Reticulum packet");
    }

    /// +ciris: `"b"` rides REQUEST and READY only when set, and round-trips.
    #[test]
    fn the_birthday_flag_round_trips_and_is_absent_when_unset() {
        let ready = |birthday| Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: Vec::new(),
            commit: false,
            responder_predicted: Vec::new(),
            responder_birthday: birthday,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        for birthday in [false, true] {
            let bytes = ready(birthday).encode();
            assert_eq!(
                bytes.windows(2).any(|w| w == [0xa1, b'b']),
                birthday,
                "the key is written only when set"
            );
            assert_eq!(
                Signal::decode(MSG_UPGRADE_READY, &bytes),
                Ok(ready(birthday))
            );
        }
        let request = Signal::Request {
            session: SESSION,
            facilitator: public_v6(),
            initiator_public: public_v6(),
            protocol: ProbeProtocol::Rnsp,
            initiator_local: Vec::new(),
            commit: true,
            host_payload: None,
            initiator_predicted: Vec::new(),
            initiator_birthday: true,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        };
        assert_eq!(
            Signal::decode(MSG_UPGRADE_REQUEST, &request.encode()),
            Ok(request)
        );
    }

    /// +ciris: a signal with no predicted ports is byte for byte what it was
    /// before `"q"` existed, so an older peer sees nothing new; one with
    /// them only adds a key that older decoders skip.
    #[test]
    fn no_predicted_ports_leave_the_signal_unchanged() {
        let ready = Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: Vec::new(),
            commit: true,
            responder_predicted: Vec::new(),
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        let mut old = Vec::new();
        msgpack::write_fixmap_header(&mut old, 3);
        write_session(&mut old, &SESSION);
        msgpack::write_fixstr(&mut old, "a");
        write_endpoint(&mut old, &public_v6());
        write_extras(&mut old, true, None);
        assert_eq!(ready.encode(), old);
        let with = Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: Vec::new(),
            commit: true,
            responder_predicted: alloc::vec![41_000],
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        let bytes = with.encode();
        assert_eq!(bytes[0], 0x80 | 4, "one more map entry");
        assert!(bytes.windows(2).any(|w| w == [0xa1, b'q']));
    }

    /// +ciris (review 6 finding 8): `"v"` (the responder holds the
    /// nomination secret) round-trips on READY, and a READY from a build
    /// without it ("n" only) decodes as not holding it.
    #[test]
    fn ready_says_whether_the_responder_holds_the_secret() {
        let ready = |holds| Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: Vec::new(),
            commit: true,
            responder_predicted: Vec::new(),
            responder_birthday: false,
            responder_nominated: true,
            responder_holds_secret: holds,
            responder_reachable: None,
            responder_reverses: false,
        };
        for holds in [true, false] {
            let bytes = ready(holds).encode();
            assert_eq!(bytes.windows(2).any(|w| w == [0xa1, b'v']), holds);
            assert_eq!(
                Signal::decode(MSG_UPGRADE_READY, &bytes).unwrap(),
                ready(holds)
            );
        }
    }

    /// +ciris: host candidates ride `"l"` on REQUEST and READY, round-trip,
    /// and are capped at [`MAX_LOCAL_CANDIDATES`] on both ends.
    #[test]
    fn host_candidates_round_trip_and_are_capped() {
        let lan = |n: u8| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, n)), 40_000);
        let request = Signal::Request {
            session: SESSION,
            facilitator: public_v4(),
            initiator_public: public_v4(),
            protocol: ProbeProtocol::Rnsp,
            initiator_local: alloc::vec![lan(10)],
            commit: false,
            initiator_predicted: alloc::vec::Vec::new(),
            host_payload: None,
            initiator_birthday: false,
            initiator_nominates: false,
            nomination_secret: None,
            initiator_reachable: None,
            initiator_reverses: false,
        };
        assert_eq!(
            Signal::decode(MSG_UPGRADE_REQUEST, &request.encode()),
            Ok(request)
        );
        let many: Vec<SocketAddr> = (1..=9).map(lan).collect();
        let ready = Signal::Ready {
            session: SESSION,
            responder_public: public_v6(),
            responder_local: many.clone(),
            commit: false,
            responder_predicted: alloc::vec::Vec::new(),
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        assert_eq!(
            Signal::decode(MSG_UPGRADE_READY, &ready.encode()),
            Ok(Signal::Ready {
                session: SESSION,
                responder_public: public_v6(),
                responder_local: many[..MAX_LOCAL_CANDIDATES].to_vec(),
                commit: false,
                responder_predicted: alloc::vec::Vec::new(),
                responder_birthday: false,
                responder_nominated: false,
                responder_holds_secret: false,
                responder_reachable: None,
                responder_reverses: false,
            })
        );
    }

    #[test]
    fn decode_refuses_what_it_cannot_use() {
        let accept = Signal::Accept { session: SESSION }.encode();
        // A READY needs an address; an ACCEPT body lacks one.
        assert_eq!(
            Signal::decode(MSG_UPGRADE_READY, &accept),
            Err(WireError::Malformed)
        );
        assert_eq!(
            Signal::decode(0x1234, &accept),
            Err(WireError::UnknownMsgtype)
        );
        assert_eq!(
            Signal::decode(MSG_UPGRADE_ACCEPT, &accept[..10]),
            Err(WireError::Malformed)
        );
        // A 15-byte session is not a session.
        let mut short = Vec::new();
        msgpack::write_fixmap_header(&mut short, 1);
        msgpack::write_fixstr(&mut short, "s");
        msgpack::write_bin(&mut short, &[0u8; 15]);
        assert_eq!(
            Signal::decode(MSG_UPGRADE_ACCEPT, &short),
            Err(WireError::Malformed)
        );
    }

    #[test]
    fn msgtype_range_is_exactly_the_six_signals() {
        assert!(!is_signal_msgtype(0xFDFF));
        for t in 0xFE00..=0xFE05 {
            assert!(is_signal_msgtype(t));
        }
        assert!(!is_signal_msgtype(0xFE06));
        // The Buffer system's stream message stays outside the range.
        assert!(!is_signal_msgtype(0xFF00));
    }

    #[test]
    fn rnsp_round_trip_both_families() {
        let nonce = [7u8; 16];
        let request = rnsp_request(&nonce);
        assert_eq!(parse_rnsp_request(&request), Some(nonce));
        for observed in [public_v4(), public_v6()] {
            let response = rnsp_response(&nonce, &observed);
            assert_eq!(response.len(), if observed.is_ipv4() { 28 } else { 40 });
            assert_eq!(parse_rnsp_response(&response, &nonce), Some(observed));
            assert_eq!(parse_rnsp_response(&response, &[8u8; 16]), None);
        }
        assert_eq!(parse_rnsp_request(&request[..20]), None);
    }

    /// +ciris (gap 5): a change request round-trips, an old facilitator's
    /// parser refuses it, and the three answers it can draw together are
    /// never larger than it (RFC 5780 section 9: no amplification).
    #[test]
    fn a_change_request_round_trips_and_never_amplifies() {
        let nonce = [9u8; 16];
        let request = rnsp_change_request(&nonce, RNSP_CHANGE_ALL);
        assert_eq!(
            parse_rnsp_request(&request),
            None,
            "old facilitators ignore it"
        );
        assert_eq!(
            parse_rnsp_change_request(&request),
            Some((nonce, RNSP_CHANGE_ALL))
        );
        assert_eq!(parse_rnsp_change_request(&rnsp_request(&nonce)), None);
        let mut bad = request;
        bad[RNSP_REQUEST_LEN] = 0x04;
        assert_eq!(parse_rnsp_change_request(&bad), None, "unknown change bit");
        let mut bad = request;
        bad[RNSP_REQUEST_LEN] = 0;
        assert_eq!(parse_rnsp_change_request(&bad), None, "no change asked");
        let mut bad = request;
        bad[RNSP_CHANGE_REQUEST_LEN - 1] = 1;
        assert_eq!(parse_rnsp_change_request(&bad), None, "padding not zero");
        assert_eq!(
            parse_rnsp_change_request(&request[..RNSP_CHANGE_REQUEST_LEN - 1]),
            None
        );
        for observed in [
            "192.0.2.7:40000".parse::<SocketAddr>().unwrap(),
            "[2001:db8::7]:40000".parse().unwrap(),
        ] {
            let confirm =
                rnsp_change_response(&nonce, &observed, RNSP_CHANGE_CONFIRM | RNSP_CHANGE_ALL);
            let port = rnsp_change_response(&nonce, &observed, RNSP_CHANGE_PORT);
            let ip = rnsp_change_response(&nonce, &observed, RNSP_CHANGE_IP);
            assert!(confirm.len() + port.len() + ip.len() <= request.len());
            assert!(confirm.len() <= RNSP_CHANGE_RESPONSE_MAX);
            assert_eq!(
                parse_rnsp_change_response(&confirm, &nonce),
                Some((observed, RNSP_CHANGE_CONFIRM | RNSP_CHANGE_ALL))
            );
            assert_eq!(
                parse_rnsp_change_response(&port, &nonce),
                Some((observed, RNSP_CHANGE_PORT))
            );
            assert_eq!(parse_rnsp_change_response(&port, &[8u8; 16]), None);
            // A plain answer is not a change answer, and a change answer
            // still reads as a plain one to an old prober.
            assert_eq!(
                parse_rnsp_change_response(&rnsp_response(&nonce, &observed), &nonce),
                None
            );
            assert_eq!(parse_rnsp_response(&ip, &nonce), Some(observed));
        }
    }

    #[test]
    fn stun_round_trip_both_families() {
        let txn = [0x5a; 12];
        let request = stun_binding_request(&txn);
        assert_eq!(parse_stun_binding_request(&request), Some(txn));
        for observed in [public_v4(), public_v6()] {
            let response = stun_binding_response(&txn, &observed);
            assert_eq!(parse_stun_binding_response(&response, &txn), Some(observed));
            assert_eq!(parse_stun_binding_response(&response, &[0; 12]), None);
        }
    }

    #[test]
    fn stun_reads_an_rfc5389_vector() {
        // RFC 5769 §2.2: IPv4 Binding Success, XOR-MAPPED-ADDRESS
        // 192.0.2.1:32853, preceded by a SOFTWARE attribute and followed by
        // MESSAGE-INTEGRITY and FINGERPRINT.
        let response = hex(concat!(
            "0101003c2112a442b7e7a701bc34d686fa87dfae",
            "8022000b7465737420766563746f7220",
            "002000080001a147e112a643",
            "000800142b91f599fd9e90c38c7489f92af9ba53f06be7d7",
            "80280004c07d4c96",
        ));
        let txn: [u8; 12] = hex("b7e7a701bc34d686fa87dfae").try_into().unwrap();
        assert_eq!(
            parse_stun_binding_response(&response, &txn),
            Some("192.0.2.1:32853".parse().unwrap())
        );
    }

    #[test]
    fn punch_frames_carry_their_session() {
        let token = [0x22; 32];
        let frame = punch_frame(PunchKind::Ack, &SESSION, &token, 9);
        assert_eq!(
            parse_punch_frame(&frame, &SESSION, &token),
            Some((PunchKind::Ack, 9))
        );
        assert_eq!(parse_punch_frame(&frame, &SESSION, &[0x23; 32]), None);
        assert_eq!(parse_punch_frame(&frame, &[0x12; 16], &token), None);
        assert_eq!(punch_frame_kind(&frame), Some(PunchKind::Ack));
        assert_eq!(punch_frame_kind(&frame[..55]), None);
        let keepalive = punch_frame(PunchKind::Punch, &SESSION, &token, KEEPALIVE_SEQ);
        assert_eq!(&keepalive[..4], b"RNSH");
    }

    #[test]
    fn an_mtu_probe_is_its_size_and_is_acked_by_size() {
        let token = [7u8; 32];
        let frame = mtu_probe_frame(&SESSION, &token, 1280);
        assert_eq!(frame.len(), 1280);
        assert!(is_mtu_probe(&frame));
        assert_eq!(
            punch_frame_kind(&frame),
            None,
            "never a punch to an old peer"
        );
        let seq = parse_mtu_probe(&frame, &SESSION, &token).expect("ours");
        assert_eq!(mtu_probe_acked_size(seq), Some(1280));
        assert_eq!(
            parse_mtu_probe(&frame, &SESSION, &[8u8; 32]),
            None,
            "wrong token"
        );
        assert_eq!(
            parse_mtu_probe(&frame[..1000], &SESSION, &token),
            None,
            "truncated"
        );
        assert_eq!(
            mtu_probe_acked_size(5),
            None,
            "a keepalive ack is not a probe ack"
        );
    }

    /// +ciris (leviculum#107): a COMPLETE with the probed path MTU is the
    /// plain COMPLETE plus one `"m"` entry; one without it is byte for byte
    /// what it always was (pinned above).
    #[test]
    fn complete_carries_the_path_mtu_as_one_extra_key() {
        let signal = Signal::Complete {
            session: SESSION,
            mtu: Some(1280),
            takes_path_mtu: false,
        };
        let golden = hex("82a173c41011111111111111111111111111111111a16dcd0500");
        assert_eq!(signal.encode(), golden);
        assert_eq!(Signal::decode(MSG_UPGRADE_COMPLETE, &golden), Ok(signal));
    }

    /// +ciris (leviculum#107): a `"m"` that is not a `u32` reads as absent
    /// rather than refusing the COMPLETE, and the key means nothing to any
    /// other signal.
    #[test]
    fn a_path_mtu_this_side_cannot_use_is_absent() {
        for value in [
            |b: &mut Vec<u8>| msgpack::write_nil(b),
            |b: &mut Vec<u8>| msgpack::write_uint(b, u64::from(u32::MAX) + 1),
            |b: &mut Vec<u8>| msgpack::write_fixstr(b, "1280"),
        ] {
            let mut body = Vec::new();
            msgpack::write_fixmap_header(&mut body, 2);
            msgpack::write_fixstr(&mut body, "m");
            value(&mut body);
            write_session(&mut body, &SESSION);
            assert_eq!(
                Signal::decode(MSG_UPGRADE_COMPLETE, &body),
                Ok(Signal::Complete {
                    session: SESSION,
                    mtu: None,
                    takes_path_mtu: false,
                })
            );
            assert_eq!(
                Signal::decode(MSG_UPGRADE_ACCEPT, &body),
                Ok(Signal::Accept { session: SESSION })
            );
        }
    }

    /// +ciris (leviculum#133): a COMPLETE that takes a later path MTU is the
    /// one with the probed MTU plus one key, which an older leviculum skips,
    /// and the later MTU is a signal of its own that names no less than both.
    #[test]
    fn a_later_path_mtu_is_offered_in_the_complete_and_told_on_its_own() {
        let offer = Signal::Complete {
            session: SESSION,
            mtu: Some(500),
            takes_path_mtu: true,
        };
        let golden = hex("83a173c41011111111111111111111111111111111a16dcd01f4a175c3");
        assert_eq!(offer.encode(), golden);
        assert_eq!(Signal::decode(MSG_UPGRADE_COMPLETE, &golden), Ok(offer));

        let later = Signal::PathMtu {
            session: SESSION,
            mtu: 1400,
        };
        let golden = hex("82a173c41011111111111111111111111111111111a16dcd0578");
        assert_eq!(later.encode(), golden);
        assert_eq!(later.msgtype(), 0xFE05);
        assert_eq!(Signal::decode(MSG_UPGRADE_PATH_MTU, &golden), Ok(later));
        let without = hex("81a173c41011111111111111111111111111111111");
        assert_eq!(
            Signal::decode(MSG_UPGRADE_PATH_MTU, &without),
            Err(WireError::Malformed)
        );
    }

    /// +ciris (pair agreement): "n" travels in REQUEST and READY when set,
    /// and a body without it (rns-rs, an older leviculum) reads as off.
    #[test]
    fn nomination_round_trips_and_defaults_off() {
        let mut request = Signal::request(SESSION, facilitator(), public_v4(), ProbeProtocol::Rnsp);
        let plain = request.encode();
        if let Signal::Request {
            initiator_nominates,
            commit,
            ..
        } = &mut request
        {
            *initiator_nominates = true;
            *commit = true;
        }
        let with = request.encode();
        assert!(with.len() > plain.len());
        assert_eq!(Signal::decode(MSG_UPGRADE_REQUEST, &with), Ok(request));
        assert!(matches!(
            Signal::decode(MSG_UPGRADE_REQUEST, &plain),
            Ok(Signal::Request {
                initiator_nominates: false,
                nomination_secret: None,
                ..
            })
        ));
        let mut ready = Signal::ready(SESSION, public_v6());
        if let Signal::Ready {
            responder_nominated,
            ..
        } = &mut ready
        {
            *responder_nominated = true;
        }
        assert_eq!(
            Signal::decode(MSG_UPGRADE_READY, &ready.encode()),
            Ok(ready)
        );
    }

    /// +ciris (pair agreement): the nomination secret travels in REQUEST
    /// ("k"), and a nomination proves it: the right secret passes, a wrong
    /// one, a tampered frame and a plain flagged punch do not; every parser
    /// still reads it as a punch of this session.
    #[test]
    fn a_nomination_proves_the_secret_only_the_link_carried() {
        let secret = NominationSecret([0x2Fu8; NOMINATION_SECRET_LEN]);
        let mut request = Signal::request(SESSION, facilitator(), public_v4(), ProbeProtocol::Rnsp);
        if let Signal::Request {
            initiator_nominates,
            nomination_secret,
            commit,
            ..
        } = &mut request
        {
            *initiator_nominates = true;
            *commit = true;
            *nomination_secret = Some(secret);
        }
        assert_eq!(
            Signal::decode(MSG_UPGRADE_REQUEST, &request.encode()),
            Ok(request)
        );
        let token = [7u8; 32];
        let seq = punch_seq(3, 1, true);
        let frame = nomination_frame(&SESSION, &token, seq, &secret);
        assert!(nomination_proven(&frame, &secret));
        assert!(!nomination_proven(
            &frame,
            &NominationSecret([0x30u8; NOMINATION_SECRET_LEN])
        ));
        assert_eq!(
            alloc::format!("{secret:?}"),
            "NominationSecret(..)",
            "never printed"
        );
        let mut tampered = frame;
        tampered[55] ^= 1;
        assert!(!nomination_proven(&tampered, &secret), "the seq is covered");
        let plain = punch_frame(PunchKind::Punch, &SESSION, &token, seq);
        assert!(!nomination_proven(&plain, &secret));
        assert_eq!(
            parse_punch_frame(&frame, &SESSION, &token),
            Some((PunchKind::Punch, seq))
        );
        assert!(!is_knock(&frame) && !is_mtu_probe(&frame));
    }

    /// +ciris (pair agreement): a punch's sequence number carries its
    /// target's index and the nomination bit, and is never a keepalive's
    /// or an MTU probe's.
    #[test]
    fn a_punch_sequence_names_its_target_and_its_nomination() {
        for counter in [0u32, 1, 7, u32::MAX / 2, u32::MAX] {
            for target in [0usize, 1, 5, PUNCH_TARGETS_MAX - 1] {
                for nominate in [false, true] {
                    let seq = punch_seq(counter, target, nominate);
                    assert_eq!(punch_seq_target(seq), target);
                    assert_eq!(punch_seq_nominates(seq), nominate);
                    assert_ne!(seq, KEEPALIVE_SEQ);
                    assert_eq!(mtu_probe_acked_size(seq), None);
                }
            }
        }
        assert!(!punch_seq_nominates(KEEPALIVE_SEQ));
        assert!(!punch_seq_nominates(mtu_probe_seq(1280)));
    }

    /// +ciris (gap 1): `"e"` and `"w"` ride REQUEST and READY only when
    /// set, round-trip, and a peer that never sends them decodes as before.
    #[test]
    fn reachable_and_reversal_round_trip_and_default_off() {
        let m: SocketAddr = "198.51.100.1:41000".parse().unwrap();
        let mut request = Signal::request(
            [1; 16],
            "203.0.113.7:4343".parse().unwrap(),
            "198.51.100.1:5000".parse().unwrap(),
            ProbeProtocol::Rnsp,
        );
        let plain = request.encode();
        if let Signal::Request {
            initiator_reachable,
            initiator_reverses,
            ..
        } = &mut request
        {
            *initiator_reachable = Some(m);
            *initiator_reverses = true;
        }
        let with = request.encode();
        assert!(with.len() > plain.len());
        assert_eq!(
            Signal::decode(MSG_UPGRADE_REQUEST, &with),
            Ok(request.clone())
        );
        let Ok(Signal::Request {
            initiator_reachable: None,
            initiator_reverses: false,
            ..
        }) = Signal::decode(MSG_UPGRADE_REQUEST, &plain)
        else {
            panic!("an old REQUEST decodes with neither");
        };

        let mut ready = Signal::ready([1; 16], "192.0.2.9:6000".parse().unwrap());
        let plain = ready.encode();
        if let Signal::Ready {
            responder_reachable,
            responder_reverses,
            ..
        } = &mut ready
        {
            *responder_reachable = Some(m);
            *responder_reverses = true;
        }
        assert_eq!(
            Signal::decode(MSG_UPGRADE_READY, &ready.encode()),
            Ok(ready)
        );
        assert!(matches!(
            Signal::decode(MSG_UPGRADE_READY, &plain),
            Ok(Signal::Ready {
                responder_reachable: None,
                responder_reverses: false,
                ..
            })
        ));
    }

    /// +ciris (gap 1): a reachable address that cannot be punched (port 0,
    /// unspecified) is dropped, not trusted.
    #[test]
    fn an_unpunchable_reachable_address_is_dropped() {
        for bad in ["0.0.0.0:41000", "198.51.100.1:0"] {
            let mut ready = Signal::ready([1; 16], "192.0.2.9:6000".parse().unwrap());
            if let Signal::Ready {
                responder_reachable,
                ..
            } = &mut ready
            {
                *responder_reachable = Some(bad.parse().unwrap());
            }
            assert!(matches!(
                Signal::decode(MSG_UPGRADE_READY, &ready.encode()),
                Ok(Signal::Ready {
                    responder_reachable: None,
                    ..
                })
            ));
        }
    }
}
