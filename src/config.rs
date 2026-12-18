//! Persistent settings in the config flash sector (see memory.x).
//!
//! The settings types and record format are in `term_core::settings`; this
//! file only reads and writes the record.
//!
//! Flash can only be erased per sector, so a save re-reads the host key
//! record, erases the sector and writes both records back (src/hostkey.rs
//! does the same in the other direction). An interrupted save (power loss
//! during the ~1-2 s erase) loses both; the board then boots with a new
//! host key.
//!
//! Damaged settings (bad checksum, undecodable, unreadable flash) do not
//! fall back to factory settings as such: those would re-enable password
//! login with the build-time password on a board whose owner had turned
//! it off. Instead the board runs with defaults *with SSH password login
//! off*, writes nothing, and says so (`auth`, boot log). The console and
//! public keys added again then get it back in shape.

use core::cell::RefCell;
use core::convert::Infallible;

use defmt::{info, warn};
use embassy_stm32::flash::{Blocking, Flash};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use zeroize::Zeroize;

pub use term_core::settings::{
    AuthKey, COMMENT_MAX, HOST_MAX, KnownHost, MAX_AUTH_KEYS, PASSWORD_MAX, PASSWORD_MIN, PwHash, Settings,
};
use term_core::settings::{HOSTKEY_RECORD_LEN, RECORD_MAX, RecordError, SECTOR_SIZE, decode_record, encode_record};

use crate::hostkey::{CONFIG_OFFSET, read_config};

const SETTINGS_OFFSET: u32 = CONFIG_OFFSET + term_core::settings::SETTINGS_OFFSET;

/// Factory settings with a fresh client key.
fn new_default() -> Settings {
    Settings::new_default(crate::rng::bytes())
}

/// Hash a new password with a random salt (~0.1 s).
pub fn hash_password(password: &str) -> PwHash {
    PwHash::with_salt(password, crate::rng::bytes())
}

/// The board's own ed25519 key used by the `ssh` client.
pub fn client_key(s: &Settings) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&s.client_seed)
}

// Only ever a short-lived local value: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
enum Loaded {
    Ok(Settings),
    /// Never written (erased flash): first boot.
    Missing,
    /// Present but unusable.
    Damaged,
}

fn read_settings() -> Loaded {
    let mut rec = [0u8; RECORD_MAX];
    if read_config(SETTINGS_OFFSET, &mut rec).is_err() {
        warn!("settings record unreadable (flash ECC error)");
        return Loaded::Damaged;
    }
    let result = decode_record(&rec);
    rec.zeroize();
    match result {
        Ok(s) => Loaded::Ok(s),
        Err(RecordError::Missing) => Loaded::Missing,
        Err(e) => {
            warn!("settings record unusable: {:?}", defmt::Debug2Format(&e));
            Loaded::Damaged
        }
    }
}

#[derive(Debug, defmt::Format)]
pub enum SaveError {
    TooLarge,
    Flash,
}

fn write_settings(flash: &mut Flash<'_, Blocking>, s: &Settings) -> Result<(), SaveError> {
    let mut rec = [0xFFu8; RECORD_MAX];
    let Some(total) = encode_record(s, &mut rec) else {
        rec.zeroize();
        return Err(SaveError::TooLarge);
    };

    // Keep the host key record across the sector erase.
    let mut hostkey = [0u8; HOSTKEY_RECORD_LEN];
    // An unreadable host key record is not kept: a new key is made at the
    // next boot, as for any invalid record.
    let _ = read_config(CONFIG_OFFSET, &mut hostkey);
    let r = (|| {
        flash.blocking_erase(CONFIG_OFFSET, CONFIG_OFFSET + SECTOR_SIZE)?;
        if hostkey.iter().any(|&b| b != 0xFF) {
            flash.blocking_write(CONFIG_OFFSET, &hostkey)?;
        }
        flash.blocking_write(SETTINGS_OFFSET, &rec[..total])
    })();
    hostkey.zeroize();
    rec.zeroize();
    r.map_err(|e| {
        warn!("settings write failed: {:?}", e);
        SaveError::Flash
    })
}

// ------------------------------------------------------------------- store

pub struct Store {
    settings: CriticalSectionMutex<RefCell<Settings>>,
    /// Settings in flash were damaged; running on safe defaults (see the
    /// module documentation) until the next successful save.
    damaged: core::sync::atomic::AtomicBool,
    flash: Mutex<CriticalSectionRawMutex, Flash<'static, Blocking>>,
}

impl Store {
    /// Load settings (creating defaults on first boot). Call after the host key
    /// has been loaded, so a first-boot save keeps it. `lost`: the host key
    /// code had to discard an unreadable settings record.
    pub fn load(mut flash: Flash<'static, Blocking>, lost: bool) -> Self {
        let mut damaged = false;
        let loaded = match read_settings() {
            Loaded::Missing if lost => Loaded::Damaged,
            l => l,
        };
        let settings = match loaded {
            Loaded::Ok(s) => {
                info!("settings loaded ({} authorized keys, {} known hosts)", s.auth_keys.len(), s.known_hosts.len());
                s
            }
            Loaded::Damaged => {
                warn!("settings damaged: running on defaults with SSH password login OFF (nothing written)");
                damaged = true;
                let mut s = new_default();
                s.password_auth = false;
                s
            }
            Loaded::Missing => {
                info!("no settings in flash, creating defaults");
                let s = new_default();
                if let Err(e) = write_settings(&mut flash, &s) {
                    warn!("could not save default settings: {:?}", e);
                }
                s
            }
        };
        Self {
            settings: CriticalSectionMutex::new(RefCell::new(settings)),
            damaged: core::sync::atomic::AtomicBool::new(damaged),
            flash: Mutex::new(flash),
        }
    }

    /// Running on safe defaults because the stored settings were damaged.
    pub fn damaged(&self) -> bool {
        self.damaged.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Read access to the current settings.
    pub fn with<R>(&self, f: impl FnOnce(&Settings) -> R) -> R {
        self.settings.lock(|s| f(&s.borrow()))
    }

    /// Modify the settings and write them to flash. Blocks the executor for
    /// the sector erase (~1-2 s); only used for rare, explicit changes.
    ///
    /// The closure returns `Err` to abort without saving. The change takes
    /// effect only once it is in flash: if the write fails, the running
    /// settings stay as they were.
    pub async fn update<R, E>(&self, f: impl FnOnce(&mut Settings) -> Result<R, E>) -> Result<Result<R, E>, SaveError> {
        // Held across the write, so no other update can slip in between
        // the copy below and the commit.
        let mut flash = self.flash.lock().await;
        let mut new = self.with(Settings::clone);
        let result = f(&mut new);
        if result.is_ok() {
            write_settings(&mut flash, &new)?;
            self.settings.lock(|s| *s.borrow_mut() = new);
            self.damaged.store(false, core::sync::atomic::Ordering::Relaxed);
        }
        Ok(result)
    }

    /// `update` for changes that cannot be refused.
    pub async fn set(&self, f: impl FnOnce(&mut Settings)) -> Result<(), SaveError> {
        self.update(|s| {
            f(s);
            Ok::<_, Infallible>(())
        })
        .await
        .map(|_| ())
    }
}
