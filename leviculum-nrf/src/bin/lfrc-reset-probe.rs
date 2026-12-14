//! LFRC reset probe (#359): does a soft reset that lands during an LFRC
//! calibration hang the next boot's SoftDevice probe?
//!
//! The T114 DEC9947DAD9D2869 stayed USB-dark twice after a commanded
//! reset. An SWD read of the hung board found it in the SoftDevice's clock
//! teardown inside `sd_softdevice_disable` (the firmware's RAM probe,
//! `ble::required_app_ram_base`), interrupts masked, polling CLOCK
//! `EVENTS_DONE` for an LFRC calibration that never finishes. This binary
//! makes that situation on purpose (arm A) and fails to make it in a
//! control (arm B). It is a measurement instrument, not firmware: no bundle
//! carries it, and the one recipe that flashes it is
//! `just flash-t114-lfrc-reset-probe <port>`.
//!
//! Every boot, all lines `LFRC_PROBE …` on the debug CDC:
//!
//! 1. Read and clear RESETREAS; count the boot in the retained record.
//!    `LFRC_PROBE boot=<n> arm=<A|B> resetreas=0x… prev=<A|B|-> stage=start`,
//!    where `arm` is the arm planned at boot (the pin, or the boot counter's
//!    parity: odd A, even B) and `prev` the arm of the reset that led into
//!    this boot (`-` after a power-on).
//! 2. The firmware's probe, before USB enumerates exactly as on the
//!    boards: `sd_softdevice_enable` with the firmware's own
//!    [`CLOCK_CFG`], then `sd_softdevice_disable`, with `stage=sd_enable_ok`
//!    and `stage=sd_disable_ok` between and after. The firmware's
//!    `sd_ble_cfg_set` and `sd_ble_enable` in between are left out: the
//!    hang sits in the clock teardown of the disable, which those calls do
//!    not touch. A boot that hangs here is the finding; it never enumerates,
//!    so the host sees the port not coming back.
//! 3. With the SoftDevice disabled, the clocks by hand: start the HFXO
//!    (the calibration's reference, see below) and the LFCLK from the RC
//!    oscillator, `stage=clocks`. Then USB comes up, and the board waits
//!    for a go byte on the debug CDC: [`GO_PIN_A`] (0x01) or [`GO_PIN_B`]
//!    (0x02) pins the arm (kept across resets), [`GO_UNPIN`] (0x05) unpins
//!    it; each is also the go. They are control bytes the probe never
//!    prints, so a host tty that echoes the probe's own output back (a
//!    reader that has not set its port raw yet) cannot start a reset, and
//!    neither can a flash runner's read-back, which sends `b`. Without a go
//!    byte the board never resets.
//!    - Arm A, the trigger: `stage=reset arm=A`, flushed, then interrupts
//!      off, `TASKS_CAL`, and `sys_reset` at once, before `EVENTS_DONE`.
//!    - Arm B, the control: `TASKS_CAL`, wait for `EVENTS_DONE` (bounded,
//!      `stage=cal_done us=…` or `stage=cal_timeout us=…`), then
//!      `stage=reset arm=B`, flushed, `sys_reset`.
//!
//! Host side: `scripts/lfrc-reset-probe.sh <serial> <n> [A|B]`.
//!
//! # Pre-implementation review (the order's three questions)
//!
//! - **CAL with the SoftDevice disabled and only the LFRC running.** The
//!   nRF52840 Product Specification, CLOCK, "LFCLK controller > 32.768 kHz
//!   RC oscillator (LFRC) > Calibrating the 32.768 kHz RC oscillator":
//!   "After the LFRC oscillator is started and running, it can be
//!   calibrated by triggering the CAL task." Nothing there asks for the
//!   SoftDevice; once it is disabled the CLOCK registers are ours again.
//! - **Does calibration need the HFXO?** Yes, same section: "The HFCLK
//!   crystal oscillator has to be started (by triggering the HFCLKSTART
//!   task) in order for the calibration mechanism to work." So step 3
//!   starts the HFXO first and waits for `EVENTS_HFCLKSTARTED`. The S140
//!   does the same before its own `TASKS_CAL` (desk read of 0xBD62,
//!   attachment `lv0359-sd-probe-desk-2026-12-14.md`).
//! - **Does `sys_reset` right after `TASKS_CAL` land inside the window?**
//!   `cortex_m::peripheral::SCB::sys_reset` (cortex-m 0.7.7,
//!   `src/peripheral/scb.rs:847-863`) is `dsb`, one read-modify-write of
//!   AIRCR with SYSRESETREQ, `dsb`: a few cycles at 64 MHz, with
//!   interrupts already off. The calibration's duration is not in the
//!   CLOCK chapter, and the LFRC electrical page could not be read for
//!   this pass, so arm B measures it on the same board (`us=`): arm A is
//!   inside the window iff that number is well above a microsecond.
//!
//! # Retained record
//!
//! One `.retained` record of its own (`memory.x` RETAINED: NOLOAD, not
//! touched by the bootloader, so it survives `sys_reset`; a power cycle
//! loses it, and the magic check starts over at boot 1):
//!
//! ```text
//! offset 0  u32  magic  0x4C46_5243 ("LFRC")
//! offset 4  u32  boot   boot counter, 1 on the first boot after power-on
//! offset 8  u32  pin    0 unpinned, b'A' or b'B' pinned
//! offset 12 u32  last   the arm of the last reset (b'A'/b'B'), 0 none
//! ```
//!
//! CLOCK register offsets, from `nrf-pac` 0.2.0
//! `src/chips/nrf52840/pac.rs` (base 0x4000_0000, `:230`):
//! `TASKS_HFCLKSTART` 0x000 (`:9947`), `TASKS_LFCLKSTART` 0x008 (`:9957`),
//! `TASKS_LFCLKSTOP` 0x00C (`:9962`), `TASKS_CAL` 0x010 (`:9967`),
//! `EVENTS_HFCLKSTARTED` 0x100 (`:9982`), `EVENTS_LFCLKSTARTED` 0x104
//! (`:9987`), `EVENTS_DONE` 0x10C (`:9992`), `HFCLKSTAT` 0x40C (`:10027`),
//! `LFCLKSTAT` 0x418 (`:10037`), `LFCLKSRC` 0x518 (`:10049`); POWER
//! `RESETREAS` 0x400 (`:21237`).

