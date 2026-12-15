//! LFRC reset probe (#359): does a soft reset that lands during an LFRC
//! calibration hang the next boot's SoftDevice probe?
//!
//! An SWD read of a hung T114 found it in `sd_softdevice_disable`, inside
//! the firmware's RAM probe (`ble::required_app_ram_base`), interrupts
//! masked, waiting for an LFRC calibration DONE that never came. This
//! image makes such a reset on purpose (arm A) and a control reset after
//! the calibration ended (arm B), and it measures the two fix directions:
//! a SoftDevice disable before the reset (arm C) and a boot that skips the
//! probe after a reset during a calibration (arm D). It is a measurement instrument, not
//! firmware: no bundle carries it, and the one recipe that flashes it is
//! `just flash-t114-lfrc-reset-probe <port>`.
//!
//! USB is the firmware's own (`usb::init`): the debug CDC at interface 00,
//! the transport CDC at 02+03, the 1200-baud touch, so the flash runner
//! finds it and `just flash-one <port>` brings the firmware back. The probe
//! reads the debug port through `usb::set_debug_rx_tap`.
//!
//! # Commands on the debug CDC
//!
//! | byte | effect |
//! |---|---|
//! | 0x01 | arm A: start a calibration (`TASKS_CAL`) and reset at once, before `EVENTS_DONE` |
//! | 0x02 | arm B: start a calibration, wait for `EVENTS_DONE` (bounded), then reset |
//! | 0x03 | arm C: enable the SoftDevice with `CLOCK_CFG` (it calibrates every 4 s), wait a pseudo-random 0 to 8000 ms, `sd_softdevice_disable`, then reset |
//! | 0x04 | arm D: as arm A; the record names D, so the next boot skips the probe and enables the SoftDevice once, as `Softdevice::enable` does |
//! | 0x05 | print this boot's stage lines again, unchanged and in order |
//! | `b` | print the `[FW_BUILD]` line again, for the flash runner's read-back |
//!
//! Without a command the board never resets. No text the probe prints
//! contains a byte from 0x01 to 0x05, so a tty that echoes cannot arm it
//! (`scripts/test-lfrc-probe-source.sh` checks the literals).
//!
//! # Lines
//!
//! Every line is `[INFO!] LFRC_PROBE boot=<n> stage=<name> ...`, one line
//! each, in this order. `boot` counts boots since the last power-on (a
//! record in `.retained`, which survives `sys_reset` and not a power cycle).
//! A boot that hangs in the SoftDevice probe stops after `stage=clocks` or
//! `stage=sd_enable_ok` and never enumerates on USB: the host sees no port.
//!
//! A boot after an arm D reset prints `stage=sd_up` in place of the two
//! probe lines and keeps the SoftDevice enabled. Its clocks are then only
//! read: CLOCK and POWER share the block the SoftDevice guards, and a write
//! is an MWU fault (`usb.rs`, `write_gpregret`). So an arm A, B or D
//! command in such a boot relays: it prints its `stage=reset` line with the
//! clocks as read, resets, and the next boot, before USB and before it
//! counts itself in `boot`, starts the clocks and runs the arm's calibration
//! and reset without a line (a relayed B prints no `cal_done`). Arm C there
//! skips its enable, the SoftDevice already runs.
//!
//! | line | fields | when |
//! |---|---|---|
//! | `stage=start` | `boot=` `resetreas=` `prev=` | first; `resetreas` the POWER RESETREAS word (bit 2 SREQ is a soft reset), `prev` the arm of the reset that led here (`A` to `D`, `-` none) |
//! | `stage=clocks` | `boot=` `hfxo_ok=` `hfxo_us=` `lfrc_ok=` `lfrc_us=` | the clocks as the HAL started them, before the SoftDevice probe; `_ok` 1 when running from the HF crystal and the LFRC, `_us` the wait |
//! | `stage=sd_enable_ok` | `boot=` `ret=` | `sd_softdevice_enable` with the firmware's `CLOCK_CFG` returned 0 |
//! | `stage=sd_enable_failed` | `boot=` `ret=` | it returned `ret`; no disable line follows |
//! | `stage=sd_disable_ok` | `boot=` `ret=` | `sd_softdevice_disable` returned `ret` (the hang of #359 sits inside this call) |
//! | `stage=sd_up` | `boot=` `ret=` | only after an arm D reset, in place of the probe lines: `sd_softdevice_enable` with `CLOCK_CFG` returned `ret`; the SoftDevice stays enabled |
//! | `stage=clocks_after` | `boot=` `hfxo_ok=` `hfxo_us=` `lfrc_ok=` `lfrc_us=` | after the probe, the clocks started again where the teardown stopped them; USB and the timers need both, so a 0 here explains a board that never enumerates |
//! | `stage=cal_done` | `boot=` `us=` | arm B: `EVENTS_DONE` came after `us` |
//! | `stage=cal_timeout` | `boot=` `us=` | arm B: no `EVENTS_DONE` within `us` |
//! | `stage=c_disable` | `boot=` `ret=` `us=` `wait_ms=` | arm C: after `wait_ms` with the SoftDevice enabled, `sd_softdevice_disable` returned `ret` after `us`; then the clocks are started again for the reset line |
//! | `stage=reset` | `boot=` `arm=` `hfxo_ok=` `lfrc_ok=` | last line before `sys_reset`; the clock flags as they stood when the calibration started |
//!
//! The build stamp `[FW_BUILD] ...` precedes `stage=start`. The shared USB
//! code adds `[BOOT_TRACE] stage=usb_enabled` and `stage=usb_up` lines,
//! without `LFRC_PROBE`; a reader takes only `LFRC_PROBE` lines as stage
//! lines. They are not reprinted.
//!
//! # Calibration preconditions
//!
//! nRF52840 Product Specification, CLOCK, "Calibrating the 32.768 kHz RC
//! oscillator": the LFRC must run and the HFXO must be started for the
//! calibration to work. After the SoftDevice's disable both may be stopped,
//! so an arm starts what does not run before `TASKS_CAL` and reports both
//! on its `stage=reset` line. A reset with `hfxo_ok=0` or `lfrc_ok=0` did
//! not calibrate and decides nothing.
//!
//! The CLOCK and POWER register offsets below are those of `nrf-pac` 0.2.0,
//! `src/chips/nrf52840/pac.rs` (both blocks at 0x4000_0000).

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write as _;
use core::mem::MaybeUninit;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_time::{with_timeout, Duration, Timer};
use leviculum_nrf::ble::CLOCK_CFG;
use leviculum_nrf::log::{LOG_RING, LOG_SIGNAL};
use leviculum_nrf::log_critical;
use nrf_softdevice::raw;

