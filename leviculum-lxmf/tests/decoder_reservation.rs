//! Bound decoder reservations by the input length (LV-1647).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use leviculum_lxmf::constants::{
    DECODE_BUDGET, FIELD_FILE_ATTACHMENTS, LXMF_OVERHEAD, MIN_PROPAGATED_MESSAGE_SIZE,
};
use leviculum_lxmf::{
    msgpack, DeliveryMethod, Field, FileAttachment, Message, MessageAttachments, MessageGetRequest,
    MessageGetResponse, MessageListResponse, OfferResponse, PeerOffer, PeerSyncEnvelope,
    PropagationNodeAnnounce, TransientId,
};

struct Counting;

// Per thread, so that tests running in parallel do not count each
// other's allocations.
thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call is handed to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ARMED.try_with(|armed| {
            if armed.get() {
                let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(layout.size())));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn largest_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.with(|largest| largest.set(0));
    ARMED.with(|armed| armed.set(true));
    let value = f();
    ARMED.with(|armed| armed.set(false));
    (value, LARGEST.with(Cell::get))
}

const TAIL: usize = 4096;

fn wire(fields: &[u8]) -> Vec<u8> {
    let mut o = vec![0u8; 96];
    msgpack::array(&mut o, 4);
    msgpack::f64(&mut o, 1_700_000_000.0);
    msgpack::bin(&mut o, b"Hi");
    msgpack::bin(&mut o, b"Hello");
    o.extend_from_slice(fields);
    o
}

#[test]
fn reservation_is_bounded_by_the_input_measured() {
    // The instrument sees an allocation.
    let (kept, seen) = largest_during(|| std::hint::black_box(Vec::<u8>::with_capacity(123_457)));
    assert!(seen >= 123_457, "the counter recorded {seen}");
    drop(kept);

    // A truthful count still decodes.
    let honest = wire(&[0x82, 0x01, 0xc0, 0x02, 0xc0]);
    let message = Message::unpack(&honest, None, None, DeliveryMethod::Direct).expect("honest");
    assert_eq!(message.fields.len(), 2);
    let files = vec![(FIELD_FILE_ATTACHMENTS, vec![0x91, 0x92, 0xa0, 0xc4, 0x00])];
    let read = MessageAttachments::from_fields(&files).expect("honest files");
    assert_eq!(read.files.len(), 1);

    // Bound decoder reservations by the input length (LV-1647).
    let mut forged = vec![0xdf, 0xff, 0xff, 0xff, 0xff];
    forged.extend_from_slice(&[0xc1; TAIL]);
    let forged = wire(&forged);
    let (refused, largest) =
        largest_during(|| Message::unpack(&forged, None, None, DeliveryMethod::Direct).is_err());
    assert!(refused);
    let bound = TAIL / 2 * std::mem::size_of::<Field>();
    assert!(largest <= bound, "fields: {largest} over {bound}");

    // Bound decoder reservations by the input length (LV-1647).
    let mut forged = vec![0xdd, 0xff, 0xff, 0xff, 0xff];
    forged.extend_from_slice(&[0xc1; TAIL]);
    let forged = vec![(FIELD_FILE_ATTACHMENTS, forged)];
    let (refused, largest) = largest_during(|| MessageAttachments::from_fields(&forged).is_err());
    assert!(refused);
    let bound = TAIL / 2 * std::mem::size_of::<FileAttachment>();
    assert!(largest <= bound, "files: {largest} over {bound}");
}

/// Bound decoder reservations by the input length (LV-1647):
/// `MAX_INCOMING_RESOURCE_BYTES` (`leviculum-nrf/heap-budget/src/lib.rs`).
const BUDGET: usize = 8192;

/// Bound decoder reservations by the input length (LV-1647).
fn largest_count(prefix: &[u8], marker: u8) -> Vec<u8> {
    let mut out = prefix.to_vec();
    let count = BUDGET - out.len() - 5;
    out.push(marker);
    out.extend_from_slice(&u32::try_from(count).unwrap().to_be_bytes());
    out.resize(BUDGET, 0xc1);
    out
}

