//! Board/application state shared by the SSH sessions and the shell.

use core::cell::RefCell;
use core::sync::atomic::AtomicBool;

use embassy_net::{ConfigV4, DhcpConfig, IpEndpoint, Ipv4Cidr, Stack, StaticConfigV4};
use embassy_stm32::gpio::{Input, Output};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::Instant;
use heapless::String;
use sunset::SignKey;

use crate::config::Store;
use crate::hostkey::Fingerprint;
use crate::netcfg::{HOSTNAME_MAX, StaticIp};
use crate::uart::Port;

pub const MAX_SESSIONS: usize = 2;
pub const DEFAULT_HOSTNAME: &str = "h753-ssh";

pub type Hostname = String<HOSTNAME_MAX>;

/// Hostname in use (loaded from settings at boot, changed by `hostname`).
static HOSTNAME: CriticalSectionMutex<RefCell<Hostname>> = CriticalSectionMutex::new(RefCell::new(String::new()));

pub fn hostname() -> Hostname {
    HOSTNAME.lock(|h| h.borrow().clone())
}

pub fn set_hostname(name: &str) {
    HOSTNAME.lock(|h| *h.borrow_mut() = String::try_from(name).unwrap_or_default());
}

pub type UserName = String<32>;

/// True while the stack runs with a static address (false = DHCP).
pub static NET_STATIC: AtomicBool = AtomicBool::new(false);

/// embassy-net IPv4 configuration for a static setting, or DHCP for None.
pub fn ipv4_config(ip: Option<&StaticIp>) -> ConfigV4 {
    match ip {
        Some(ip) => ConfigV4::Static(StaticConfigV4 {
            address: Ipv4Cidr::new(ip.addr, ip.prefix),
            gateway: ip.gateway,
            dns_servers: ip.dns.clone(),
        }),
        None => {
            let mut dhcp = DhcpConfig::default();
            dhcp.hostname = Some(hostname());
            ConfigV4::Dhcp(dhcp)
        }
    }
}

#[derive(Clone)]
pub struct SessionInfo {
    pub user: UserName,
    pub remote: Option<IpEndpoint>,
    pub since: Instant,
}

pub struct Ctx {
    pub stack: Stack<'static>,
    pub mac: [u8; 6],
    pub hostkey: SignKey,
    pub fingerprint: Fingerprint,
    /// LD3 (red, PB14) — free for the user via the `led` command.
    pub led: CriticalSectionMutex<RefCell<Output<'static>>>,
    /// B1 user button (PC13, active high).
    pub button: Input<'static>,
    /// UART ports available to `bridge`.
    pub ports: &'static [Port],
    /// Persistent settings (password, keys, known hosts).
    pub config: Store,
    sessions: CriticalSectionMutex<RefCell<[Option<SessionInfo>; MAX_SESSIONS]>>,
}

impl Ctx {
    pub fn new(
        stack: Stack<'static>,
        mac: [u8; 6],
        hostkey: SignKey,
        fingerprint: Fingerprint,
        led: Output<'static>,
        button: Input<'static>,
        ports: &'static [Port],
        config: Store,
    ) -> Self {
        Self {
            stack,
            mac,
            hostkey,
            fingerprint,
            led: CriticalSectionMutex::new(RefCell::new(led)),
            button,
            ports,
            config,
            sessions: CriticalSectionMutex::new(RefCell::new([const { None }; MAX_SESSIONS])),
        }
    }

    pub fn port(&self, name: &str) -> Option<&'static Port> {
        self.ports.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn set_session(&self, slot: usize, info: SessionInfo) {
        self.sessions.lock(|s| s.borrow_mut()[slot] = Some(info));
    }

    pub fn clear_session(&self, slot: usize) {
        self.sessions.lock(|s| s.borrow_mut()[slot] = None);
    }

    pub fn sessions(&self) -> [Option<SessionInfo>; MAX_SESSIONS] {
        self.sessions.lock(|s| s.borrow().clone())
    }
}