#[cfg(feature = "bsp-rak4631")]
use leviculum_nrf::boards::rak4631 as board;
#[cfg(feature = "bsp-solarnode")]
use leviculum_nrf::boards::solarnode as board;
#[cfg(feature = "bsp-t1000e")]
use leviculum_nrf::boards::t1000e as board;
#[cfg(feature = "bsp-t114")]
use leviculum_nrf::boards::t114 as board;

/// The command bytes of the module doc's table.
const CMD_ARM_A: u8 = 0x01;
const CMD_ARM_B: u8 = 0x02;
const CMD_ARM_C: u8 = 0x03;
const CMD_ARM_D: u8 = 0x04;
const CMD_REPRINT: u8 = 0x05;

/// The last command byte the tap saw, 0 when none waits.
static CMD: AtomicU8 = AtomicU8::new(0);
/// Set by `b`; the main task prints the stamp (it owns the boot lines).
static BANNER: AtomicBool = AtomicBool::new(false);

/// The debug port's tap: remember the last command, ignore other bytes.
fn tap(bytes: &[u8]) {
    for &b in bytes {
        match b {
            CMD_ARM_A | CMD_ARM_B | CMD_ARM_C | CMD_ARM_D | CMD_REPRINT => {
                CMD.store(b, Ordering::Relaxed)
            }
            b'b' => BANNER.store(true, Ordering::Relaxed),
            _ => {}
        }
    }
}

