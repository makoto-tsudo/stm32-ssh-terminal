//! Persistent SSH host key (ed25519) stored in the last flash sector.
//!
//! Layout: bank 2, sector 7 (0x081E_0000, 128 KiB) is reserved for
//! configuration (see memory.x). The host key record is at the start; the
//! settings record (src/config.rs) follows at +0x400 and is kept when the
//! host key is rewritten.
//!
//! | off | len | field                                  |
//! |-----|-----|----------------------------------------|
//! | 0   | 4   | magic `SSHK`                           |
//! | 4   | 4   | version (LE u32)                       |
//! | 8   | 32  | ed25519 secret seed                    |
//! | 40  | 8   | SHA-256(magic, version, seed)[..8]     |
//! | 48  | 16  | padding (0xFF)                         |
//!
//! 64 bytes = 2 flash words (STM32H7 programs 256-bit words).

use defmt::{info, warn};
use embassy_stm32::flash::{Blocking, Flash};
use embassy_stm32::pac;
use heapless::String;
use sha2::{Digest, Sha256};
use sunset::SignKey;
use term_core::settings::{RECORD_MAX, programmed_len};
use zeroize::Zeroize;

/// Offset of the config sector from the start of flash (0x0800_0000).
pub const CONFIG_OFFSET: u32 = 0x1E_0000;
const CONFIG_SECTOR_SIZE: u32 = term_core::settings::SECTOR_SIZE;
const SETTINGS_OFFSET: u32 = CONFIG_OFFSET + term_core::settings::SETTINGS_OFFSET;

const MAGIC: [u8; 4] = *b"SSHK";
const VERSION: u32 = 1;
const RECORD_LEN: usize = term_core::settings::HOSTKEY_RECORD_LEN;

pub type Fingerprint = String<64>;

pub struct HostKey {
    pub key: SignKey,
    pub fingerprint: Fingerprint,
    /// The settings record could not be kept while rewriting the sector
    /// (it was unreadable), so whatever was there is gone.
    pub settings_lost: bool,
}

/// The config sector holds a word that fails its ECC check.
#[derive(Debug, defmt::Format)]
pub struct EccError;

/// Read from the config sector without crashing on a damaged flash word.
///
/// A power loss during erase or program can leave 256-bit words with a
/// double-bit ECC error; reading one raises a bus fault (a HardFault on
/// every boot, since the sector is read first thing). Here the loads run
/// with FAULTMASK set and SCB.CCR.BFHFNMIGN on, which makes the core
/// ignore data bus faults; the flash controller's DBECCERR flag then tells
/// whether the data is good.
pub fn read_config(offset: u32, buf: &mut [u8]) -> Result<(), EccError> {
    const FLASH_BASE: u32 = 0x0800_0000;
    const BFHFNMIGN: u32 = 1 << 8;
    // The config sector is in bank 2.
    let bank = pac::FLASH.bank(1);
    bank.ccr().write(|w| {
        w.set_clr_dbeccerr(true);
        w.set_clr_sneccerr(true);
    });
    let base = (FLASH_BASE + offset) as *const u8;
    // SAFETY: the address range is inside the config flash sector; SCB is
    // only changed for the duration of the copy, with all exceptions and
    // interrupts masked (FAULTMASK).
    unsafe {
        let scb = &*cortex_m::peripheral::SCB::PTR;
        let ccr = scb.ccr.read();
        core::arch::asm!("cpsid f");
        scb.ccr.write(ccr | BFHFNMIGN);
        cortex_m::asm::dsb();
        cortex_m::asm::isb();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = core::ptr::read_volatile(base.add(i));
        }
        cortex_m::asm::dsb();
        scb.ccr.write(ccr);
        // Bus fault status left by an ignored load (BFSR, write 1 to clear).
        scb.cfsr.write(0xFF00);
        cortex_m::asm::isb();
        core::arch::asm!("cpsie f");
    }
    if bank.sr().read().dbeccerr() {
        bank.ccr().write(|w| w.set_clr_dbeccerr(true));
        buf.fill(0xFF);
        return Err(EccError);
    }
    Ok(())
}

