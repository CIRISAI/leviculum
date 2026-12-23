//! Bound decoder reservations by the input length (LV-1647).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use leviculum_lxmf::constants::FIELD_FILE_ATTACHMENTS;
use leviculum_lxmf::{msgpack, DeliveryMethod, Field, FileAttachment, Message, MessageAttachments};

struct Counting;

static ARMED: AtomicBool = AtomicBool::new(false);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is handed to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.load(Ordering::SeqCst) {
            LARGEST.fetch_max(layout.size(), Ordering::SeqCst);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn largest_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.store(0, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    let value = f();
    ARMED.store(false, Ordering::SeqCst);
    (value, LARGEST.load(Ordering::SeqCst))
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
