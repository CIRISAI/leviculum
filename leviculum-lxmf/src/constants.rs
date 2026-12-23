/// Per-transfer limit for message propagation, in kilobytes: Python
/// `PROPAGATION_LIMIT` (`reference/LXMF/LXMF/LXMRouter.py:55`).
///
/// A host propagation node's announce field 3 when nothing names one
/// (`PropagationNodeConfig::default`: lnpnd's unset key, the interop
/// helper's bare `pn_enable`, order 1664), with [`SYNC_LIMIT_KB`] as field
/// 4. It also binds the incoming sync-resource refusal in
/// `propagation_resource_advertised` (`reference/LXMF/LXMF/LXMRouter.py:2206`).
/// The client-side `/get` request limit is the delivery limit instead, see
/// [`DELIVERY_LIMIT_KB`].
pub const PROPAGATION_LIMIT_KB: u64 = 256;

/// Per-transfer limit for one LXMF delivery, in kilobytes: Python
/// `DELIVERY_LIMIT` (`reference/LXMF/LXMF/LXMRouter.py:60`).
pub const DELIVERY_LIMIT_KB: u64 = 1000;

/// The delivery limit in bytes, converted exactly as the reference applies
/// it: a receiver refuses an advertised delivery Resource strictly above
/// `delivery_per_transfer_limit*1000` uncompressed bytes
/// (`reference/LXMF/LXMF/LXMRouter.py:1979`). Exactly at the limit is
/// accepted; the comparison is `size > limit`.
pub const DELIVERY_LIMIT_BYTES: u64 = DELIVERY_LIMIT_KB * 1000;

/// Seconds without payload after which a propagation node tears down an
/// inbound link to its propagation destination: Python
/// `P_LINK_MAX_INACTIVITY` (`reference/LXMF/LXMF/LXMRouter.py:36`),
/// applied in `clean_links` (`reference/LXMF/LXMF/LXMRouter.py:968-974`)
/// against `Link.no_data_for()`, which keepalives do not reset. The
/// teardown is strictly above the bound.
pub const PROPAGATION_LINK_MAX_INACTIVITY_SECS: u64 = 3 * 60;

pub const DESTINATION_LENGTH: usize = 16;
pub const SIGNATURE_LENGTH: usize = 64;
pub const TICKET_LENGTH: usize = 16;
pub const STAMP_SIZE: usize = 32;
/// Bytes the msgpack payload spends on the message timestamp:
/// `TIMESTAMP_SIZE` (`reference/LXMF/LXMF/LXMessage.py:61`).
pub const TIMESTAMP_SIZE: usize = 8;
/// Bytes the msgpack payload spends on its own framing:
/// `STRUCT_OVERHEAD` (`reference/LXMF/LXMF/LXMessage.py:62`).
pub const STRUCT_OVERHEAD: usize = 8;
pub const LXMF_OVERHEAD: usize = 112;
pub const ENCRYPTED_PACKET_MAX_CONTENT: usize = 295;
pub const LINK_PACKET_MAX_CONTENT: usize = 319;
pub const PLAIN_PACKET_MAX_CONTENT: usize = 368;
pub const PAPER_MDU: usize = 2210;
pub const COST_TICKET: u16 = 256;
pub const TICKET_EXPIRY: u64 = 1_814_400;
pub const TICKET_GRACE: u64 = 432_000;
pub const TICKET_RENEW: u64 = 1_209_600;
pub const TICKET_INTERVAL: u64 = 86_400;
pub const STAMP_COST_EXPIRY: u64 = 45 * 24 * 60 * 60;
pub const WORKBLOCK_EXPAND_ROUNDS: usize = 3000;
/// Workblock expansion rounds for the outer propagation-node stamp.
pub const WORKBLOCK_EXPAND_ROUNDS_PN: usize = 1000;
/// Workblock expansion rounds for a node-to-node peering key
/// (`WORKBLOCK_EXPAND_ROUNDS_PEERING`, `reference/LXMF/LXMF/LXStamper.py:14`).
pub const WORKBLOCK_EXPAND_ROUNDS_PEERING: usize = 25;