// --- Retained record --------------------------------------------------------
//
// magic, boot counter, arm of the last reset (0 none, else 'A' to 'D'; 'D'
// is the flag that makes the next boot skip the probe), arm a relay boot
// runs (0 none).
#[link_section = ".retained"]
static mut RECORD: MaybeUninit<[u32; 4]> = MaybeUninit::uninit();
const R_MAGIC: usize = 0;
const R_BOOT: usize = 1;
const R_LAST: usize = 2;
const R_RELAY: usize = 3;
const MAGIC: u32 = 0x4C46_5243;

fn rec_read(i: usize) -> u32 {
    // SAFETY: `i` < 4 (the constants above); NOLOAD memory holds some bit
    // pattern and every u32 pattern is valid; single core, volatile.
    unsafe { read_volatile(addr_of_mut!(RECORD).cast::<u32>().add(i)) }
}

fn rec_write(i: usize, val: u32) {
    // SAFETY: as in `rec_read`.
    unsafe { write_volatile(addr_of_mut!(RECORD).cast::<u32>().add(i), val) }
}

// --- Registers --------------------------------------------------------------

const CLOCK: usize = 0x4000_0000;
const TASKS_HFCLKSTART: usize = CLOCK;
const TASKS_LFCLKSTART: usize = CLOCK + 0x008;
const TASKS_CAL: usize = CLOCK + 0x010;
const EVENTS_HFCLKSTARTED: usize = CLOCK + 0x100;
const EVENTS_LFCLKSTARTED: usize = CLOCK + 0x104;
const EVENTS_DONE: usize = CLOCK + 0x10C;
const RESETREAS: usize = CLOCK + 0x400;
/// SRC bit 0 (1 = HFXO), STATE bit 16.
const HFCLKSTAT: usize = CLOCK + 0x40C;
/// SRC bits 1:0 (0 = RC), STATE bit 16.
const LFCLKSTAT: usize = CLOCK + 0x418;
const LFCLKSRC: usize = CLOCK + 0x518;
const STAT_STATE: u32 = 1 << 16;

fn reg_read(addr: usize) -> u32 {
    // SAFETY: `addr` is one of the CLOCK/POWER registers above, always
    // mapped; the probe writes them only while the SoftDevice is disabled.
    unsafe { read_volatile(addr as *const u32) }
}

fn reg_write(addr: usize, val: u32) {
    // SAFETY: as in `reg_read`.
    unsafe { write_volatile(addr as *mut u32, val) }
}

fn hfxo_running() -> bool {
    let s = reg_read(HFCLKSTAT);
    s & STAT_STATE != 0 && s & 1 == 1
}

fn lfrc_running() -> bool {
    let s = reg_read(LFCLKSTAT);
    s & STAT_STATE != 0 && s & 3 == 0
}

/// Core clock in MHz, for the DWT cycle counter. It runs from the CPU
/// clock, not the LFCLK, so a wait stays bounded whatever the LF clock does.
const CYCLES_PER_US: u32 = 64;
const CLOCK_LIMIT_US: u32 = 50_000;
const CAL_LIMIT_US: u32 = 1_000_000;

/// Spin until `done()` or `limit_us`; the elapsed µs and whether it came.
fn wait_until(limit_us: u32, mut done: impl FnMut() -> bool) -> (u32, bool) {
    let start = cortex_m::peripheral::DWT::cycle_count();
    loop {
        let us = cortex_m::peripheral::DWT::cycle_count().wrapping_sub(start) / CYCLES_PER_US;
        if done() {
            return (us, true);
        }
        if us >= limit_us {
            return (us, false);
        }
    }
}

/// Start the HFXO and the LFCLK from the LFRC where they do not run, and
/// wait for each (bounded). Returns `(hfxo_ok, hfxo_us, lfrc_ok, lfrc_us)`.
fn clocks_up() -> (bool, u32, bool, u32) {
    clocks(true)
}

