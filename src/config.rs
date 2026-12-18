//! Persistent settings in the config flash sector (see memory.x).
//!
//! Sector layout (bank 2, sector 7, 128 KiB at 0x081E_0000):
//!   0x000  host key record (64 B, src/hostkey.rs)
//!   0x400  settings record (this file):
//!          magic `SSHC` | version u32 | payload len u32 | SHA-256(payload)[..8] | payload
//!
//! Flash can only be erased per sector, so `save()` re-reads the host key
//! record, erases the sector and writes both records back. An interrupted
//! save (power loss during the ~1-2 s erase) loses both; the board then
//! boots with a new host key and default settings.

use core::net::Ipv4Addr;

use crate::netcfg::{HOSTNAME_MAX, StaticIp, validate_hostname};

fn default_hostname() -> String<HOSTNAME_MAX> {
    String::try_from(crate::ctx::DEFAULT_HOSTNAME).unwrap_or_default()
}
use core::cell::RefCell;

use defmt::{info, warn};
use embassy_stm32::flash::{Blocking, Flash};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use heapless::{String, Vec};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::hostkey::CONFIG_OFFSET;

const HOSTKEY_RECORD_LEN: usize = 64;
const SETTINGS_OFFSET: u32 = CONFIG_OFFSET + 0x400;
const SECTOR_SIZE: u32 = 128 * 1024;
const MAGIC: [u8; 4] = *b"SSHC";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 4 + 4 + 4 + 8;
const RECORD_MAX: usize = 2048;

pub const MAX_AUTH_KEYS: usize = 8;
pub const MAX_KNOWN_HOSTS: usize = 8;
pub const COMMENT_MAX: usize = 32;
pub const HOST_MAX: usize = 64;
pub const PASSWORD_MAX: usize = 64;

/// PBKDF2-HMAC-SHA256 iterations (~0.1 s on the Cortex-M7 @ 400 MHz).
const PBKDF2_ITERATIONS: u32 = 10_000;

#[derive(Clone)]
pub struct PwHash {
    pub salt: [u8; 16],
    pub iterations: u32,
    pub hash: [u8; 32],
}

#[derive(Clone)]
pub struct AuthKey {
    pub key: [u8; 32],
    pub comment: String<COMMENT_MAX>,
}

#[derive(Clone)]
pub struct KnownHost {
    pub host: String<HOST_MAX>,
    pub port: u16,
    pub key: [u8; 32],
}

#[derive(Clone)]
pub struct Settings {
    /// None: use the password compiled in with SSH_PASSWORD.
    pub password: Option<PwHash>,
    /// Allow password logins on the SSH server.
    pub password_auth: bool,
    /// Seed of the board's own ed25519 key used by the `ssh` client.
    pub client_seed: [u8; 32],
    pub auth_keys: Vec<AuthKey, MAX_AUTH_KEYS>,
    pub known_hosts: Vec<KnownHost, MAX_KNOWN_HOSTS>,
    /// Local keyboard layout: true = JIS (Japanese), false = US.
    pub kbd_jis: bool,
    /// Static IPv4 configuration; None = DHCP.
    pub ip: Option<StaticIp>,
    /// Board hostname (prompt, DHCP option 12, key comments).
    pub hostname: String<HOSTNAME_MAX>,
    /// SNTP client on/off and server (hostname or IPv4 address).
    pub ntp_enabled: bool,
    pub ntp_server: String<HOST_MAX>,
    /// Local time offset from UTC in minutes (display only).
    pub tz_min: i16,
}

pub const DEFAULT_NTP_SERVER: &str = "pool.ntp.org";
pub const DEFAULT_TZ_MIN: i16 = 9 * 60; // JST

impl Settings {
    fn new_default() -> Self {
        let mut client_seed = [0u8; 32];
        crate::rng::fill(&mut client_seed);
        Self {
            password: None,
            password_auth: true,
            client_seed,
            auth_keys: Vec::new(),
            known_hosts: Vec::new(),
            kbd_jis: true,
            ip: None,
            hostname: default_hostname(),
            ntp_enabled: true,
            ntp_server: String::try_from(DEFAULT_NTP_SERVER).unwrap_or_default(),
            tz_min: DEFAULT_TZ_MIN,
        }
    }

    pub fn client_key(&self) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&self.client_seed)
    }

    pub fn is_authorized(&self, key: &[u8; 32]) -> bool {
        // Constant time per entry; the number of entries is not secret.
        self.auth_keys.iter().fold(false, |acc, k| acc | bool::from(k.key.ct_eq(key)))
    }

    pub fn known_host(&self, host: &str, port: u16) -> Option<&KnownHost> {
        self.known_hosts.iter().find(|h| h.port == port && h.host.eq_ignore_ascii_case(host))
    }
}

// ---------------------------------------------------------------- password

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut h = Sha256::new();
    h.update(ipad);
    for p in parts {
        h.update(p);
    }
    let inner = h.finalize();
    let mut h = Sha256::new();
    h.update(opad);
    h.update(inner);
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    k.zeroize();
    ipad.zeroize();
    opad.zeroize();
    out
}

