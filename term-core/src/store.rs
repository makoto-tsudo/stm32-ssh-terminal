//! Two-copy layout of the persistent configuration.
//!
//! Two flash sectors hold a complete copy each: host key record at 0,
//! settings record at `SETTINGS_OFFSET`, and a commit record at
//! `COMMIT_OFFSET`, written last. A save erases and rewrites only the
//! older copy, with the next sequence number, so a power loss during a
//! save always leaves the previous copy intact.
//!
//! Commit record (32 bytes, one flash word):
//!
//! | off | len | field                                                |
//! |-----|-----|------------------------------------------------------|
//! | 0   | 4   | magic `SSHS`                                         |
//! | 4   | 4   | sequence number (LE u32)                             |
//! | 8   | 24  | SHA-256(magic, seq, host key area, settings area)[..24] |

use sha2::{Digest, Sha256};

use crate::settings::{RECORD_MAX, SETTINGS_OFFSET};

/// Commit record offset within a sector (right after the settings area).
pub const COMMIT_OFFSET: u32 = SETTINGS_OFFSET + RECORD_MAX as u32;
pub const COMMIT_LEN: usize = 32;
const MAGIC: [u8; 4] = *b"SSHS";

fn digest(seq: u32, hostkey: &[u8], settings: &[u8]) -> [u8; 24] {
    let mut h = Sha256::new();
    h.update(MAGIC);
    h.update(seq.to_le_bytes());
    h.update(hostkey);
    h.update(settings);
    let d = h.finalize();
    let mut out = [0u8; 24];
    out.copy_from_slice(&d[..24]);
    out
}

/// Commit record for a copy with these record areas (as they will read
/// back from flash: unwritten bytes are 0xFF).
pub fn commit_record(seq: u32, hostkey: &[u8], settings: &[u8]) -> [u8; COMMIT_LEN] {
    let mut r = [0u8; COMMIT_LEN];
    r[0..4].copy_from_slice(&MAGIC);
    r[4..8].copy_from_slice(&seq.to_le_bytes());
    r[8..32].copy_from_slice(&digest(seq, hostkey, settings));
    r
}

/// The sequence number if `rec` commits exactly these record areas.
pub fn commit_seq(rec: &[u8; COMMIT_LEN], hostkey: &[u8], settings: &[u8]) -> Option<u32> {
    if rec[0..4] != MAGIC {
        return None;
    }
    let seq = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]);
    (rec[8..32] == digest(seq, hostkey, settings)).then_some(seq)
}

/// Erased flash.
pub fn is_blank(b: &[u8]) -> bool {
    b.iter().all(|&x| x == 0xFF)
}

/// What one sector holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    /// Erased: never written.
    Blank,
    /// A complete copy with this sequence number.
    Valid(u32),
    /// Written, but not a complete copy (interrupted save, flash damage).
    Damaged,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// Both sectors erased: a new board.
    FirstBoot,
    /// Use this sector (the newest complete copy).
    Use(usize),
    /// No complete copy, but something was written: not a new board.
    Damaged,
}

/// `a` was saved after `b` (sequence numbers may wrap).
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

pub fn choose(slots: [Slot; 2]) -> Choice {
    match slots {
        [Slot::Valid(a), Slot::Valid(b)] => Choice::Use(if newer(b, a) { 1 } else { 0 }),
        [Slot::Valid(_), _] => Choice::Use(0),
        [_, Slot::Valid(_)] => Choice::Use(1),
        [Slot::Blank, Slot::Blank] => Choice::FirstBoot,
        _ => Choice::Damaged,
    }
}