/// Load the host key from flash, or generate and store a new one.
pub fn load_or_create(flash: &mut Flash<'_, Blocking>) -> HostKey {
    let mut rec = [0u8; RECORD_LEN];
    let stored = match read_config(CONFIG_OFFSET, &mut rec) {
        Ok(()) => parse(&rec),
        Err(e) => {
            warn!("host key record unreadable: {:?}", e);
            None
        }
    };
    let mut settings_lost = false;

    let mut seed = match stored {
        Some(seed) => {
            info!("host key loaded from flash");
            seed
        }
        None => {
            info!("no valid host key in flash, generating a new one");
            let seed: [u8; 32] = crate::rng::bytes();
            match store(flash, &seed) {
                Ok(lost) => {
                    info!("host key stored to flash");
                    settings_lost = lost;
                }
                Err(e) => warn!("could not store host key ({:?}); it will change on reboot", e),
            }
            seed
        }
    };
    rec.zeroize();

    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    seed.zeroize();
    let fingerprint = fingerprint(&signing.verifying_key().to_bytes());
    HostKey { key: SignKey::Ed25519(signing), fingerprint, settings_lost }
}

fn checksum(seed: &[u8; 32]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(MAGIC);
    h.update(VERSION.to_le_bytes());
    h.update(seed);
    let d = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&d[..8]);
    out
}

fn parse(rec: &[u8; RECORD_LEN]) -> Option<[u8; 32]> {
    if rec[0..4] != MAGIC || rec[4..8] != VERSION.to_le_bytes() {
        return None;
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&rec[8..40]);
    if rec[40..48] != checksum(&seed) {
        warn!("host key record checksum mismatch");
        seed.zeroize();
        return None;
    }
    Some(seed)
}

/// Write the host key record. Returns true if the settings record could
/// not be kept (it was unreadable).
fn store(flash: &mut Flash<'_, Blocking>, seed: &[u8; 32]) -> Result<bool, embassy_stm32::flash::Error> {
    let mut rec = [0xFFu8; RECORD_LEN];
    rec[0..4].copy_from_slice(&MAGIC);
    rec[4..8].copy_from_slice(&VERSION.to_le_bytes());
    rec[8..40].copy_from_slice(seed);
    rec[40..48].copy_from_slice(&checksum(seed));

    // Keep the settings record across the sector erase (a corrupt host key
    // record must not take valid settings with it).
    let mut settings = [0xFFu8; RECORD_MAX];
    let lost = read_config(SETTINGS_OFFSET, &mut settings).is_err();
    if lost {
        warn!("settings record unreadable (flash ECC error); it cannot be kept");
    }
    let r = (|| {
        flash.blocking_erase(CONFIG_OFFSET, CONFIG_OFFSET + CONFIG_SECTOR_SIZE)?;
        flash.blocking_write(CONFIG_OFFSET, &rec)?;
        let keep = programmed_len(&settings);
        if keep > 0 {
            flash.blocking_write(SETTINGS_OFFSET, &settings[..keep])?;
        }
        Ok(())
    })();
    rec.zeroize();
    settings.zeroize();
    r?;

    // Verify by reading back.
    let mut check = [0u8; RECORD_LEN];
    let _ = read_config(CONFIG_OFFSET, &mut check);
    let ok = parse(&check).map(|mut s| {
        let same = s == *seed;
        s.zeroize();
        same
    });
    check.zeroize();
    if ok != Some(true) {
        warn!("host key verify after write failed");
    }
    Ok(lost)
}

/// OpenSSH-style fingerprint: `SHA256:<base64 without padding>` of the
/// public key blob (`string "ssh-ed25519" || string pubkey`).
pub fn fingerprint(pubkey: &[u8; 32]) -> Fingerprint {
    const ALG: &[u8] = b"ssh-ed25519";
    let mut h = Sha256::new();
    h.update((ALG.len() as u32).to_be_bytes());
    h.update(ALG);
    h.update(32u32.to_be_bytes());
    h.update(pubkey);
    let d = h.finalize();

    let mut s = Fingerprint::new();
    let _ = s.push_str("SHA256:");
    crate::codec::base64_encode(&d, false, &mut s);
    s
}