/// PBKDF2-HMAC-SHA256 with a single 32-byte output block.
fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut u = hmac_sha256(password, &[salt, &1u32.to_be_bytes()]);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &[&u]);
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= x;
        }
    }
    u.zeroize();
    out
}

impl PwHash {
    pub fn new(password: &str) -> Self {
        let mut salt = [0u8; 16];
        crate::rng::fill(&mut salt);
        let hash = pbkdf2(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
        Self { salt, iterations: PBKDF2_ITERATIONS, hash }
    }

    pub fn verify(&self, password: &str) -> bool {
        let mut h = pbkdf2(password.as_bytes(), &self.salt, self.iterations);
        let ok = h.ct_eq(&self.hash).into();
        h.zeroize();
        ok
    }
}

// ----------------------------------------------------------- serialization

struct W<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl W<'_> {
    fn put(&mut self, b: &[u8]) -> Option<()> {
        self.buf.get_mut(self.pos..self.pos + b.len())?.copy_from_slice(b);
        self.pos += b.len();
        Some(())
    }
    fn u8(&mut self, v: u8) -> Option<()> {
        self.put(&[v])
    }
    fn str(&mut self, s: &str) -> Option<()> {
        self.u8(s.len() as u8)?;
        self.put(s.as_bytes())
    }
}

struct R<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.buf.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(s)
    }
    fn arr<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn str<const N: usize>(&mut self) -> Option<String<N>> {
        let n = self.u8()? as usize;
        let s = core::str::from_utf8(self.take(n)?).ok()?;
        String::try_from(s).ok()
    }
}

fn encode_payload(s: &Settings, buf: &mut [u8]) -> Option<usize> {
    let mut w = W { buf, pos: 0 };
    let flags = u8::from(s.password.is_some()) | (u8::from(s.password_auth) << 1);
    w.u8(flags)?;
    let pw = s.password.clone().unwrap_or(PwHash { salt: [0; 16], iterations: 0, hash: [0; 32] });
    w.put(&pw.salt)?;
    w.put(&pw.iterations.to_le_bytes())?;
    w.put(&pw.hash)?;
    w.put(&s.client_seed)?;
    w.u8(s.auth_keys.len() as u8)?;
    for k in &s.auth_keys {
        w.put(&k.key)?;
        w.str(&k.comment)?;
    }
    w.u8(s.known_hosts.len() as u8)?;
    for h in &s.known_hosts {
        w.str(&h.host)?;
        w.put(&h.port.to_le_bytes())?;
        w.put(&h.key)?;
    }
    w.u8(u8::from(s.kbd_jis))?;
    match &s.ip {
        None => w.u8(0)?,
        Some(ip) => {
            w.u8(1)?;
            w.put(&ip.addr.octets())?;
            w.u8(ip.prefix)?;
            w.u8(u8::from(ip.gateway.is_some()))?;
            w.put(&ip.gateway.unwrap_or(Ipv4Addr::UNSPECIFIED).octets())?;
            w.u8(ip.dns.len() as u8)?;
            for d in &ip.dns {
                w.put(&d.octets())?;
            }
        }
    }
    w.str(&s.hostname)?;
    w.u8(u8::from(s.ntp_enabled))?;
    w.str(&s.ntp_server)?;
    w.put(&s.tz_min.to_le_bytes())?;
    Some(w.pos)
}

fn decode_payload(buf: &[u8]) -> Option<Settings> {
    let mut r = R { buf, pos: 0 };
    let flags = r.u8()?;
    let salt = r.arr::<16>()?;
    let iterations = u32::from_le_bytes(r.arr::<4>()?);
    let hash = r.arr::<32>()?;
    let client_seed = r.arr::<32>()?;
    let mut auth_keys = Vec::new();
    for _ in 0..r.u8()? {
        let key = r.arr::<32>()?;
        let comment = r.str::<COMMENT_MAX>()?;
        auth_keys.push(AuthKey { key, comment }).ok()?;
    }
    let mut known_hosts = Vec::new();
    for _ in 0..r.u8()? {
        let host = r.str::<HOST_MAX>()?;
        let port = u16::from_le_bytes(r.arr::<2>()?);
        let key = r.arr::<32>()?;
        known_hosts.push(KnownHost { host, port, key }).ok()?;
    }
    // Fields appended after the first release: absent in older records.
    let kbd_jis = r.u8().map_or(true, |v| v != 0);
    let ip = match r.u8() {
        Some(1) => {
            let addr = Ipv4Addr::from(r.arr::<4>()?);
            let prefix = r.u8()?;
            let has_gw = r.u8()? != 0;
            let gw = Ipv4Addr::from(r.arr::<4>()?);
            let mut dns = Vec::new();
            for _ in 0..r.u8()? {
                dns.push(Ipv4Addr::from(r.arr::<4>()?)).ok()?;
            }
            Some(StaticIp { addr, prefix, gateway: has_gw.then_some(gw), dns })
        }
        _ => None,
    };
    let hostname = r
        .str::<HOSTNAME_MAX>()
        .filter(|h| validate_hostname(h).is_ok())
        .unwrap_or_else(default_hostname);
    let ntp_enabled = r.u8().map_or(true, |v| v != 0);
    let ntp_server = r
        .str::<HOST_MAX>()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| String::try_from(DEFAULT_NTP_SERVER).unwrap_or_default());
    let tz_min = r
        .arr::<2>()
        .map(i16::from_le_bytes)
        .filter(|m| (-720..=840).contains(m))
        .unwrap_or(DEFAULT_TZ_MIN);
    Some(Settings {
        password: (flags & 1 != 0).then_some(PwHash { salt, iterations, hash }),
        password_auth: flags & 2 != 0,
        client_seed,
        auth_keys,
        known_hosts,
        kbd_jis,
        ip,
        hostname,
        ntp_enabled,
        ntp_server,
        tz_min,
    })
}