fn assert_within_budget(name: &str, decode: impl FnOnce() -> bool) {
    let (refused, largest) = largest_during(decode);
    eprintln!("{name}: refused={refused} largest allocation {largest} bytes");
    assert!(largest <= BUDGET, "{name}: {largest} bytes over {BUDGET}");
}

fn assert_near_budget(name: &str, encoded: &[u8]) {
    eprintln!("{name}: legitimate input {} bytes", encoded.len());
    assert!(encoded.len() <= BUDGET && encoded.len() > BUDGET - 256);
}

fn decode_legitimate<T>(name: &str, decode: impl FnOnce() -> T) -> T {
    let (decoded, largest) = largest_during(decode);
    eprintln!("{name}: legitimate decode, largest allocation {largest} bytes");
    assert!(largest <= BUDGET, "{name}: {largest} bytes over {BUDGET}");
    decoded
}

fn ids(count: usize) -> Vec<TransientId> {
    (0..count).map(|i| [i as u8; 32]).collect()
}

fn messages(count: usize) -> Vec<Vec<u8>> {
    (0..count).map(|i| vec![i as u8; LXMF_OVERHEAD]).collect()
}

const PEERING_KEY: [u8; 34] = {
    let mut key = [0u8; 34];
    key[0] = 0xc4;
    key[1] = 0x20;
    key
};

#[test]
fn peer_offer_decode_stays_within_the_budget() {
    let offer = PeerOffer {
        peering_key: [7; 32],
        transient_ids: ids(239),
    };
    let encoded = offer.encode();
    assert_near_budget("peer offer", &encoded);
    let decoded = decode_legitimate("PeerOffer", || PeerOffer::decode(&encoded));
    assert_eq!(decoded.unwrap(), offer);

    let mut prefix = vec![0x92];
    prefix.extend_from_slice(&PEERING_KEY);
    let worst = largest_count(&prefix, 0xdd);
    assert_within_budget("peer offer", || PeerOffer::decode(&worst).is_err());
}

#[test]
fn offer_response_decode_stays_within_the_budget() {
    let response = OfferResponse::Wanted(ids(240));
    let encoded = response.encode();
    assert_near_budget("offer response", &encoded);
    let decoded = decode_legitimate("OfferResponse", || OfferResponse::decode(&encoded));
    assert_eq!(decoded.unwrap(), response);

    let worst = largest_count(&[], 0xdd);
    assert_within_budget("offer response", || OfferResponse::decode(&worst).is_err());
}

#[test]
fn peer_sync_envelope_decode_stays_within_the_budget() {
    let envelope = PeerSyncEnvelope {
        timestamp: 1_700_000_000.0,
        messages: messages(71),
    };
    let encoded = envelope.encode();
    assert_near_budget("peer sync envelope", &encoded);
    let decoded = decode_legitimate("PeerSyncEnvelope", || PeerSyncEnvelope::decode(&encoded));
    assert_eq!(decoded.unwrap(), envelope);

    let mut prefix = vec![0x92, 0xcb];
    prefix.extend_from_slice(&1_700_000_000f64.to_be_bytes());
    let worst = largest_count(&prefix, 0xdd);
    assert_within_budget("peer sync envelope", || {
        PeerSyncEnvelope::decode(&worst).is_err()
    });
}

