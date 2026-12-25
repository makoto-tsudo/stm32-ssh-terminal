//! Independent watchdog (IWDG1): restarts the board when nothing runs any
//! more, for example after an endless loop or a wait for hardware that
//! never answers. Also reports why the board last restarted.
//!
//! `heartbeat_task` pets it, so it covers the executor as a whole: one
//! stuck session among working tasks is not noticed.

use core::sync::atomic::{AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_stm32::Peri;
use embassy_stm32::pac;
use embassy_stm32::pac::iwdg::vals::Key;
use embassy_stm32::peripherals::IWDG1;
use embassy_stm32::wdg::IndependentWatchdog;
use term_core::reset::Cause;

/// Longest time without `pet`. The longest normal stop is a flash sector
/// erase (1-2 s, `storage::Writer::save`). The LSI clock behind the
/// watchdog is only accurate to a few percent.
const TIMEOUT_US: u32 = 10_000_000;

/// RCC_RSR as found at boot.
static RESET_FLAGS: AtomicU32 = AtomicU32::new(0);

/// Make the core start again after a reset, instead of halting there.
///
/// `probe-rs run` sets the reset vector catch (DEMCR.VC_CORERESET). If it
/// was killed, the setting outlives it, and even resets: `reboot` or the
/// watchdog would then stop the core before its first instruction, where
/// nothing but a power cycle helps.
///
/// Touches nothing but a debug setting, so it is safe in the HardFault
/// handler too.
pub fn run_after_reset() {
    const VC_CORERESET: u32 = 1 << 0;
    // SAFETY: only this debug bit is changed; nothing else in the firmware
    // writes DEMCR.
    unsafe {
        (*cortex_m::peripheral::DCB::PTR).demcr.modify(|r| r & !VC_CORERESET);
    }
    cortex_m::asm::dsb();
}

/// Read the reset cause, then start the watchdog. Nothing but a reset
/// stops it again.
pub fn start(iwdg: Peri<'static, IWDG1>) {
    // For the resets that give no warning (watchdog, reset button).
    run_after_reset();
    let flags = pac::RCC.rsr().read().0;
    // The flags add up over resets until cleared.
    pac::RCC.rsr().modify(|w| w.set_rmvf(true));
    pac::RCC.rsr().modify(|w| w.set_rmvf(false));
    RESET_FLAGS.store(flags, Ordering::Relaxed);
    match reset_cause() {
        Cause::Watchdog => warn!("last reset: {} (RCC_RSR {=u32:#010x})", Cause::Watchdog.as_str(), flags),
        c => info!("last reset: {} (RCC_RSR {=u32:#010x})", c.as_str(), flags),
    }

    // Do not count while a debugger holds the core.
    pac::DBGMCU.apb4fzr1().modify(|w| w.set_iwdg1(true));

    IndependentWatchdog::new(iwdg, TIMEOUT_US).unleash();
    // The new period takes a few LSI cycles to arrive (well under 1 ms;
    // bounded in case it never does), and counts from the next pet.
    for _ in 0..100 {
        let sr = pac::IWDG1.sr().read();
        if !sr.pvu() && !sr.rvu() {
            break;
        }
        embassy_time::block_for(embassy_time::Duration::from_micros(100));
    }
    pet();
}

/// Start the period anew. Before `start` this does nothing.
pub fn pet() {
    pac::IWDG1.kr().write(|w| w.set_key(Key::RESET));
}

pub fn reset_cause() -> Cause {
    Cause::from_rsr(RESET_FLAGS.load(Ordering::Relaxed))
}
