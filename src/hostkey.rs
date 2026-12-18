//! SSH host key (ed25519): record format and fingerprint.
//!
//! The record is stored at the start of each configuration copy (see
//! src/storage.rs and src/config.rs, which loads it at boot).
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

use heapless::String;
use sha2::{Digest, Sha256};
use sunset::SignKey;
use zeroize::Zeroize;

const MAGIC: [u8; 4] = *b"SSHK";
const VERSION: u32 = 1;
pub const RECORD_LEN: usize = term_core::settings::HOSTKEY_RECORD_LEN;

pub type Fingerprint = String<64>;

pub struct HostKey {
    pub key: SignKey,
    pub fingerprint: Fingerprint,
}

impl HostKey {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let signing = ed25519_dalek::SigningKey::from_bytes(seed);
        let fingerprint = fingerprint(&signing.verifying_key().to_bytes());
        Self { key: SignKey::Ed25519(signing), fingerprint }
    }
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

/// The seed in a host key record, if the record is valid.
pub fn parse(rec: &[u8; RECORD_LEN]) -> Option<[u8; 32]> {
    if rec[0..4] != MAGIC || rec[4..8] != VERSION.to_le_bytes() {
        return None;
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&rec[8..40]);
    if rec[40..48] != checksum(&seed) {
        seed.zeroize();
        return None;
    }
    Some(seed)
}

pub fn record(seed: &[u8; 32]) -> [u8; RECORD_LEN] {
    let mut rec = [0xFFu8; RECORD_LEN];
    rec[0..4].copy_from_slice(&MAGIC);
    rec[4..8].copy_from_slice(&VERSION.to_le_bytes());
    rec[8..40].copy_from_slice(seed);
    rec[40..48].copy_from_slice(&checksum(seed));
    rec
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