#[test]
fn propagation_node_announce_decode_stays_within_the_budget() {
    let mut name = Vec::new();
    msgpack::bin(&mut name, &[b'n'; 8000]);
    let announce = PropagationNodeAnnounce {
        legacy_support: false,
        timebase: 1_700_000_000,
        enabled: true,
        transfer_limit_kb: 256,
        sync_limit_kb: 10240,
        stamp_cost: 16,
        stamp_cost_flexibility: 3,
        peering_cost: 18,
        metadata: vec![(1, name)],
    };
    let encoded = announce.encode().unwrap();
    assert_near_budget("propagation node announce", &encoded);
    let decoded = decode_legitimate("PropagationNodeAnnounce", || {
        PropagationNodeAnnounce::decode(&encoded)
    });
    assert_eq!(decoded.unwrap(), announce);

    let prefix = [0x97, 0xc2, 0x00, 0xc2, 0x00, 0x00, 0x93, 0x00, 0x00, 0x00];
    let worst = largest_count(&prefix, 0xdf);
    assert_within_budget("propagation node announce", || {
        PropagationNodeAnnounce::decode(&worst).is_err()
    });
}

#[test]
fn message_get_request_decode_stays_within_the_budget() {
    let request = MessageGetRequest {
        wants: Some(ids(120)),
        haves: Some(ids(120)),
        transfer_limit_kb: None,
    };
    let encoded = request.encode().unwrap();
    assert_near_budget("message get request", &encoded);
    let decoded = decode_legitimate("MessageGetRequest", || MessageGetRequest::decode(&encoded));
    assert_eq!(decoded.unwrap(), request);

    let worst = largest_count(&[0x92], 0xdd);
    assert_within_budget("message get request", || {
        MessageGetRequest::decode(&worst).is_err()
    });
}

#[test]
fn message_list_response_decode_stays_within_the_budget() {
    let response = MessageListResponse::TransientIds(ids(240));
    let encoded = response.encode().unwrap();
    assert_near_budget("message list response", &encoded);
    let decoded = decode_legitimate("MessageListResponse", || {
        MessageListResponse::decode(&encoded)
    });
    assert_eq!(decoded.unwrap(), response);

    let worst = largest_count(&[], 0xdd);
    assert_within_budget("message list response", || {
        MessageListResponse::decode(&worst).is_err()
    });
}

#[test]
fn message_get_response_decode_stays_within_the_budget() {
    let response = MessageGetResponse::Messages(messages(71));
    let encoded = response.encode().unwrap();
    assert_near_budget("message get response", &encoded);
    let decoded = decode_legitimate("MessageGetResponse", || {
        MessageGetResponse::decode(&encoded)
    });
    assert_eq!(decoded.unwrap(), response);

    let worst = largest_count(&[], 0xdd);
    assert_within_budget("message get response", || {
        MessageGetResponse::decode(&worst).is_err()
    });
}

#[test]
fn audit_metadata_entry_cap_is_what_bounds_the_announce() {
    let announce = |count: u16| {
        let mut out = vec![0x97, 0xc2, 0x00, 0xc2, 0x00, 0x00, 0x93, 0x00, 0x00, 0x00];
        out.push(0xde);
        out.extend_from_slice(&count.to_be_bytes());
        for _ in 0..count {
            out.extend_from_slice(&[0x01, 0x00]);
        }
        out
    };
    let at_cap = announce(250);
    let (decoded, largest) = largest_during(|| PropagationNodeAnnounce::decode(&at_cap));
    assert_eq!(decoded.unwrap().metadata.len(), 250);
    assert!(largest <= BUDGET, "at the cap: {largest} bytes");

    for count in [251u16, 4000] {
        let over = announce(count);
        assert!(over.len() <= BUDGET);
        let (decoded, largest) = largest_during(|| PropagationNodeAnnounce::decode(&over));
        assert!(largest <= BUDGET, "{count} entries: {largest} bytes");
        assert!(decoded.is_err(), "{count} entries must be refused");
    }
}

/// Bound decoder reservations by the input length (LV-1647): the count
/// limit of a list of messages in an input of at most `BUDGET` bytes.
fn counted(prefix: &[u8], count: u32) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.push(0xdd);
    out.extend_from_slice(&count.to_be_bytes());
    out.resize(BUDGET, 0xc1);
    out
}

