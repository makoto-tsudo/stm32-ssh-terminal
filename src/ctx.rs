//! Board/application state shared by the SSH sessions and the shell.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::{ConfigV4, DhcpConfig, IpAddress, IpEndpoint, Ipv4Cidr, Stack, StaticConfigV4};
use embassy_stm32::gpio::{Input, Output};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::{Duration, Instant, Timer};
use heapless::String;
use sunset::SignKey;

use crate::config::Store;
use crate::hostkey::Fingerprint;
use crate::netcfg::{HOSTNAME_MAX, StaticIp};
use crate::uart::Port;

pub const MAX_SESSIONS: usize = 2;

/// TCP socket buffer size (one Ethernet frame) for SSH connections.
pub const TCP_BUF: usize = 1600;
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const TCP_TIMEOUT: Duration = Duration::from_secs(120);

/// Time for a last message to leave before the network or board changes
/// under it (address change, reboot).
pub const DRAIN_DELAY: Duration = Duration::from_millis(300);
/// Longest wait for a closing socket to send its last segment / RST.
/// `TcpSocket::flush` never finishes if the peer has vanished (the RST
/// waits for an ARP reply that never comes), so it must be bounded.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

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
static NET_STATIC: AtomicBool = AtomicBool::new(false);

pub fn net_is_static() -> bool {
    NET_STATIC.load(Ordering::Relaxed)
}

/// Settings shared by the SSH server and client sockets.
pub fn tune_tcp(socket: &mut TcpSocket<'_>) {
    socket.set_nagle_enabled(false);
    socket.set_keep_alive(Some(TCP_KEEPALIVE));
    socket.set_timeout(Some(TCP_TIMEOUT));
}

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

    /// An IPv4 address literal, or the first A record of a host name.
    pub async fn resolve(&self, host: &str) -> Option<IpAddress> {
        if let Ok(ip) = host.parse::<core::net::Ipv4Addr>() {
            return Some(IpAddress::Ipv4(ip));
        }
        match self.stack.dns_query(host, DnsQueryType::A).await {
            Ok(v) => v.first().copied(),
            Err(_) => None,
        }
    }

    /// Switch IPv4 to a static address, or to DHCP (also restarts DHCP so
    /// that a changed hostname is announced). Waits `DRAIN_DELAY` first so a
    /// reply already written to a connection can still leave.
    pub async fn apply_ipv4(&self, ip: Option<&StaticIp>) {
        Timer::after(DRAIN_DELAY).await;
        self.stack.set_config_v4(ipv4_config(ip));
        set_net_static(ip.is_some());
    }

    /// Restart the DHCP client (to announce a new hostname), unless another
    /// session switched to a static address meanwhile: the mode is checked
    /// after `DRAIN_DELAY`, with no await between check and switch.
    pub async fn restart_dhcp(&self) {
        Timer::after(DRAIN_DELAY).await;
        if !net_is_static() {
            self.stack.set_config_v4(ipv4_config(None));
        }
    }
}

/// Record the IPv4 mode chosen at boot.
pub fn set_net_static(on: bool) {
    NET_STATIC.store(on, Ordering::Relaxed);
}