pub const FIELD_EMBEDDED_LXMS: i64 = 0x01;
pub const FIELD_TELEMETRY: i64 = 0x02;
pub const FIELD_TELEMETRY_STREAM: i64 = 0x03;
pub const FIELD_ICON_APPEARANCE: i64 = 0x04;
pub const FIELD_FILE_ATTACHMENTS: i64 = 0x05;
pub const FIELD_IMAGE: i64 = 0x06;
pub const FIELD_AUDIO: i64 = 0x07;
pub const AUDIO_MODE_CUSTOM: u8 = 0xFF;
pub const FIELD_THREAD: i64 = 0x08;
pub const FIELD_COMMANDS: i64 = 0x09;
pub const FIELD_RESULTS: i64 = 0x0A;
pub const FIELD_COMMANDS_EXECUTED: i64 = FIELD_RESULTS;
pub const FIELD_GROUP: i64 = 0x0B;
pub const FIELD_TICKET: i64 = 0x0C;
pub const FIELD_EVENT: i64 = 0x0D;
pub const FIELD_RNR_REFS: i64 = 0x0E;
pub const FIELD_RENDERER: i64 = 0x0F;
pub const FIELD_CUSTOM_TYPE: i64 = 0xFB;
pub const FIELD_CUSTOM_DATA: i64 = 0xFC;
pub const FIELD_CUSTOM_META: i64 = 0xFD;
pub const FIELD_NON_SPECIFIC: i64 = 0xFE;
pub const FIELD_DEBUG: i64 = 0xFF;
pub const FIELD_REPLY_TO: i64 = 0x30;
pub const FIELD_REPLY_QUOTE: i64 = 0x31;
pub const FIELD_REACTION: i64 = 0x40;
pub const FIELD_COMMENT: i64 = 0x41;
pub const FIELD_CONTINUATION: i64 = 0x42;

/// `FIELD_REACTION` dict keys (`reference/LXMF/LXMF/LXMF.py:109-110`).
pub const REACTION_TO: i64 = 0x00;
pub const REACTION_CONTENT: i64 = 0x01;

/// Per-sync limit for message propagation, in kilobytes: Python
/// `SYNC_LIMIT`, forty transfers (`reference/LXMF/LXMF/LXMRouter.py:59`).
/// A host propagation node's announce field 4 when nothing names one.
pub const SYNC_LIMIT_KB: u64 = PROPAGATION_LIMIT_KB * 40;

/// Smallest message a propagation node stores, serves or syncs: the
/// reference drops a shorter one before storing it
/// (`reference/LXMF/LXMF/LXMRouter.py:2493`), serves stored messages
/// without their stamp (`:1549`) and syncs them whole
/// (`reference/LXMF/LXMF/LXMPeer.py:462`); a stored message carries a
/// stamp (`LXMRouter.py:2512`, `LXStamper.py:86`).
pub const MIN_PROPAGATED_MESSAGE_SIZE: usize = LXMF_OVERHEAD;
/// Bound decoder reservations by the input length (LV-1647). The
/// board's per-decode budget, in bytes.
///
/// A list of messages may hold the larger of two counts: the entries
/// this budget allows (`DECODE_BUDGET / size_of::<Vec<u8>>()`), and one
/// message of [`MIN_PROPAGATED_MESSAGE_SIZE`] per that many bytes left
/// in the input. So an input of at most this size reserves at most this
/// much, and above it the first count still decides until the input is
/// large enough for the second to pass it.
///
/// The fields map of a message and the file list of an attachments
/// field hold at most `DECODE_BUDGET / size_of` of their element: a
/// larger count is refused with the decoder's format error. This is a
/// deviation from the reference, which reads any count; it keeps the
/// element lists of the fields map and of the file list within this
/// budget. The largest single allocation of a whole message decode
/// stays within twice its input plus this budget, because the decoder
/// still copies the payload. Known
/// limit: the refusal event is compiled out where `leviculum-lxmf` is
/// built without its `tracing` feature (the nRF boards and the M9). The
/// wire format is unchanged, and the cap leaves room for every field id
/// the reference defines
/// (`reference/LXMF/LXMF/LXMF.py:8-27` and `:44-51`, `FIELD_EMBEDDED_LXMS`
/// 0x01 to `FIELD_RENDERER` 0x0F, `FIELD_REPLY_TO` 0x30 to
/// `FIELD_CONTINUATION` 0x42, `FIELD_CUSTOM_TYPE` 0xFB to `FIELD_DEBUG`
/// 0xFF) many times over: 256 fields and 170 files on a 64-bit host.
pub const DECODE_BUDGET: usize = 8192;
/// Bytes a transient id takes on the wire: a 32-byte full hash
/// (`reference/LXMF/LXMF/LXMRouter.py:2494`) behind a two-byte `bin 8`
/// header.
pub const MIN_TRANSIENT_ID_WIRE_SIZE: usize = 2 + 32;
/// Bytes a propagation-node metadata entry takes on the wire at least: a
/// one-byte integer key and a one-byte value
/// (`reference/LXMF/LXMF/LXMRouter.py:319-336`).
pub const MIN_METADATA_ENTRY_WIRE_SIZE: usize = 2;