#![no_std]
#![no_main]

extern crate alloc;

use core::mem::MaybeUninit;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_time::{with_timeout, Duration, Timer};
use embassy_usb::class::cdc_acm::{self, CdcAcmClass, State};
use embassy_usb::control::{OutResponse, Request};
use embassy_usb::{Builder, Config, Handler, UsbDevice};
use leviculum_nrf::ble::{Irqs, CLOCK_CFG};
use leviculum_nrf::log::{LOG_RING, LOG_SIGNAL};
use leviculum_nrf::log_critical;
use nrf_softdevice::raw;
use static_cell::StaticCell;

#[cfg(feature = "bsp-rak4631")]
use leviculum_nrf::boards::rak4631 as board;
#[cfg(feature = "bsp-solarnode")]
use leviculum_nrf::boards::solarnode as board;
#[cfg(feature = "bsp-t1000e")]
use leviculum_nrf::boards::t1000e as board;
#[cfg(feature = "bsp-t114")]
use leviculum_nrf::boards::t114 as board;

/// The record of the module doc's table, as four words; the indices name
/// them.
#[link_section = ".retained"]
static mut RECORD: MaybeUninit<[u32; 4]> = MaybeUninit::uninit();
const R_MAGIC: usize = 0;
const R_BOOT: usize = 1;
const R_PIN: usize = 2;
const R_LAST: usize = 3;
const MAGIC: u32 = 0x4C46_5243;

fn rec_read(i: usize) -> u32 {
    // SAFETY: `i` < 4 (the four constants above); NOLOAD memory holds some
    // bit pattern and every u32 pattern is valid; single core, volatile.
    unsafe { read_volatile(addr_of_mut!(RECORD).cast::<u32>().add(i)) }
}

fn rec_write(i: usize, val: u32) {
    // SAFETY: as in `rec_read`.
    unsafe { write_volatile(addr_of_mut!(RECORD).cast::<u32>().add(i), val) }
}