/// As [`clocks_up`]; with `start` false it only waits and reads, for a
/// boot whose SoftDevice is enabled and guards the CLOCK block.
fn clocks(start: bool) -> (bool, u32, bool, u32) {
    if start && !hfxo_running() {
        reg_write(EVENTS_HFCLKSTARTED, 0);
        reg_write(TASKS_HFCLKSTART, 1);
    }
    let (hf_us, hf_ok) = wait_until(CLOCK_LIMIT_US, hfxo_running);
    if start && reg_read(LFCLKSTAT) & STAT_STATE == 0 {
        // LFCLKSRC may be written only while the LFCLK is stopped.
        reg_write(LFCLKSRC, 0);
        reg_write(EVENTS_LFCLKSTARTED, 0);
        reg_write(TASKS_LFCLKSTART, 1);
    }
    let (lf_us, lf_ok) = wait_until(CLOCK_LIMIT_US, lfrc_running);
    (hf_ok, hf_us, lf_ok, lf_us)
}

/// The SoftDevice's assertion callback: the probe starts no BLE activity,
/// so reaching it means the enable/disable itself faulted. The lib's panic
/// handler persists the panic as a post-mortem.
unsafe extern "C" fn fault_handler(id: u32, pc: u32, info: u32) {
    panic!("SD fault in LFRC probe id={id} pc={pc:#x} info={info:#x}");
}

// --- The current boot's lines ----------------------------------------------

/// Room for the stamp and the stage lines of one boot (about 450 bytes).
const BOOT_LINES: usize = 1024;

/// This boot's lines, kept for the reprint. A line that does not fit is
/// still printed but not kept; the table's order shows the gap.
struct Boot {
    buf: [u8; BOOT_LINES],
    len: usize,
}

impl Boot {
    /// Print one line and keep it; a line that does not fit is not kept.
    fn line(&mut self, args: core::fmt::Arguments) {
        log_critical!("{}", args);
        let start = self.len;
        if self.write_fmt(args).is_ok() && self.len < BOOT_LINES {
            self.buf[self.len] = b'\n';
            self.len += 1;
        } else {
            self.len = start;
        }
    }

    /// Print every kept line again, in order.
    fn reprint(&self) {
        for one in self.buf[..self.len].split(|&b| b == b'\n') {
            // Whole `&str` pieces went in, so every line is UTF-8.
            if let Ok(text) = core::str::from_utf8(one) {
                if !text.is_empty() {
                    log_critical!("{}", text);
                }
            }
        }
    }
}