#[test]
fn message_list_count_limit_stays_within_the_budget() {
    let limit = BUDGET / std::mem::size_of::<Vec<u8>>();
    let mut envelope = vec![0x92, 0xcb];
    envelope.extend_from_slice(&1_700_000_000f64.to_be_bytes());
    for count in [limit, limit + 1] {
        let count = u32::try_from(count).unwrap();
        let response = counted(&[], count);
        let (refused, largest) = largest_during(|| MessageGetResponse::decode(&response).is_err());
        eprintln!("message get response, count {count}: largest allocation {largest} bytes");
        assert!(refused);
        assert!(largest <= BUDGET, "{count}: {largest} bytes");

        let sync = counted(&envelope, count);
        let (refused, envelope_largest) =
            largest_during(|| PeerSyncEnvelope::decode(&sync).is_err());
        eprintln!("peer sync envelope, count {count}: largest allocation {envelope_largest} bytes");
        assert!(refused);
        assert!(
            envelope_largest <= BUDGET,
            "{count}: {envelope_largest} bytes"
        );

        // At the limit the reservation is made, one over it is refused
        // before any reservation.
        let reserved = usize::try_from(count).unwrap() * std::mem::size_of::<Vec<u8>>();
        let expected = if count as usize == limit { reserved } else { 0 };
        assert_eq!(largest, expected, "message get response, count {count}");
        assert_eq!(
            envelope_largest, expected,
            "peer sync envelope, count {count}"
        );
    }
}

/// Bound decoder reservations by the input length (LV-1647): a message
/// whose fields map is `entries`.
fn message_with_fields(entries: &[u8]) -> Vec<u8> {
    wire(entries)
}

#[test]
fn message_fields_decode_stays_within_the_budget() {
    let mut fields = vec![0x83];
    for key in 1u8..=3 {
        fields.extend_from_slice(&[key, 0xc4, 0x01, key]);
    }
    let honest = message_with_fields(&fields);
    let decoded = decode_legitimate("message fields", || {
        Message::unpack(&honest, None, None, DeliveryMethod::Direct)
    });
    assert_eq!(decoded.unwrap().fields.len(), 3);

    let worst = largest_count(&wire(&[]), 0xdf);
    assert_within_budget("message fields, counted", || {
        Message::unpack(&worst, None, None, DeliveryMethod::Direct).is_err()
    });

    let prefix = wire(&[]);
    let count = (BUDGET - prefix.len() - 5) / 2;
    let mut filled = prefix;
    filled.push(0xdf);
    filled.extend_from_slice(&u32::try_from(count).unwrap().to_be_bytes());
    for _ in 0..count {
        filled.extend_from_slice(&[0x01, 0xc0]);
    }
    assert!(filled.len() <= BUDGET);
    assert_within_budget("message fields, filled", || {
        Message::unpack(&filled, None, None, DeliveryMethod::Direct).is_err()
    });
}

fn files_value(count: usize, file: &[u8]) -> Vec<u8> {
    let mut value = vec![0xdd];
    value.extend_from_slice(&u32::try_from(count).unwrap().to_be_bytes());
    for _ in 0..count {
        value.extend_from_slice(file);
    }
    value
}

#[test]
fn file_attachments_decode_stays_within_the_budget() {
    let honest = vec![(
        FIELD_FILE_ATTACHMENTS,
        files_value(3, &[0x92, 0xa1, b'a', 0xc4, 0x01, 0x00]),
    )];
    let decoded = decode_legitimate("file attachments", || {
        MessageAttachments::from_fields(&honest)
    });
    assert_eq!(decoded.unwrap().files.len(), 3);

    let worst = vec![(FIELD_FILE_ATTACHMENTS, largest_count(&[], 0xdd))];
    assert_within_budget("file attachments, counted", || {
        MessageAttachments::from_fields(&worst).is_err()
    });

    let file = [0x92, 0xa0, 0xc4, 0x00];
    let filled = files_value((BUDGET - 5) / file.len(), &file);
    assert!(filled.len() <= BUDGET);
    let filled = vec![(FIELD_FILE_ATTACHMENTS, filled)];
    assert_within_budget("file attachments, filled", || {
        MessageAttachments::from_fields(&filled).is_err()
    });
}

