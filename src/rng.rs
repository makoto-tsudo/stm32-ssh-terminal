//! Hardware RNG shared between the network stack seed and the SSH crypto.
//!
//! `sunset` gets its randomness through `getrandom`; with
//! `--cfg getrandom_backend="custom"` (see `.cargo/config.toml`) getrandom
//! calls `__getrandom_v03_custom`, which we route to the STM32 RNG.

use core::cell::RefCell;

use embassy_stm32::peripherals::RNG;
use embassy_stm32::rng::Rng;
use embassy_sync::blocking_mutex::CriticalSectionMutex;

static HW_RNG: CriticalSectionMutex<RefCell<Option<Rng<'static, RNG>>>> =
    CriticalSectionMutex::new(RefCell::new(None));

/// Hand the RNG peripheral over to the global instance.
pub fn init(rng: Rng<'static, RNG>) {
    HW_RNG.lock(|r| r.replace(Some(rng)));
}

/// Fill `buf` with random bytes. Returns `false` if `init` has not run.
///
/// The STM32 RNG is polled (no interrupt), so this is safe inside the
/// critical section. Seed/clock errors are recovered by the HAL.
pub fn fill(buf: &mut [u8]) -> bool {
    HW_RNG.lock(|r| match r.borrow_mut().as_mut() {
        Some(rng) => {
            rng.fill_bytes(buf);
            true
        }
        None => false,
    })
}

/// `N` random bytes, for keys, salts, nonces and seeds.
///
/// Panics if the RNG has not been initialised: that is a start-up ordering
/// bug, and continuing would silently use predictable (all-zero) values.
pub fn bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    if !fill(&mut buf) {
        defmt::panic!("RNG used before rng::init");
    }
    buf
}

#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    // SAFETY: getrandom guarantees `dest` is valid for writes of `len` bytes.
    let buf = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    if fill(buf) {
        Ok(())
    } else {
        Err(getrandom::Error::new_custom(1))
    }
}
