//! Network and time commands: net, ip, hostname, date, ntp, tz; and what
//! `ping`, `nslookup` and `nc` share.

use core::net::Ipv4Addr;

use embassy_futures::select::{Either, select};
use embassy_net::IpAddress;
use embassy_time::{Instant, Timer};
use embedded_io_async::{Read, Write};
use heapless::{String, Vec};

use super::{Display, Term};
use crate::clock;
use crate::config::HOST_MAX;
use crate::ctx::{Ctx, NetChange, hostname, net_is_static};
use crate::netcfg::{self, StaticIp};
use crate::sntp;

/// Longest `ntp sync` wait: DNS + 3 tries of 3 s, with margin.
const NTP_SYNC_WAIT_S: u64 = 20;
const NTP_SYNC_POLL_MS: u64 = 200;

/// Run `f` until it is done, or until Ctrl-C (None).
pub(super) async fn or_interrupt<T: Read, R>(
    t: &mut Term<'_, T>,
    f: impl Future<Output = R>,
) -> Result<Option<R>, T::Error> {
    match select(t.wait_interrupt(), f).await {
        Either::First(r) => r.map(|()| None),
        Either::Second(v) => Ok(Some(v)),
    }
}

pub(super) struct Destination {
    pub addr: Ipv4Addr,
    /// All hosts of the subnet.
    pub broadcast: bool,
}

/// The address of `host`, if packets can be sent there; otherwise prints
/// why not, as `cmd`, and returns None.
pub(super) async fn find_host<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    cmd: &str,
    host: &str,
    broadcast_ok: bool,
) -> Result<Option<Destination>, T::Error> {
    if ctx.stack.config_v4().is_none() {
        out!(t, "{}: the network is not up (see 'net')\n", cmd);
        return Ok(None);
    }
    let Some(found) = or_interrupt(t, ctx.resolve(host)).await? else {
        out!(t, "^C\n");
        return Ok(None);
    };
    // (Only IPv4 is enabled, so `Some` is always an IPv4 address.)
    let Some(IpAddress::Ipv4(addr)) = found else {
        out!(t, "{}: could not resolve hostname {}\n", cmd, host);
        return Ok(None);
    };
    // Read after the wait above: it may have changed.
    let Some(net) = ctx.stack.config_v4() else {
        out!(t, "{}: the network is not up (see 'net')\n", cmd);
        return Ok(None);
    };
    let net = StaticIp {
        addr: net.address.address(),
        prefix: net.address.prefix_len(),
        gateway: net.gateway,
        dns: Vec::new(),
    };
    let broadcast = net.is_broadcast(addr);
    if !(broadcast && broadcast_ok)
        && let Err(e) = net.check_destination(addr)
    {
        out!(t, "{}: {}: {}\n", cmd, addr, e);
        return Ok(None);
    }
    Ok(Some(Destination { addr, broadcast }))
}

pub(super) async fn print_net<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    let m = ctx.mac;
    out!(t, "hostname  {}\n", hostname());
    out!(t, "mac       {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n", m[0], m[1], m[2], m[3], m[4], m[5]);
    out!(t, "link      {}\n", if ctx.stack.is_link_up() { "up" } else { "down" });
    match ctx.stack.config_v4() {
        Some(c) => {
            let mode = if net_is_static() { "static" } else { "dhcp" };
            out!(t, "ipv4      {} ({})\n", Display(c.address), mode);
            match c.gateway {
                Some(g) => out!(t, "gateway   {}\n", Display(g)),
                None => out!(t, "gateway   -\n"),
            }
            for d in c.dns_servers.iter() {
                out!(t, "dns       {}\n", Display(*d));
            }
        }
        None => out!(t, "ipv4      (not configured)\n"),
    }
    Ok(())
}

pub(super) async fn cmd_ip<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let new = match args.next() {
        None => {
            let saved = ctx.config.with(|s| s.ip.clone());
            match &saved {
                Some(ip) => out!(t, "saved     static {}\n", ip),
                None => out!(t, "saved     dhcp\n"),
            }
            if saved.is_some() != net_is_static() {
                out!(t, "          (not in use: B1 was held at boot)\n");
            }
            return print_net(t, ctx).await;
        }
        Some("dhcp") => None,
        Some("static") => match netcfg::parse(args) {
            Ok(ip) => Some(ip),
            Err(e) => {
                out!(t, "ip: {}\n", e);
                return Ok(());
            }
        },
        Some(_) => {
            out!(t, "usage: ip [dhcp | static ADDR/PREFIX [gw GW] [dns D1[,D2,D3]]]\n");
            return Ok(());
        }
    };
    let r = ctx.config.set(|s| s.ip = new.clone()).await;
    if r.is_err() {
        // Not saved, so not applied either: settings and stack agree.
        return t.saved(r).await;
    }
    // From here on the change is applied whatever happens to this session,
    // so flash and the running stack agree.
    let change = NetChange::address();
    let shown = async {
        t.saved(r).await?;
        match &new {
            Some(ip) => out!(t, "switching to static {}\n", ip),
            None => out!(t, "switching to DHCP\n"),
        }
        out!(t, "(SSH connections to the old address will be dropped)\n");
        t.io.flush().await
    }
    .await;
    change.apply().await;
    shown
}

