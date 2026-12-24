//! `nslookup` command: asks a DNS server directly, and shows all of its
//! answer or why there is none.

use core::net::Ipv4Addr;

use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpEndpoint, Stack};
use embassy_time::{Duration, Instant, with_deadline};
use embedded_io_async::{Read, Write};
use heapless::Vec;
use term_core::dns::{self, Data, Query};
use term_core::ping::Ms;

use super::Term;
use super::net::{find_host, or_interrupt};
use crate::ctx::Ctx;
use crate::netcfg::MAX_DNS;

const TRIES: usize = 2;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn cmd_nslookup<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let (Some(what), server, None) = (args.next(), args.next(), args.next()) else {
        out!(t, "usage: nslookup <name|address> [server]\n");
        return Ok(());
    };
    let id = u16::from_le_bytes(crate::rng::bytes());
    let query = match what.parse::<Ipv4Addr>() {
        Ok(addr) => Query::reverse(id, addr),
        Err(_) => Query::address(id, what),
    };
    let query = match query {
        Ok(q) => q,
        Err(e) => {
            out!(t, "nslookup: {}\n", e);
            return Ok(());
        }
    };

    let mut servers = Vec::<Ipv4Addr, MAX_DNS>::new();
    match server {
        Some(s) => {
            let Some(to) = find_host(t, ctx, "nslookup", s, false).await? else { return Ok(()) };
            let _ = servers.push(to.addr);
        }
        None => {
            let Some(net) = ctx.stack.config_v4() else {
                out!(t, "nslookup: the network is not up (see 'net')\n");
                return Ok(());
            };
            servers.extend(net.dns_servers.iter().copied().take(MAX_DNS));
            if servers.is_empty() {
                out!(t, "nslookup: no DNS server is set (see 'net'); give one: nslookup {} <server>\n", what);
                return Ok(());
            }
        }
    }

    let mut buf = [0u8; dns::REPLY_MAX];
    for server in servers {
        let Some(result) = or_interrupt(t, ask(ctx.stack, server, &query, &mut buf)).await? else {
            out!(t, "^C\n");
            return Ok(());
        };
        let (len, us) = match result {
            Ok(r) => r,
            Err(e) => {
                out!(t, "server {}: {}\n", server, e);
                continue; // ask the next one
            }
        };
        out!(t, "server {} ({} ms)\n", server, Ms(us));
        // (`ask` returns only replies to the query.)
        let Some(reply) = query.reply(&buf[..len]) else { return Ok(()) };
        if let Some(e) = reply.error() {
            out!(t, "{}: {}\n", what, e);
            return Ok(());
        }
        let mut found = false;
        for r in reply.answers() {
            // (In parts: two names may be longer than one `out!`.)
            out!(t, "{}", r.name);
            match r.data {
                Data::Address(a) => out!(t, "  {}\n", a),
                Data::Alias(n) => {
                    out!(t, "  is an alias of ");
                    out!(t, "{}\n", n);
                    continue;
                }
                Data::Name(n) => out!(t, "  {}\n", n),
            }
            found = true;
        }
        if reply.truncated() {
            out!(t, "(the list is incomplete: the answer did not fit in one packet)\n");
        } else if !found {
            out!(t, "{}: the name exists, but has no IPv4 address or host name\n", what);
        }
        return Ok(());
    }
    Ok(())
}

/// Send `query` to `server` until it answers: length of the reply in
/// `buf`, and the time it took in microseconds.
async fn ask(stack: Stack<'_>, server: Ipv4Addr, query: &Query, buf: &mut [u8]) -> Result<(usize, u64), &'static str> {
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; TRIES];
    let mut rx_buf = [0u8; dns::REPLY_MAX];
    let mut tx_buf = [0u8; 512];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(0).map_err(|_| "could not open a UDP socket")?;
    let remote = IpEndpoint::new(server.into(), dns::PORT);
    for _ in 0..TRIES {
        let start = Instant::now();
        let exchange = async {
            socket.send_to(query.as_bytes(), remote).await.map_err(|_| "could not send")?;
            loop {
                if let Ok((n, meta)) = socket.recv_from(buf).await
                    && meta.endpoint == remote
                    && query.reply(&buf[..n]).is_some()
                {
                    return Ok((n, start.elapsed().as_micros()));
                }
            }
        };
        if let Ok(r) = with_deadline(start + REPLY_TIMEOUT, exchange).await {
            return r;
        }
    }
    Err("no reply")
}