// --- Registers -------------------------------------------------------------
//
// Raw, because `embassy-nrf` exports its PAC only under `unstable-pac` (the
// same reason as `qspi.rs`). Offsets from `nrf-pac` 0.2.0,
// `src/chips/nrf52840/pac.rs`; the CLOCK and POWER blocks share the base
// 0x4000_0000 (`:230`, `:232`).
const CLOCK: usize = 0x4000_0000;
/// `tasks_hfclkstart`, `:9947`.
const TASKS_HFCLKSTART: usize = CLOCK; // offset 0x000
/// `tasks_lfclkstart`, `:9957`.
const TASKS_LFCLKSTART: usize = CLOCK + 0x008;
/// `tasks_lfclkstop`, `:9962`.
const TASKS_LFCLKSTOP: usize = CLOCK + 0x00C;
/// `tasks_cal`, `:9967`.
const TASKS_CAL: usize = CLOCK + 0x010;
/// `events_hfclkstarted`, `:9982`.
const EVENTS_HFCLKSTARTED: usize = CLOCK + 0x100;
/// `events_lfclkstarted`, `:9987`.
const EVENTS_LFCLKSTARTED: usize = CLOCK + 0x104;
/// `events_done`, `:9992`.
const EVENTS_DONE: usize = CLOCK + 0x10C;
/// `hfclkstat`, `:10027`: SRC bit 0 (1 = HFXO), STATE bit 16.
const HFCLKSTAT: usize = CLOCK + 0x40C;
/// `lfclkstat`, `:10037`: SRC bits 1:0 (0 RC, 1 XTAL, 2 SYNTH), STATE bit 16.
const LFCLKSTAT: usize = CLOCK + 0x418;
/// `lfclksrc`, `:10049`: SRC bits 1:0, `vals::Lfclksrc::RC` = 0 (`:10742`).
const LFCLKSRC: usize = CLOCK + 0x518;
/// POWER `resetreas`, offset 0x400 (`:21237`), write-1-to-clear.
const RESETREAS: usize = CLOCK + 0x400;

const STAT_STATE: u32 = 1 << 16;

fn reg_read(addr: usize) -> u32 {
    // SAFETY: `addr` is one of the CLOCK/POWER registers above, always
    // mapped; the SoftDevice is disabled whenever this binary touches them.
    unsafe { read_volatile(addr as *const u32) }
}

fn reg_write(addr: usize, val: u32) {
    // SAFETY: as in `reg_read`.
    unsafe { write_volatile(addr as *mut u32, val) }
}

/// An arm byte as a letter, `-` for none.
fn arm_char(b: u32) -> char {
    match b {
        0x41 => 'A',
        0x42 => 'B',
        _ => '-',
    }
}

/// Core clock, for the DWT cycle counter the bounded waits use. The
/// counter runs from the CPU clock, not from the LFCLK this probe stops and
/// restarts, so a wait stays bounded whatever the clocks do.
const CYCLES_PER_US: u32 = 64;

/// Spin until `done()` or `limit_us` pass. Returns the elapsed µs and
/// whether `done()` was seen.
fn wait_until(limit_us: u32, mut done: impl FnMut() -> bool) -> (u32, bool) {
    let start = cortex_m::peripheral::DWT::cycle_count();
    loop {
        let elapsed = cortex_m::peripheral::DWT::cycle_count().wrapping_sub(start) / CYCLES_PER_US;
        if done() {
            return (elapsed, true);
        }
        if elapsed >= limit_us {
            return (elapsed, false);
        }
    }
}

/// The SoftDevice's assertion callback. The probe starts no BLE activity,
/// so reaching it means the enable/disable cycle itself faulted: panic,
/// which the lib's panic handler persists as a post-mortem.
unsafe extern "C" fn fault_handler(id: u32, pc: u32, info: u32) {
    panic!("SD fault in LFRC probe id={id} pc={pc:#x} info={info:#x}");
}

/// Bounds of the waits, in µs. The HFXO starts in well under a
/// millisecond and the LFRC in about one; a calibration in milliseconds.
/// Generous on purpose: a timeout is printed, never a hang.
const HFXO_LIMIT_US: u32 = 50_000;
const LFCLK_LIMIT_US: u32 = 50_000;
const CAL_LIMIT_US: u32 = 1_000_000;

/// The go bytes, the same as `scripts/lfrc-reset-probe.sh` sends: pin arm
/// A, pin arm B, unpin. Control bytes, so that no line the probe prints
/// can carry one (`scripts/test-lfrc-reset-probe.sh` checks this source
/// for it).
const GO_PIN_A: u8 = 0x01;
const GO_PIN_B: u8 = 0x02;
const GO_UNPIN: u8 = 0x05;

