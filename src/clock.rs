//! Wall clock kept as an offset from the monotonic `Instant`, set by an
//! SNTP client task. Steps the clock on every sync (no slewing).

use core::cell::{Cell, RefCell};

use defmt::{info, warn};
use embassy_futures::select::select;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpAddress, IpEndpoint};
use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};

use crate::ctx::Ctx;
use crate::sntp;

const SYNC_INTERVAL: Duration = Duration::from_secs(3600);
const RETRY_INTERVAL: Duration = Duration::from_secs(60);
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const TRIES: usize = 3;

/// Unix time minus `Instant` time, in microseconds; None until synced.
static OFFSET_US: CriticalSectionMutex<Cell<Option<i64>>> = CriticalSectionMutex::new(Cell::new(None));

#[derive(Clone, Copy, Default)]
pub struct Status {
    /// Finished sync attempts (successful or not).
    pub attempts: u32,
    pub syncs: u32,
    pub last_sync: Option<Instant>,
    pub server: Option<IpAddress>,
    pub stratum: u8,
    pub delay_us: i64,
    /// Clock step applied by the last sync (0 for the first one).
    pub step_us: i64,
    pub last_error: Option<&'static str>,
}

static STATUS: CriticalSectionMutex<RefCell<Status>> = CriticalSectionMutex::new(RefCell::new(Status {
    attempts: 0,
    syncs: 0,
    last_sync: None,
    server: None,
    stratum: 0,
    delay_us: 0,
    step_us: 0,
    last_error: None,
}));

/// Wakes the NTP task: sync now (also used after settings change).
pub static SYNC_NOW: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub fn now_unix_us() -> Option<i64> {
    let off = OFFSET_US.lock(|o| o.get())?;
    Some(Instant::now().as_micros() as i64 + off)
}

pub fn now_unix() -> Option<i64> {
    now_unix_us().map(|us| us.div_euclid(1_000_000))
}

pub fn status() -> Status {
    STATUS.lock(|s| *s.borrow())
}

fn record_error(e: &'static str) {
    STATUS.lock(|s| s.borrow_mut().last_error = Some(e));
    warn!("ntp: {}", e);
}

#[embassy_executor::task]
pub async fn ntp_task(ctx: &'static Ctx) -> ! {
    loop {
        let wait = if ctx.config.with(|s| s.ntp_enabled) {
            ctx.stack.wait_config_up().await;
            let r = sync_once(ctx).await;
            if let Err(e) = r {
                record_error(e);
            }
            STATUS.lock(|s| s.borrow_mut().attempts += 1);
            Some(if r.is_ok() { SYNC_INTERVAL } else { RETRY_INTERVAL })
        } else {
            None // disabled: sleep until `ntp on` / `ntp sync`
        };
        match wait {
            Some(d) => {
                select(Timer::after(d), SYNC_NOW.wait()).await;
            }
            None => SYNC_NOW.wait().await,
        }
    }
}

async fn sync_once(ctx: &Ctx) -> Result<(), &'static str> {
    let server = ctx.config.with(|s| s.ntp_server.clone());
    let addr = match server.parse::<core::net::Ipv4Addr>() {
        Ok(ip) => IpAddress::Ipv4(ip),
        Err(_) => match ctx.stack.dns_query(&server, embassy_net::dns::DnsQueryType::A).await {
            Ok(v) if !v.is_empty() => v[0],
            _ => return Err("could not resolve the NTP server"),
        },
    };
    let remote = IpEndpoint::new(addr, sntp::PORT);

    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut rx_buf = [0u8; 128];
    let mut tx_buf = [0u8; 128];
    let mut sock = UdpSocket::new(ctx.stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    sock.bind(0).map_err(|_| "could not open a UDP socket")?;

    let mut err = "no reply from the NTP server";
    for _ in 0..TRIES {
        let mut nonce = [0u8; 8];
        crate::rng::fill(&mut nonce);
        let nonce = u64::from_le_bytes(nonce);
        let t1 = Instant::now().as_micros() as i64;
        if sock.send_to(&sntp::request(nonce), remote).await.is_err() {
            err = "could not send the NTP request";
            Timer::after_secs(1).await;
            continue;
        }
        let deadline = Instant::now() + REPLY_TIMEOUT;
        // Skip stray datagrams until the matching reply or the deadline.
        loop {
            let mut buf = [0u8; 64];
            let Ok(r) = with_timeout(deadline.saturating_duration_since(Instant::now()), sock.recv_from(&mut buf)).await
            else {
                break;
            };
            let t4 = Instant::now().as_micros() as i64;
            let Ok((n, meta)) = r else { continue };
            if meta.endpoint != remote {
                continue;
            }
            let reply = match sntp::parse(&buf[..n], nonce) {
                Ok(r) => r,
                Err(sntp::Error::WrongOrigin) => continue,
                Err(e) => return Err(e.as_str()),
            };
            let (offset, delay) = sntp::offset(t1, reply.recv_us, reply.xmit_us, t4);
            let old = OFFSET_US.lock(|o| o.replace(Some(offset)));
            let step = old.map_or(0, |o| offset - o);
            STATUS.lock(|s| {
                let mut s = s.borrow_mut();
                s.syncs += 1;
                s.last_sync = Some(Instant::now());
                s.server = Some(addr);
                s.stratum = reply.stratum;
                s.delay_us = delay;
                s.step_us = step;
                s.last_error = None;
            });
            info!("ntp: synced to {} (stratum {}, delay {} us, step {} us)", addr, reply.stratum, delay, step);
            return Ok(());
        }
    }
    Err(err)
}
