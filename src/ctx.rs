//! Board/application state shared by the SSH sessions and the shell.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::{ConfigV4, DhcpConfig, IpAddress, IpEndpoint, Ipv4Cidr, Stack, StaticConfigV4};
use embassy_stm32::gpio::{Input, Output};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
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

}

static NET_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The saved address changed (otherwise only the hostname did).
static NEW_ADDRESS: AtomicBool = AtomicBool::new(false);

/// A saved network setting that the stack does not use yet.
///
/// Create it right after saving. Dropping it makes `net_change_task` put
/// the setting into effect, so that happens even if the SSH session that
/// made the change ends (and its shell is dropped) at any point after.
#[must_use]
pub struct NetChange {
    address: bool,
}

impl NetChange {
    /// `ip`: use the saved address (static or DHCP).
    pub fn address() -> Self {
        Self { address: true }
    }

    /// `hostname`: restart DHCP, if in use, to announce the new name.
    pub fn hostname() -> Self {
        Self { address: false }
    }

    /// Put it into effect and wait until that is done.
    pub async fn apply(self) {
        drop(self);
        Timer::after(DRAIN_DELAY + Duration::from_millis(50)).await;
    }
}

impl Drop for NetChange {
    fn drop(&mut self) {
        if self.address {
            NEW_ADDRESS.store(true, Ordering::Relaxed);
        }
        NET_CHANGED.signal(());
    }
}

/// Applies `NetChange`s, `DRAIN_DELAY` later so that a reply already
/// written to a connection can still leave.
#[embassy_executor::task]
pub async fn net_change_task(ctx: &'static Ctx) -> ! {
    loop {
        NET_CHANGED.wait().await;
        Timer::after(DRAIN_DELAY).await;
        if NEW_ADDRESS.swap(false, Ordering::Relaxed) {
            let ip = ctx.config.with(|s| s.ip.clone());
            ctx.stack.set_config_v4(ipv4_config(ip.as_ref()));
            set_net_static(ip.is_some());
        } else if !net_is_static() {
            ctx.stack.set_config_v4(ipv4_config(None));
        }
    }
}

static REBOOT: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// One per SSH session, as a `Signal` wakes a single task.
static SESSION_CLOSE: [Signal<CriticalSectionRawMutex, ()>; MAX_SESSIONS] = [const { Signal::new() }; MAX_SESSIONS];
/// The SSH sessions are being closed for a reboot.
static REBOOTING: AtomicBool = AtomicBool::new(false);

/// Restart the board. Never returns; the caller may be dropped meanwhile
/// (its SSH session is closed first).
pub async fn reboot() -> ! {
    REBOOT.signal(());
    core::future::pending().await
}

/// Completes when SSH session `slot` has to end because of a reboot.
pub async fn session_close(slot: usize) {
    SESSION_CLOSE[slot].wait().await
}

pub fn rebooting() -> bool {
    REBOOTING.load(Ordering::Relaxed)
}

/// Resets the board after `reboot`. The SSH connections are closed before,
/// or the clients would hang: they cannot tell that the board restarted.
/// A task of its own, because this ends the session that asked for it.
#[embassy_executor::task]
pub async fn reboot_task() -> ! {
    REBOOT.wait().await;
    // Let the last output go out.
    Timer::after(DRAIN_DELAY).await;
    REBOOTING.store(true, Ordering::Relaxed);
    for s in &SESSION_CLOSE {
        s.signal(());
    }
    // Enough for a FIN and its ACK; do not wait for a peer that is gone.
    Timer::after(DRAIN_DELAY).await;
    crate::watchdog::run_after_reset();
    cortex_m::peripheral::SCB::sys_reset()
}

/// Record the IPv4 mode chosen at boot.
pub fn set_net_static(on: bool) {
    NET_STATIC.store(on, Ordering::Relaxed);
}