/// The go byte last received: 0 none yet, else one of the three above.
static GO: AtomicU8 = AtomicU8::new(0);
/// Flush handshake: the main task asks for generation N, the writer
/// reports the last generation whose pass drained the ring to empty.
static FLUSH_REQ: AtomicU32 = AtomicU32::new(0);
static FLUSH_DONE: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // Step 1, before anything else touches POWER.
    let resetreas = reg_read(RESETREAS);
    reg_write(RESETREAS, resetreas);
    if rec_read(R_MAGIC) != MAGIC {
        rec_write(R_BOOT, 0);
        rec_write(R_PIN, 0);
        rec_write(R_LAST, 0);
        rec_write(R_MAGIC, MAGIC);
    }
    let boot = rec_read(R_BOOT).wrapping_add(1);
    rec_write(R_BOOT, boot);
    let prev = arm_char(rec_read(R_LAST));
    rec_write(R_LAST, 0);
    let planned = planned_arm(boot, rec_read(R_PIN));

    // The firmware's HAL setup (`node_loop::enter`, `pre_usb`): HFXO,
    // LFCLK from RC (embassy-nrf's default), the IRQ priorities.
    let mut config = embassy_nrf::config::Config::default();
    config.hfclk_source = embassy_nrf::config::HfclkSource::ExternalXtal;
    config.gpiote_interrupt_priority = embassy_nrf::interrupt::Priority::P2;
    config.time_interrupt_priority = embassy_nrf::interrupt::Priority::P2;
    let p = embassy_nrf::init(config);
    leviculum_nrf::init_heap();
    leviculum_nrf::set_irq_priorities();
    // SAFETY: nothing else in this binary uses the DCB or the DWT; stolen
    // rather than taken so the bounded waits can never run on a stopped
    // counter.
    let mut cp = unsafe { cortex_m::Peripherals::steal() };
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    let vbus = leviculum_nrf::init_vbus();
    usb_init(&spawner, p.USBD, vbus);

    log_critical!("leviculum LFRC reset probe (#359)");
    log_critical!("[FW_BUILD] {}", leviculum_nrf::FW_BUILD_STAMP);
    log_critical!(
        "LFRC_PROBE boot={} arm={} resetreas={:#010x} prev={} stage=start",
        boot,
        planned,
        resetreas,
        prev
    );

    // Step 2: the firmware's probe, still before the first await, so USB
    // has not enumerated yet, as on the boards.
    // SAFETY: nothing has enabled the SoftDevice in this boot, and
    // `CLOCK_CFG` is a static that outlives the call.
    let ret = unsafe { raw::sd_softdevice_enable(&CLOCK_CFG, Some(fault_handler)) };
    if ret == raw::NRF_SUCCESS {
        log_critical!("LFRC_PROBE boot={} stage=sd_enable_ok ret={}", boot, ret);
        // SAFETY: enabled just above; no BLE stack was initialised.
        let ret = unsafe { raw::sd_softdevice_disable() };
        log_critical!("LFRC_PROBE boot={} stage=sd_disable_ok ret={}", boot, ret);
    } else {
        log_critical!(
            "LFRC_PROBE boot={} stage=sd_enable_failed ret={}",
            boot,
            ret
        );
    }

    // Step 3 preparation, still synchronous: the SoftDevice's teardown may
    // have stopped the HFXO, and USB and the calibration both need it; the
    // LFCLK runs the timer every await below depends on.
    clocks_up(boot);

    // USB enumerates from here on. Wait for the driver's go byte.
    while GO.load(Ordering::Relaxed) == 0 {
        Timer::after_millis(20).await;
    }
    let arm = planned_arm(boot, rec_read(R_PIN));
    reg_write(EVENTS_DONE, 0);
    if arm == 'A' {
        log_critical!("LFRC_PROBE boot={} stage=reset arm=A", boot);
        rec_write(R_LAST, u32::from(b'A'));
        flush().await;
        cortex_m::interrupt::disable();
        reg_write(TASKS_CAL, 1);
        cortex_m::peripheral::SCB::sys_reset();
    }
    reg_write(TASKS_CAL, 1);
    let (us, done) = wait_until(CAL_LIMIT_US, || reg_read(EVENTS_DONE) != 0);
    let stage = if done { "cal_done" } else { "cal_timeout" };
    log_critical!("LFRC_PROBE boot={} stage={} us={}", boot, stage, us);
    log_critical!("LFRC_PROBE boot={} stage=reset arm=B", boot);
    rec_write(R_LAST, u32::from(b'B'));
    flush().await;
    cortex_m::peripheral::SCB::sys_reset();
}

/// The arm for `boot`: the pin if one is set, else odd boots A, even B.
fn planned_arm(boot: u32, pin: u32) -> char {
    match arm_char(pin) {
        '-' if boot % 2 == 1 => 'A',
        '-' => 'B',
        pinned => pinned,
    }
}