/// Every field id the reference defines (`reference/LXMF/LXMF/LXMF.py`,
/// the `FIELD_*` constants), plus 0x10, which the reference does not
/// define.
const REFERENCE_FIELD_IDS: [u8; 26] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
    0x30, 0x31, 0x40, 0x41, 0x42, 0xfb, 0xfc, 0xfd, 0xfe, 0xff,
];

#[test]
fn reference_fields_and_realistic_attachments_still_decode() {
    let mut fields = vec![0xde];
    fields.extend_from_slice(
        &u16::try_from(REFERENCE_FIELD_IDS.len())
            .unwrap()
            .to_be_bytes(),
    );
    for id in REFERENCE_FIELD_IDS {
        msgpack::uint(&mut fields, u64::from(id));
        msgpack::bin(&mut fields, &[id; 16]);
    }
    let message = message_with_fields(&fields);
    let decoded = decode_legitimate("reference fields", || {
        Message::unpack(&message, None, None, DeliveryMethod::Direct)
    })
    .unwrap();
    assert_eq!(decoded.fields.len(), REFERENCE_FIELD_IDS.len());
    for ((key, value), id) in decoded.fields.iter().zip(REFERENCE_FIELD_IDS) {
        assert_eq!(*key, i64::from(id));
        assert!(!value.is_empty());
    }

    let attachments = MessageAttachments {
        files: (0..10)
            .map(|i| FileAttachment {
                name: format!("file-{i}.txt"),
                data: vec![i as u8; 200],
            })
            .collect(),
        ..MessageAttachments::default()
    };
    let fields = attachments.clone().into_fields();
    let decoded = decode_legitimate("ten files", || MessageAttachments::from_fields(&fields));
    assert_eq!(decoded.unwrap(), attachments);
}

#[test]
fn message_list_count_rule_grows_with_the_input() {
    let response = MessageGetResponse::Messages(messages(400));
    let encoded = response.encode().unwrap();
    assert!(encoded.len() > BUDGET);
    assert_eq!(MessageGetResponse::decode(&encoded).unwrap(), response);

    let envelope = PeerSyncEnvelope {
        timestamp: 1_700_000_000.0,
        messages: messages(400),
    };
    assert_eq!(
        PeerSyncEnvelope::decode(&envelope.encode()).unwrap(),
        envelope
    );

    let floor = DECODE_BUDGET / std::mem::size_of::<Vec<u8>>();
    let mut sync_prefix = vec![0x92, 0xcb];
    sync_prefix.extend_from_slice(&1_700_000_000f64.to_be_bytes());
    for (name, prefix) in [
        ("message get response", Vec::new()),
        ("peer sync envelope", sync_prefix),
    ] {
        let total = 45_000usize;
        let remaining = total - prefix.len() - 5;
        let over = remaining / MIN_PROPAGATED_MESSAGE_SIZE + 1;
        assert!(over > floor && over > 400);
        let mut input = prefix;
        input.push(0xdd);
        input.extend_from_slice(&u32::try_from(over).unwrap().to_be_bytes());
        input.resize(total, 0xc1);
        let (refused, largest) = largest_during(|| {
            if name == "message get response" {
                MessageGetResponse::decode(&input).is_err()
            } else {
                PeerSyncEnvelope::decode(&input).is_err()
            }
        });
        eprintln!("{name}, count {over} in {total} bytes: refused={refused} largest allocation {largest} bytes");
        assert!(refused, "{name}: count {over} must be refused");
        assert_eq!(largest, 0, "{name}");
    }
}