impl core::fmt::Write for Boot {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len + s.len();
        if end > BOOT_LINES {
            return Err(core::fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Wait until the debug writer has taken every byte (at most two seconds,
/// it drains only while a host holds DTR), then give the host a moment.
async fn flush() {
    LOG_SIGNAL.signal(());
    let _ = with_timeout(Duration::from_millis(2000), async {
        while LOG_RING.pending() != 0 {
            Timer::after_millis(5).await;
        }
    })
    .await;
    Timer::after_millis(50).await;
}

fn arm_char(b: u32) -> char {
    match b {
        0x41..=0x44 => char::from(b as u8),
        _ => '-',
    }
}

/// Start a calibration and reset at once, interrupts masked, before
/// `EVENTS_DONE`: arms A and D.
fn cal_reset() -> ! {
    cortex_m::interrupt::disable();
    reg_write(TASKS_CAL, 1);
    cortex_m::peripheral::SCB::sys_reset()
}

/// A relay boot (module doc): run arm `arm`'s calibration and reset with
/// the SoftDevice never enabled, before USB, without a line.
fn relay(arm: u32) -> ! {
    rec_write(R_RELAY, 0);
    // SAFETY: nothing else in this boot uses the DCB or the DWT.
    let mut cp = unsafe { cortex_m::Peripherals::steal() };
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    clocks_up();
    reg_write(EVENTS_DONE, 0);
    rec_write(R_LAST, arm);
    if arm == u32::from(b'B') {
        reg_write(TASKS_CAL, 1);
        wait_until(CAL_LIMIT_US, || reg_read(EVENTS_DONE) != 0);
        cortex_m::peripheral::SCB::sys_reset();
    }
    cal_reset()
}

/// The longest wait of arm C: two calibration intervals of `CLOCK_CFG`
/// (`rc_ctiv` 16 = 4 s), so the disable falls at every phase of one.
const C_WAIT_MAX_MS: u32 = 8000;

/// A pseudo-random wait for arm C, from the cycle counter at the command
/// (the host's timing moves it by many cycles) and the boot number.
fn c_wait_ms(boot: u32) -> u32 {
    let mut x = (cortex_m::peripheral::DWT::cycle_count() ^ boot.wrapping_mul(0x9E37_79B9)) | 1;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x % (C_WAIT_MAX_MS + 1)
}

/// Arm C: direction (a) of #359 as the firmware would run it, a
/// SoftDevice disable before the reset.
async fn arm_c(lines: &mut Boot, boot: u32, sd_on: bool) -> ! {
    if !sd_on {
        // SAFETY: the SoftDevice is disabled in this boot (`sd_on` false);
        // `CLOCK_CFG` is a const that outlives the call.
        let ret = unsafe { raw::sd_softdevice_enable(&CLOCK_CFG, Some(fault_handler)) };
        if ret != raw::NRF_SUCCESS {
            lines.line(format_args!(
                "LFRC_PROBE boot={boot} stage=sd_enable_failed ret={ret}"
            ));
        }
    }
    let wait_ms = c_wait_ms(boot);
    Timer::after_millis(u64::from(wait_ms)).await;
    let start = cortex_m::peripheral::DWT::cycle_count();
    // SAFETY: enabled above or since boot; no BLE stack was initialised.
    let ret = unsafe { raw::sd_softdevice_disable() };
    let us = cortex_m::peripheral::DWT::cycle_count().wrapping_sub(start) / CYCLES_PER_US;
    // The teardown may have stopped the HFXO, which the lines need on USB.
    let (hf_ok, _, lf_ok, _) = clocks_up();
    rec_write(R_LAST, u32::from(b'C'));
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=c_disable ret={ret} us={us} wait_ms={wait_ms}"
    ));
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=reset arm=C hfxo_ok={} lfrc_ok={}",
        u8::from(hf_ok),
        u8::from(lf_ok)
    ));
    flush().await;
    cortex_m::peripheral::SCB::sys_reset()
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    if rec_read(R_MAGIC) == MAGIC && rec_read(R_RELAY) != 0 {
        relay(rec_read(R_RELAY));
    }
    let resetreas = reg_read(RESETREAS);
    reg_write(RESETREAS, resetreas);
    if rec_read(R_MAGIC) != MAGIC {
        rec_write(R_BOOT, 0);
        rec_write(R_LAST, 0);
        rec_write(R_RELAY, 0);
        rec_write(R_MAGIC, MAGIC);
    }
    let boot = rec_read(R_BOOT).wrapping_add(1);
    rec_write(R_BOOT, boot);
    let prev = arm_char(rec_read(R_LAST));
    rec_write(R_LAST, 0);

    // The firmware's HAL setup: HFXO, LFCLK from the RC, IRQ priorities.
    let mut config = embassy_nrf::config::Config::default();
    config.hfclk_source = embassy_nrf::config::HfclkSource::ExternalXtal;
    config.gpiote_interrupt_priority = embassy_nrf::interrupt::Priority::P2;
    config.time_interrupt_priority = embassy_nrf::interrupt::Priority::P2;
    let p = embassy_nrf::init(config);
    leviculum_nrf::init_heap();
    leviculum_nrf::set_irq_priorities();
    // SAFETY: nothing else in this binary uses the DCB or the DWT.
    let mut cp = unsafe { cortex_m::Peripherals::steal() };
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    let vbus = leviculum_nrf::init_vbus();
    let _serial = leviculum_nrf::usb::init(&spawner, p.USBD, vbus, &board::CONFIG);
    leviculum_nrf::usb::set_debug_rx_tap(tap);