pub(super) async fn cmd_hostname<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, name: Option<&str>) -> Result<(), T::Error> {
    let Some(name) = name else {
        out!(t, "{}\n", hostname());
        return Ok(());
    };
    if let Err(e) = netcfg::validate_hostname(name) {
        out!(t, "hostname: {}\n", e);
        return Ok(());
    }
    // Validated above, so it fits.
    let r = ctx
        .config
        .set(|s| {
            if let Ok(h) = String::try_from(name) {
                s.hostname = h;
            }
        })
        .await;
    if r.is_err() {
        // Not saved, so not applied either.
        return t.saved(r).await;
    }
    crate::ctx::set_hostname(name);
    if !net_is_static() {
        // The DHCP hostname option is only sent when the client restarts
        // (which happens even if this session ends, see cmd_ip).
        let change = NetChange::hostname();
        let shown = async {
            t.saved(r).await?;
            out!(t, "restarting DHCP to announce the new name\n");
            out!(t, "(IPv4 is down for a moment; SSH connections may drop if the address changes)\n");
            t.io.flush().await
        }
        .await;
        change.apply().await;
        return shown;
    }
    t.saved(r).await
}

pub(super) async fn print_date<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    match clock::now_unix() {
        Some(unix) => {
            let tz_min = ctx.config.with(|s| s.tz_min);
            out!(t, "{}\n", sntp::LocalTime { unix, tz_min });
        }
        None => out!(t, "(clock not set: waiting for NTP)\n"),
    }
    Ok(())
}

pub(super) async fn cmd_tz<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, arg: Option<&str>) -> Result<(), T::Error> {
    if let Some(s) = arg {
        match sntp::parse_tz(s) {
            Ok(m) => {
                let r = ctx.config.set(|st| st.tz_min = m).await;
                t.saved(r).await?;
            }
            Err(e) => {
                out!(t, "tz: {}\n", e);
                return Ok(());
            }
        }
    }
    out!(t, "UTC{}\n", sntp::TzOffset(ctx.config.with(|s| s.tz_min)));
    Ok(())
}

pub(super) async fn cmd_ntp<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    match args.next() {
        None => {}
        Some(sw @ ("on" | "off")) => {
            let on = sw == "on";
            let r = ctx.config.set(|s| s.ntp_enabled = on).await;
            t.saved(r).await?;
            if on {
                clock::SYNC_NOW.signal(());
            }
        }
        Some("server") => {
            let Some(host) = args.next() else {
                out!(t, "usage: ntp server <host|address>\n");
                return Ok(());
            };
            let Ok(h) = String::<HOST_MAX>::try_from(host) else {
                out!(t, "ntp: server name too long\n");
                return Ok(());
            };
            let r = ctx.config.set(|s| s.ntp_server = h).await;
            t.saved(r).await?;
            clock::SYNC_NOW.signal(());
        }
        Some("sync") => {
            if !ctx.config.with(|s| s.ntp_enabled) {
                out!(t, "ntp is off (use 'ntp on')\n");
                return Ok(());
            }
            let before = clock::status().attempts;
            clock::SYNC_NOW.signal(());
            out!(t, "syncing...\n");
            // Wait for the attempt to finish.
            let start = Instant::now();
            while start.elapsed().as_secs() < NTP_SYNC_WAIT_S {
                Timer::after_millis(NTP_SYNC_POLL_MS).await;
                if clock::status().attempts != before {
                    break;
                }
            }
        }
        Some(_) => {
            out!(t, "usage: ntp [on|off|sync|server <host>]\n");
            return Ok(());
        }
    }
    print_ntp_status(t, ctx).await
}

async fn print_ntp_status<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    let (on, server) = ctx.config.with(|s| (s.ntp_enabled, s.ntp_server.clone()));
    let s = clock::status();
    out!(t, "ntp       {}, server {}\n", if on { "on" } else { "off" }, server);
    match s.last_sync {
        Some(at) => {
            out!(t, "last sync {} s ago", at.elapsed().as_secs());
            if let Some(a) = s.server {
                out!(t, " from {}", Display(a));
            }
            out!(t, ", stratum {}, delay {} ms\n", s.stratum, s.delay_us / 1000);
            if s.syncs > 1 {
                out!(t, "last step {} ms\n", s.step_us / 1000);
            }
        }
        None => out!(t, "last sync never\n"),
    }
    if let Some(e) = s.last_error {
        out!(t, "error     {}\n", e);
    }
    out!(t, "time      ");
    print_date(t, ctx).await
}
