//! Flash access for the persistent configuration: two sectors used in
//! turn (format and choice of copy in `term_core::store`).
//!
//! Bank 2, sectors 6 and 7 (0x081C_0000 and 0x081E_0000, 128 KiB each) are
//! reserved in memory.x.

use defmt::{info, warn};
use embassy_stm32::flash::{Blocking, Error, Flash};
use embassy_stm32::pac;
use term_core::settings::{HOSTKEY_RECORD_LEN, RECORD_MAX, SECTOR_SIZE, SETTINGS_OFFSET, decode_record};
use term_core::store::{COMMIT_LEN, COMMIT_OFFSET, Choice, Slot, choose, commit_record, commit_seq, is_blank};
use zeroize::Zeroize;

/// Offsets from the start of flash of the two configuration sectors.
const SECTORS: [u32; 2] = [0x1C_0000, 0x1E_0000];
const FLASH_BASE: u32 = 0x0800_0000;

/// One copy's record areas, as stored.
pub struct Image {
    pub hostkey: [u8; HOSTKEY_RECORD_LEN],
    pub settings: [u8; RECORD_MAX],
}

impl Image {
    pub const fn blank() -> Self {
        Self { hostkey: [0xFF; HOSTKEY_RECORD_LEN], settings: [0xFF; RECORD_MAX] }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        self.hostkey.zeroize();
        self.settings.zeroize();
    }
}

/// A word of the configuration sectors fails its ECC check.
#[derive(Debug, defmt::Format)]
pub struct EccError;

/// Clear the error flags of flash bank 2.
///
/// On the H7 they are cleared through FLASH_CCR, not by writing FLASH_SR
/// (which is what embassy-stm32 0.6 does, without effect). A flag left
/// set makes embassy report the next erase or program as failed even
/// when it worked: a save would erase the sector and then stop before
/// writing anything back.
fn clear_errors() {
    pac::FLASH.bank(1).ccr().write(|w| {
        w.set_clr_eop(true);
        w.set_clr_wrperr(true);
        w.set_clr_pgserr(true);
        w.set_clr_strberr(true);
        w.set_clr_incerr(true);
        w.set_clr_operr(true);
        w.set_clr_rdperr(true);
        w.set_clr_rdserr(true);
        w.set_clr_sneccerr(true);
        w.set_clr_dbeccerr(true);
        w.set_clr_crcend(true);
        w.set_clr_crcrderr(true);
    });
}

/// Read from the configuration sectors without crashing on a damaged
/// flash word.
///
/// A power loss during erase or program can leave 256-bit words with a
/// double-bit ECC error; reading one raises a bus fault (a HardFault on
/// every boot, since the sectors are read first thing). Here the loads run
/// with FAULTMASK set and SCB.CCR.BFHFNMIGN on, which makes the core
/// ignore data bus faults; the flash controller's DBECCERR flag then tells
/// whether the data is good. Corrected single-bit errors are harmless.
fn read(offset: u32, buf: &mut [u8]) -> Result<(), EccError> {
    const BFHFNMIGN: u32 = 1 << 8;
    clear_errors();
    let base = (FLASH_BASE + offset) as *const u8;
    // SAFETY: the range is inside the configuration sectors; SCB is only
    // changed for the duration of the copy, with all exceptions and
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
    let bad = pac::FLASH.bank(1).sr().read().dbeccerr();
    clear_errors();
    if bad {
        buf.fill(0xFF);
        return Err(EccError);
    }
    Ok(())
}

/// Read one copy. None if a word could not be read.
fn read_slot(i: usize, img: &mut Image, commit: &mut [u8; COMMIT_LEN]) -> Option<()> {
    let base = SECTORS[i];
    let a = read(base, &mut img.hostkey);
    let b = read(base + SETTINGS_OFFSET, &mut img.settings);
    let c = read(base + COMMIT_OFFSET, commit);
    if a.is_err() || b.is_err() || c.is_err() {
        warn!("config sector {}: flash ECC error", i);
        return None;
    }
    Some(())
}