    let mut lines = Boot {
        buf: [0; BOOT_LINES],
        len: 0,
    };
    lines.line(format_args!("[FW_BUILD] {}", leviculum_nrf::FW_BUILD_STAMP));
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=start resetreas={resetreas:#010x} prev={prev}"
    ));
    let (hf_ok, hf_us, lf_ok, lf_us) = clocks_up();
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=clocks hfxo_ok={} hfxo_us={hf_us} lfrc_ok={} lfrc_us={lf_us}",
        u8::from(hf_ok),
        u8::from(lf_ok)
    ));

    // The firmware's probe, before the first await, so before USB
    // enumerates, as on the boards. After an arm D reset the probe is
    // skipped and the SoftDevice enabled once, as `Softdevice::enable` does.
    // SAFETY: nothing enabled the SoftDevice in this boot; `CLOCK_CFG` is
    // a const that outlives the call.
    let ret = unsafe { raw::sd_softdevice_enable(&CLOCK_CFG, Some(fault_handler)) };
    let sd_on = prev == 'D' && ret == raw::NRF_SUCCESS;
    if prev == 'D' {
        lines.line(format_args!("LFRC_PROBE boot={boot} stage=sd_up ret={ret}"));
    } else if ret == raw::NRF_SUCCESS {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=sd_enable_ok ret={ret}"
        ));
        // SAFETY: enabled just above; no BLE stack was initialised.
        let ret = unsafe { raw::sd_softdevice_disable() };
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=sd_disable_ok ret={ret}"
        ));
    } else {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=sd_enable_failed ret={ret}"
        ));
    }

    // The SoftDevice's teardown may have stopped the HFXO, which USB needs,
    // or the LFCLK, which runs every timer below; a board without them
    // would look hung to the host, so this says so first. An enabled
    // SoftDevice guards CLOCK: then only read.
    let (hf_ok, hf_us, lf_ok, lf_us) = clocks(!sd_on);
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=clocks_after hfxo_ok={} hfxo_us={hf_us} lfrc_ok={} lfrc_us={lf_us}",
        u8::from(hf_ok),
        u8::from(lf_ok)
    ));

    // USB enumerates from here on. Wait for a command.
    let arm = loop {
        if BANNER.swap(false, Ordering::Relaxed) {
            log_critical!("[FW_BUILD] {}", leviculum_nrf::FW_BUILD_STAMP);
        }
        match CMD.swap(0, Ordering::Relaxed) {
            CMD_ARM_A => break 'A',
            CMD_ARM_B => break 'B',
            CMD_ARM_C => break 'C',
            CMD_ARM_D => break 'D',
            CMD_REPRINT => lines.reprint(),
            _ => Timer::after_millis(20).await,
        }
    };

    if arm == 'C' {
        arm_c(&mut lines, boot, sd_on).await;
    }
    let (hf_ok, _, lf_ok, _) = clocks(!sd_on);
    let (hf_ok, lf_ok) = (u8::from(hf_ok), u8::from(lf_ok));
    if sd_on {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=reset arm={arm} hfxo_ok={hf_ok} lfrc_ok={lf_ok}"
        ));
        flush().await;
        rec_write(R_RELAY, u32::from(arm as u8));
        cortex_m::peripheral::SCB::sys_reset();
    }
    reg_write(EVENTS_DONE, 0);
    rec_write(R_LAST, u32::from(arm as u8));
    if arm == 'A' || arm == 'D' {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=reset arm={arm} hfxo_ok={hf_ok} lfrc_ok={lf_ok}"
        ));
        flush().await;
        cal_reset();
    }
    reg_write(TASKS_CAL, 1);
    let (us, done) = wait_until(CAL_LIMIT_US, || reg_read(EVENTS_DONE) != 0);
    if done {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=cal_done us={us}"
        ));
    } else {
        lines.line(format_args!(
            "LFRC_PROBE boot={boot} stage=cal_timeout us={us}"
        ));
    }
    lines.line(format_args!(
        "LFRC_PROBE boot={boot} stage=reset arm={arm} hfxo_ok={hf_ok} lfrc_ok={lf_ok}"
    ));
    flush().await;
    cortex_m::peripheral::SCB::sys_reset();
}