fn checksum(payload: &[u8]) -> [u8; 8] {
    let d = Sha256::digest(payload);
    let mut c = [0u8; 8];
    c.copy_from_slice(&d[..8]);
    c
}

fn read_settings(flash: &mut Flash<'_, Blocking>) -> Option<Settings> {
    let mut rec = [0u8; RECORD_MAX];
    flash.blocking_read(SETTINGS_OFFSET, &mut rec).ok()?;
    let result = (|| {
        if rec[0..4] != MAGIC || rec[4..8] != VERSION.to_le_bytes() {
            return None;
        }
        let len = u32::from_le_bytes(rec[8..12].try_into().ok()?) as usize;
        let payload = rec.get(HEADER_LEN..HEADER_LEN + len)?;
        if rec[12..20] != checksum(payload) {
            warn!("settings checksum mismatch");
            return None;
        }
        decode_payload(payload)
    })();
    rec.zeroize();
    result
}

#[derive(Debug, defmt::Format)]
pub enum SaveError {
    TooLarge,
    Flash,
}

fn write_settings(flash: &mut Flash<'_, Blocking>, s: &Settings) -> Result<(), SaveError> {
    let mut rec = [0xFFu8; RECORD_MAX];
    let len = encode_payload(s, &mut rec[HEADER_LEN..]).ok_or(SaveError::TooLarge)?;
    let sum = checksum(&rec[HEADER_LEN..HEADER_LEN + len]);
    rec[0..4].copy_from_slice(&MAGIC);
    rec[4..8].copy_from_slice(&VERSION.to_le_bytes());
    rec[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    rec[12..20].copy_from_slice(&sum);
    // Flash is programmed in 32-byte words.
    let total = (HEADER_LEN + len).div_ceil(32) * 32;

    // Keep the host key record across the sector erase.
    let mut hostkey = [0u8; HOSTKEY_RECORD_LEN];
    let r = (|| {
        flash.blocking_read(CONFIG_OFFSET, &mut hostkey)?;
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
    flash: Mutex<CriticalSectionRawMutex, Flash<'static, Blocking>>,
}

impl Store {
    /// Load settings (creating defaults on first boot). Call after the host key
    /// has been loaded, so a first-boot save keeps it.
    pub fn load(mut flash: Flash<'static, Blocking>) -> Self {
        let settings = match read_settings(&mut flash) {
            Some(s) => {
                info!("settings loaded ({} authorized keys, {} known hosts)", s.auth_keys.len(), s.known_hosts.len());
                s
            }
            None => {
                info!("no settings in flash, creating defaults");
                let s = Settings::new_default();
                if let Err(e) = write_settings(&mut flash, &s) {
                    warn!("could not save default settings: {:?}", e);
                }
                s
            }
        };
        Self { settings: CriticalSectionMutex::new(RefCell::new(settings)), flash: Mutex::new(flash) }
    }

    /// Read access to the current settings.
    pub fn with<R>(&self, f: impl FnOnce(&Settings) -> R) -> R {
        self.settings.lock(|s| f(&s.borrow()))
    }

    /// Modify the settings and write them to flash. Blocks the executor for
    /// the sector erase (~1-2 s); only used for rare, explicit changes.
    ///
    /// The closure returns `Err` to abort without saving.
    pub async fn update<R, E>(&self, f: impl FnOnce(&mut Settings) -> Result<R, E>) -> Result<Result<R, E>, SaveError> {
        let mut flash = self.flash.lock().await;
        let (result, snapshot) = self.settings.lock(|s| {
            let mut s = s.borrow_mut();
            let r = f(&mut s);
            let snap = r.is_ok().then(|| s.clone());
            (r, snap)
        });
        if let Some(snapshot) = snapshot {
            write_settings(&mut flash, &snapshot)?;
        }
        Ok(result)
    }
}