/// Bound decoder reservations by the input length (LV-1647): a Direct
/// message with `content` and no fields, its timestamp as float64 or
/// float32, with or without a 32-byte stamp.
fn direct_message(content: &[u8], float32: bool, stamped: bool) -> Vec<u8> {
    let mut input = vec![0u8; 96];
    msgpack::array(&mut input, if stamped { 5 } else { 4 });
    if float32 {
        input.push(0xca);
        input.extend_from_slice(&1_700_000_000f32.to_be_bytes());
    } else {
        msgpack::f64(&mut input, 1_700_000_000.0);
    }
    msgpack::bin(&mut input, b"Hi");
    msgpack::bin(&mut input, content);
    msgpack::map(&mut input, 0);
    if stamped {
        msgpack::bin(&mut input, &[7; 32]);
    }
    input
}

#[test]
fn whole_message_decode_stays_within_the_corrected_bound() {
    for (stamped, float32, name) in [
        (false, false, "unstamped"),
        (true, false, "stamped"),
        (true, true, "stamped, float32 timestamp"),
    ] {
        let overhead = direct_message(&[b'x'; 5000], float32, stamped).len() - 5000;
        for content_len in [5000, BUDGET - overhead] {
            let content = vec![b'x'; content_len];
            let input = direct_message(&content, float32, stamped);
            if content_len != 5000 {
                assert_eq!(input.len(), BUDGET);
            }
            let (decoded, largest) =
                largest_during(|| Message::unpack(&input, None, None, DeliveryMethod::Direct));
            let decoded = decoded.unwrap();
            assert_eq!(decoded.content, content);
            assert_eq!(decoded.stamp.is_some(), stamped);
            let bound = 2 * input.len() + DECODE_BUDGET;
            eprintln!(
                "{name}, content {content_len} bytes, input {} bytes: largest allocation {largest} bytes, bound {bound}",
                input.len()
            );
            assert!(largest <= bound, "{name}: {largest} bytes over {bound}");
        }
    }
}

fn fields_input(count: usize) -> Vec<u8> {
    let mut entries = vec![0xde];
    entries.extend_from_slice(&u16::try_from(count).unwrap().to_be_bytes());
    for _ in 0..count {
        entries.extend_from_slice(&[0x01, 0xc0]);
    }
    wire(&entries)
}

#[test]
fn fields_cap_holds_at_its_limit() {
    let cap = DECODE_BUDGET / std::mem::size_of::<Field>();
    let at_cap = fields_input(cap);
    let (decoded, largest) =
        largest_during(|| Message::unpack(&at_cap, None, None, DeliveryMethod::Direct));
    eprintln!("fields at the cap {cap}: largest allocation {largest} bytes");
    assert_eq!(decoded.unwrap().fields.len(), cap);
    assert!(largest <= BUDGET, "fields at the cap: {largest} bytes");
    let over = fields_input(cap + 1);
    assert_eq!(
        Message::unpack(&over, None, None, DeliveryMethod::Direct).unwrap_err(),
        leviculum_lxmf::MessageError::InvalidFormat
    );
}

#[test]
fn files_cap_holds_at_its_limit() {
    let file = [0x92, 0xa0, 0xc4, 0x00];
    let cap = DECODE_BUDGET / std::mem::size_of::<FileAttachment>();
    let at_cap = vec![(FIELD_FILE_ATTACHMENTS, files_value(cap, &file))];
    let (decoded, largest) = largest_during(|| MessageAttachments::from_fields(&at_cap));
    eprintln!("files at the cap {cap}: largest allocation {largest} bytes");
    assert_eq!(decoded.unwrap().files.len(), cap);
    assert!(largest <= BUDGET, "files at the cap: {largest} bytes");
    let over = vec![(FIELD_FILE_ATTACHMENTS, files_value(cap + 1, &file))];
    assert_eq!(
        MessageAttachments::from_fields(&over).unwrap_err(),
        leviculum_lxmf::AttachmentError::InvalidFormat
    );
}