/// Start the HFXO and the LFCLK from the LFRC by hand, and say how.
fn clocks_up(boot: u32) {
    let hf = reg_read(HFCLKSTAT);
    let hf_before = if hf & STAT_STATE != 0 && hf & 1 == 1 {
        "xtal"
    } else {
        "hfint"
    };
    reg_write(EVENTS_HFCLKSTARTED, 0);
    reg_write(TASKS_HFCLKSTART, 1);
    let (hf_us, hf_ok) = wait_until(HFXO_LIMIT_US, || reg_read(EVENTS_HFCLKSTARTED) != 0);

    let lf = reg_read(LFCLKSTAT);
    let lf_running = lf & STAT_STATE != 0;
    let lf_before = match (lf_running, lf & 3) {
        (false, _) => "stopped",
        (true, 0) => "rc",
        (true, 1) => "xtal",
        (true, _) => "synth",
    };
    // A fresh start from the RC, as the order asks: stop it first when it
    // runs (LFCLKSRC may only be written while it is stopped). No
    // calibration can be in flight here: the SoftDevice is disabled, and
    // its teardown waits for DONE before it returns.
    if lf_running {
        reg_write(TASKS_LFCLKSTOP, 1);
        let _ = wait_until(LFCLK_LIMIT_US, || reg_read(LFCLKSTAT) & STAT_STATE == 0);
    }
    reg_write(LFCLKSRC, 0);
    reg_write(EVENTS_LFCLKSTARTED, 0);
    reg_write(TASKS_LFCLKSTART, 1);
    let (lf_us, lf_ok) = wait_until(LFCLK_LIMIT_US, || reg_read(EVENTS_LFCLKSTARTED) != 0);
    log_critical!(
        "LFRC_PROBE boot={} stage=clocks hf_before={} hfxo_ok={} hfxo_us={} lf_before={} lfrc_ok={} lfrc_us={}",
        boot,
        hf_before,
        u8::from(hf_ok),
        hf_us,
        lf_before,
        u8::from(lf_ok),
        lf_us
    );
}

/// Ask the writer for one pass that empties the ring, wait for it (at most
/// two seconds), then give the host a moment to take the last packet.
async fn flush() {
    let want = FLUSH_REQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    LOG_SIGNAL.signal(());
    let _ = with_timeout(Duration::from_millis(2000), async {
        while FLUSH_DONE.load(Ordering::Relaxed) < want {
            Timer::after_millis(5).await;
        }
    })
    .await;
    Timer::after_millis(50).await;
}

// --- USB: the firmware's two CDC-ACMs --------------------------------------
//
// The probe's own, because the firmware's `usb::init` reads the debug port
// for its four fixed commands and nothing else, and the probe needs the go
// byte. Same VID/PID, strings and serial as the firmware, and the same two
// CDCs as `usb::init`: the debug port at interfaces 00+01, so it keeps its
// by-id name (`…-if00`), and a second one at 02+03, which carries nothing
// here but is the port the flash runner waits for after a copy and touches
// at 1200 baud (`tools/uf2-runner.sh`, `find_all_t114_transport_ports`).
// The touch stays, so `just flash-one` brings the firmware back.
//
// `usb::serial_number` and `ble::CLOCK_CFG` are public for this binary
// alone, so it carries the firmware's own serial and clock config and not
// a copy. The serial lives in a `StaticCell`: one call per boot, and this
// binary never calls the firmware's `usb::init`, the other caller.

type UsbDriver = embassy_nrf::usb::Driver<'static, &'static SoftwareVbusDetect>;

static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
static MSOS_DESC: StaticCell<[u8; 0]> = StaticCell::new();
static CONTROL_BUF: StaticCell<[u8; 128]> = StaticCell::new();
static CDC_STATE: StaticCell<State<'static>> = StaticCell::new();
static CDC2_STATE: StaticCell<State<'static>> = StaticCell::new();
static TOUCH: StaticCell<Touch> = StaticCell::new();