/// The single-packet size limits are written here as literals; Python
/// computes them. This module proves the two agree.
///
/// Python derives every one of them from `RNS.Reticulum.MTU`
/// (`reference/Reticulum/RNS/Reticulum.py:93`), so if upstream moves the MTU
/// its thresholds move with it and ours do not. Both stacks would keep
/// delivering, each choosing a different carrier for the same message: a
/// semantic divergence with no symptom on the air. The day an MTU constant
/// moves — ours, or an upstream change we track — this is what fails instead
/// of the literal drifting quietly.
///
/// The derivations are Python's, term for term, against our own
/// `leviculum-core` constants:
///
/// * `LXMF_OVERHEAD` (`reference/LXMF/LXMF/LXMessage.py:63`)
/// * `ENCRYPTED_PACKET_MDU` (`reference/LXMF/LXMF/LXMessage.py:68`), from
///   `ENCRYPTED_MDU` (`reference/Reticulum/RNS/Packet.py:106`)
/// * `ENCRYPTED_PACKET_MAX_CONTENT`
///   (`reference/LXMF/LXMF/LXMessage.py:79`) — note the `+ DESTINATION_LENGTH`
///   term: an opportunistic packet infers the destination hash from its own
///   header instead of carrying it.
/// * `LINK_PACKET_MAX_CONTENT` (`reference/LXMF/LXMF/LXMessage.py:90`), from
///   `MDU` (`reference/Reticulum/RNS/Link.py:73`)
/// * `PLAIN_PACKET_MAX_CONTENT` (`reference/LXMF/LXMF/LXMessage.py:95`), from
///   `PLAIN_MDU` (`reference/Reticulum/RNS/Packet.py:110`)
#[cfg(test)]
mod derivation {
    use super::{
        DESTINATION_LENGTH, ENCRYPTED_PACKET_MAX_CONTENT, LINK_PACKET_MAX_CONTENT, LXMF_OVERHEAD,
        PLAIN_PACKET_MAX_CONTENT, SIGNATURE_LENGTH, STRUCT_OVERHEAD, TICKET_LENGTH, TIMESTAMP_SIZE,
    };
    use leviculum_core::constants::{
        AES_BLOCK_SIZE, ED25519_SIGNATURE_SIZE, MDU, MTU, TOKEN_OVERHEAD, TRUNCATED_HASHBYTES,
        X25519_KEY_SIZE,
    };
    use leviculum_core::resource::STANDARD_LINK_MDU;

    /// `RNS.Packet.ENCRYPTED_MDU` (`reference/Reticulum/RNS/Packet.py:106`).
    ///
    /// Python spells the third term `RNS.Identity.KEYSIZE//16` — 512 bits of
    /// identity key over 16, i.e. 32 — which is the length of the X25519
    /// ephemeral public key the encrypted payload carries ahead of the token.
    /// That is what our [`X25519_KEY_SIZE`] names directly.
    fn encrypted_mdu() -> usize {
        ((MDU - TOKEN_OVERHEAD - X25519_KEY_SIZE) / AES_BLOCK_SIZE) * AES_BLOCK_SIZE - 1
    }

    /// The three lengths `LXMF_OVERHEAD` is built from are the transport's,
    /// not LXMF's own: a drift in either crate's idea of a truncated hash or
    /// an Ed25519 signature would otherwise pass the overhead check below by
    /// moving both sides of it at once.
    #[test]
    fn lxmf_field_lengths_are_the_transports() {
        assert_eq!(DESTINATION_LENGTH, TRUNCATED_HASHBYTES);
        assert_eq!(TICKET_LENGTH, TRUNCATED_HASHBYTES);
        assert_eq!(SIGNATURE_LENGTH, ED25519_SIGNATURE_SIZE);
    }

    #[test]
    fn lxmf_overhead_is_the_sum_of_its_parts() {
        assert_eq!(
            LXMF_OVERHEAD,
            2 * DESTINATION_LENGTH + SIGNATURE_LENGTH + TIMESTAMP_SIZE + STRUCT_OVERHEAD
        );
    }

    /// The threshold the opportunistic-to-direct fallback turns on. Bending
    /// the MTU here and leaving the literal alone is exactly the drift that
    /// would otherwise send a message over a link while a Python peer sent
    /// the same message in one packet.
    #[test]
    fn encrypted_packet_max_content_is_derived_from_the_mtu() {
        let encrypted_packet_mdu = encrypted_mdu() + TIMESTAMP_SIZE;
        assert_eq!(
            ENCRYPTED_PACKET_MAX_CONTENT,
            encrypted_packet_mdu - LXMF_OVERHEAD + DESTINATION_LENGTH,
            "the opportunistic single-packet limit no longer matches an MTU of {MTU}"
        );
    }

    /// `STANDARD_LINK_MDU` is our `RNS.Link.MDU`: a class constant derived
    /// from the default MTU, which link MTU discovery does not move.
    #[test]
    fn link_packet_max_content_is_derived_from_the_link_mdu() {
        assert_eq!(
            LINK_PACKET_MAX_CONTENT,
            STANDARD_LINK_MDU - LXMF_OVERHEAD,
            "the single-packet-over-a-link limit no longer matches an MTU of {MTU}"
        );
    }

    #[test]
    fn plain_packet_max_content_is_derived_from_the_mtu() {
        assert_eq!(
            PLAIN_PACKET_MAX_CONTENT,
            MDU - LXMF_OVERHEAD + DESTINATION_LENGTH
        );
    }
}
