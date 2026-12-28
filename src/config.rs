//! Persistent settings and the SSH host key.
//!
//! The settings types and record format are in `term_core::settings`;
//! src/storage.rs keeps two complete copies (host key + settings) in two
//! flash sectors and overwrites only the older one on each save, so a
//! power loss during a save (~1-2 s of sector erase) falls back to the
//! previous copy.
//!
//! If neither copy is complete (flash damage) and the sectors are not
//! simply erased, the board does not fall back to factory settings as
//! such: those would re-enable password login with the build-time
//! password on a board whose owner had turned it off. Instead it runs with
//! defaults *with SSH password login off*, writes nothing until the next
//! change, and says so (`auth`, boot log). The console and public keys
//! added again then get it back in shape.

use core::cell::RefCell;
use core::convert::Infallible;
use core::sync::atomic::{AtomicBool, Ordering};

use defmt::{info, warn};
use embassy_stm32::flash::{Blocking, Flash};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::Timer;
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

pub use term_core::settings::{
    AuthKey, COMMENT_MAX, HOST_MAX, KnownHost, MAX_AUTH_KEYS, PASSWORD_MAX, PASSWORD_MIN, PwHash, Settings,
};
use term_core::settings::{HOSTKEY_RECORD_LEN, decode_record, encode_record};

use crate::hostkey::{self, HostKey};
use crate::storage::{self, Boot, Image, Writer};

/// Hash a new password with a random salt (~0.1 s).
pub fn hash_password(password: &str) -> PwHash {
    PwHash::with_salt(password, crate::rng::bytes())
}

/// The board's own ed25519 key used by the `ssh` client.
pub fn client_key(s: &Settings) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&s.client_seed)
}

/// Client key seed for the damaged case: derived from the host key, so
/// it stays the same across reboots as long as the host key does.
fn derived_client_seed(host_seed: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"stm32-ssh-terminal client key");
    h.update(host_seed);
    h.finalize().into()
}

#[derive(Debug, defmt::Format)]
pub enum SaveError {
    TooLarge,
    Flash,
}

struct Persist {
    writer: Writer,
    /// Host key record in use (written into every new copy).
    hostkey: [u8; HOSTKEY_RECORD_LEN],
}

impl Persist {
    fn save(&mut self, s: &Settings) -> Result<(), SaveError> {
        let mut img = Image::blank();
        img.hostkey = self.hostkey;
        let len = encode_record(s, &mut img.settings).ok_or(SaveError::TooLarge)?;
        self.writer.save(&img, len).map_err(|_| SaveError::Flash)
    }
}

pub struct Store {
    settings: CriticalSectionMutex<RefCell<Settings>>,
    /// No complete copy was found; running on safe defaults (see the
    /// module documentation) until the next successful save.
    damaged: AtomicBool,
    persist: Mutex<CriticalSectionRawMutex, Persist>,
}

impl Store {
    /// Load the host key and settings at boot (creating both on a new
    /// board).
    pub fn open(flash: Flash<'static, Blocking>) -> (Self, HostKey) {
        let (boot, writer) = storage::scan(flash);
        let mut damaged = false;
        let mut save_now = false;
        let (mut seed, mut settings) = match boot {
            Boot::New => {
                info!("no configuration in flash: new host key and default settings");
                save_now = true;
                (crate::rng::bytes(), Settings::new_default(crate::rng::bytes()))
            }
            Boot::Found(img) => match (hostkey::parse(&img.hostkey), decode_record(&img.settings)) {
                (Some(seed), Ok(s)) => {
                    info!("settings loaded ({} authorized keys, {} known hosts)", s.auth_keys.len(), s.known_hosts.len());
                    (seed, s)
                }
                // A complete copy this firmware cannot read (other version).
                (seed, r) => {
                    warn!("stored configuration not understood: {:?}", defmt::Debug2Format(&r.err()));
                    damaged = true;
                    (seed.unwrap_or_else(crate::rng::bytes), Settings::new_default([0; 32]))
                }
            },
            Boot::Damaged(mut records) => {
                damaged = true;
                let seed = records.iter().find_map(hostkey::parse);
                records.zeroize();
                if seed.is_none() {
                    warn!("no readable host key: using a temporary one until the next save");
                }
                (seed.unwrap_or_else(crate::rng::bytes), Settings::new_default([0; 32]))
            }
        };
        if damaged {
            warn!("configuration damaged: running on defaults with SSH password login OFF (nothing written)");
            settings.password_auth = false;
            settings.client_seed = derived_client_seed(&seed);
        }

        let mut persist = Persist { writer, hostkey: hostkey::record(&seed) };
        if save_now && let Err(e) = persist.save(&settings) {
            warn!("could not save the new configuration: {:?}", e);
        }
        let key = HostKey::from_seed(&seed);
        seed.zeroize();
        let store = Self {
            settings: CriticalSectionMutex::new(RefCell::new(settings)),
            damaged: AtomicBool::new(damaged),
            persist: Mutex::new(persist),
        };
        (store, key)
    }

    /// Running on safe defaults because the stored configuration was damaged.
    pub fn damaged(&self) -> bool {
        self.damaged.load(Ordering::Relaxed)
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
        let mut persist = self.persist.lock().await;
        let mut new = self.with(Settings::clone);
        let result = f(&mut new);
        if result.is_ok() {
            let no_copy = !persist.writer.has_copy();
            persist.save(&new)?;
            if no_copy {
                // The other sector could not be read. Should it be readable
                // again at the next boot, its old settings might win (we do
                // not know its sequence number): write over it as well. Not
                // waiting in between: the caller may be dropped there.
                if let Err(e) = persist.save(&new) {
                    warn!("could not write the second copy of the configuration: {:?}", e);
                }
            }
            self.settings.lock(|s| *s.borrow_mut() = new);
            self.damaged.store(false, Ordering::Relaxed);
        }
        Ok(result)
    }

    /// Save the current settings once more, over the previous copy, which
    /// still holds what the last change replaced (an old password's hash).
    pub async fn overwrite_old_copy(&self) -> Result<(), SaveError> {
        // Let the other tasks catch up after the first save.
        Timer::after_millis(50).await;
        let mut persist = self.persist.lock().await;
        let current = self.with(Settings::clone);
        persist.save(&current)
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