fn usb_init(
    spawner: &Spawner,
    usbd: embassy_nrf::Peri<'static, embassy_nrf::peripherals::USBD>,
    vbus: &'static SoftwareVbusDetect,
) {
    let driver = embassy_nrf::usb::Driver::new(usbd, Irqs, vbus);
    let mut config = Config::new(board::CONFIG.usb_vid, board::CONFIG.usb_pid);
    config.manufacturer = Some(board::CONFIG.usb_manufacturer);
    config.product = Some(board::CONFIG.usb_product);
    config.serial_number = Some(leviculum_nrf::usb::serial_number());
    config.max_power = 100;
    config.composite_with_iads = true;
    let mut builder = Builder::new(
        driver,
        config,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 256]),
        MSOS_DESC.init([0; 0]),
        CONTROL_BUF.init([0; 128]),
    );
    builder.handler(TOUCH.init(Touch));
    let cdc = CdcAcmClass::new(&mut builder, CDC_STATE.init(State::new()), 64);
    let cdc2 = CdcAcmClass::new(&mut builder, CDC2_STATE.init(State::new()), 64);
    let usb = builder.build();
    let (tx, rx) = cdc.split();
    spawner.must_spawn(usb_task(usb));
    spawner.must_spawn(writer_task(tx));
    spawner.must_spawn(reader_task(rx));
    spawner.must_spawn(sink_task(cdc2));
}

/// The second CDC: whatever a host writes there is read and dropped.
#[embassy_executor::task]
async fn sink_task(mut cdc: CdcAcmClass<'static, UsbDriver>) {
    let mut buf = [0u8; 64];
    loop {
        cdc.wait_connection().await;
        while cdc.read_packet(&mut buf).await.is_ok() {}
    }
}

/// The 1200-baud touch into the UF2 bootloader, as in the firmware's
/// `usb::BaudTouchHandler`: the same predicate and the same GPREGRET seam.
struct Touch;

impl Handler for Touch {
    fn control_out(&mut self, req: Request, data: &[u8]) -> Option<OutResponse> {
        if leviculum_usb_policy::is_bootloader_touch(
            req.request_type as u8,
            req.recipient as u8,
            req.request,
            data,
        ) {
            const DFU_MAGIC_UF2_RESET: u8 = 0x57;
            leviculum_nrf::usb::write_gpregret(DFU_MAGIC_UF2_RESET);
            cortex_m::peripheral::SCB::sys_reset();
        }
        None
    }
}

#[embassy_executor::task]
async fn usb_task(mut usb: UsbDevice<'static, UsbDriver>) {
    usb.run().await;
}

/// Drain the log ring to the host while it holds DTR, and report each pass
/// that emptied it to [`flush`].
#[embassy_executor::task]
async fn writer_task(mut cdc: cdc_acm::Sender<'static, UsbDriver>) {
    let mut chunk = [0u8; 64];
    loop {
        let _ = with_timeout(Duration::from_millis(100), LOG_SIGNAL.wait()).await;
        if !cdc.dtr() {
            continue;
        }
        let req = FLUSH_REQ.load(Ordering::Relaxed);
        let mut emptied = true;
        loop {
            let n = LOG_RING.read(&mut chunk);
            if n == 0 {
                break;
            }
            let wrote =
                with_timeout(Duration::from_millis(50), cdc.write_packet(&chunk[..n])).await;
            if !matches!(wrote, Ok(Ok(()))) {
                emptied = false;
                break;
            }
        }
        if emptied {
            FLUSH_DONE.store(req, Ordering::Relaxed);
        }
    }
}

/// The go byte: [`GO_PIN_A`] or [`GO_PIN_B`] pins the arm in the retained
/// record, [`GO_UNPIN`] unpins it; any of the three lets the probe go on to
/// step 3. `b` prints the build stamp again, as the firmware's debug port
/// does, for the flash runner's read-back.
#[embassy_executor::task]
async fn reader_task(mut cdc: cdc_acm::Receiver<'static, UsbDriver>) {
    let mut buf = [0u8; 64];
    loop {
        cdc.wait_connection().await;
        while let Ok(n) = cdc.read_packet(&mut buf).await {
            for &b in &buf[..n] {
                let pin = match b {
                    GO_PIN_A => u32::from(b'A'),
                    GO_PIN_B => u32::from(b'B'),
                    GO_UNPIN => 0,
                    b'b' => {
                        log_critical!("[FW_BUILD] {}", leviculum_nrf::FW_BUILD_STAMP);
                        continue;
                    }
                    _ => continue,
                };
                rec_write(R_PIN, pin);
                let shown = if pin == 0 {
                    "none"
                } else if pin == 0x41 {
                    "A"
                } else {
                    "B"
                };
                log_critical!("LFRC_PROBE pin={}", shown);
                GO.store(b, Ordering::Relaxed);
            }
        }
    }
}