fn classify(i: usize, img: &Image, commit: &[u8; COMMIT_LEN], readable: bool) -> Slot {
    if !readable {
        return Slot::Damaged;
    }
    if let Some(seq) = commit_seq(commit, &img.hostkey, &img.settings) {
        return Slot::Valid(seq);
    }
    if is_blank(commit) && is_blank(&img.hostkey) && is_blank(&img.settings) {
        return Slot::Blank;
    }
    // Earlier firmware: one sector (7), no commit record.
    if i == 1
        && is_blank(commit)
        && crate::hostkey::parse(&img.hostkey).is_some()
        && decode_record(&img.settings).is_ok()
    {
        info!("config sector {}: single-copy layout of earlier firmware", i);
        return Slot::Valid(0);
    }
    Slot::Damaged
}

// Returned once at boot: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
pub enum Boot {
    /// Both sectors erased: a new board.
    New,
    /// The newest complete copy.
    Found(Image),
    /// No complete copy. The host key records of both sectors, as far as
    /// they could be read (the caller checks them).
    Damaged([[u8; HOSTKEY_RECORD_LEN]; 2]),
}

/// Find the configuration at boot. Also returns the writer, which knows
/// which sector to overwrite next.
pub fn scan(flash: Flash<'static, Blocking>) -> (Boot, Writer) {
    let mut imgs = [Image::blank(), Image::blank()];
    let mut slots = [Slot::Blank; 2];
    for (i, img) in imgs.iter_mut().enumerate() {
        let mut commit = [0xFF; COMMIT_LEN];
        let readable = read_slot(i, img, &mut commit).is_some();
        slots[i] = classify(i, img, &commit, readable);
        info!("config sector {}: {:?}", i, defmt::Debug2Format(&slots[i]));
    }
    let mut writer = Writer { flash, active: None, seq: 0 };
    let boot = match choose(slots) {
        Choice::FirstBoot => Boot::New,
        Choice::Use(i) => {
            if let Slot::Valid(seq) = slots[i] {
                writer.active = Some(i);
                writer.seq = seq;
            }
            let [a, b] = imgs;
            Boot::Found(if i == 0 { a } else { b })
        }
        Choice::Damaged => Boot::Damaged([imgs[0].hostkey, imgs[1].hostkey]),
    };
    (boot, writer)
}

#[derive(Debug, defmt::Format)]
pub enum SaveError {
    Flash(Error),
    /// Read back differently from what was written.
    Verify,
}

/// Writes new copies, always over the older (or unusable) sector.
pub struct Writer {
    flash: Flash<'static, Blocking>,
    /// Sector holding the copy in use; None if there is none.
    active: Option<usize>,
    seq: u32,
}

impl Writer {
    /// There is a complete copy in flash.
    pub fn has_copy(&self) -> bool {
        self.active.is_some()
    }

    /// Store a complete copy. `settings_len`: the programmed part of
    /// `img.settings` (the rest must be 0xFF). On error the copy in use
    /// is untouched.
    pub fn save(&mut self, img: &Image, settings_len: usize) -> Result<(), SaveError> {
        let target = self.active.map_or(0, |a| 1 - a);
        let seq = self.seq.wrapping_add(1);
        let base = SECTORS[target];
        let commit = commit_record(seq, &img.hostkey, &img.settings);

        // The erase stops everything for 1-2 s: have the full period for it.
        crate::watchdog::pet();
        clear_errors();
        let r = (|| {
            self.flash.blocking_erase(base, base + SECTOR_SIZE)?;
            self.flash.blocking_write(base, &img.hostkey)?;
            if settings_len > 0 {
                self.flash.blocking_write(base + SETTINGS_OFFSET, &img.settings[..settings_len])?;
            }
            // Last: only now does this copy count.
            self.flash.blocking_write(base + COMMIT_OFFSET, &commit)
        })();
        clear_errors();
        r.map_err(|e| {
            warn!("config sector {}: write failed: {:?}", target, e);
            SaveError::Flash(e)
        })?;

        let mut check = Image::blank();
        let mut c = [0u8; COMMIT_LEN];
        let ok = read_slot(target, &mut check, &mut c).is_some()
            && commit_seq(&c, &check.hostkey, &check.settings) == Some(seq)
            && check.hostkey == img.hostkey
            && check.settings == img.settings;
        if !ok {
            warn!("config sector {}: verify after write failed", target);
            return Err(SaveError::Verify);
        }
        self.active = Some(target);
        self.seq = seq;
        Ok(())
    }
}
