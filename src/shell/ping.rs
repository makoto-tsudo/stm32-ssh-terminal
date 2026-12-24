//! `ping` command: ICMP echo requests, one per second.
//!
//! embassy-net's own `PingManager` is not used: it polls without pause
//! while it waits for the reply, and all its users share one identifier.

use core::net::Ipv4Addr;

use embassy_net::icmp::{ChecksumCapabilities, IcmpEndpoint, IcmpSocket, Icmpv4Packet, Icmpv4Repr, PacketMetadata};
use embassy_net::{IpAddress, Stack};
use embassy_time::{Duration, Instant, Timer, with_deadline};
use embedded_io_async::{Read, Write};
use term_core::ping::{self, Ms, Stats};

use super::Term;
use super::net::{find_host, or_interrupt};
use crate::ctx::Ctx;

const INTERVAL: Duration = Duration::from_secs(1);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Data bytes in a request, as many as other `ping`s send.
const DATA_LEN: usize = 56;
/// ICMP header + data.
const PACKET_LEN: usize = 8 + DATA_LEN;

pub(super) async fn cmd_ping<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let args = match ping::parse(args) {
        Ok(a) => a,
        Err(e) => {
            out!(t, "ping: {}\n{}\n", e, ping::USAGE);
            return Ok(());
        }
    };
    let Some(to) = find_host(t, ctx, "ping", args.host, false).await? else { return Ok(()) };
    let addr = to.addr;

    out!(t, "PING {} ({}): {} data bytes, Ctrl-C stops\n", args.host, addr, DATA_LEN);
    // Tells our replies from those of a ping in another session.
    let ident = u16::from_le_bytes(crate::rng::bytes());
    let mut stats = Stats::default();
    for seq in 1..=args.count {
        let next = Instant::now() + INTERVAL;
        let Some(result) = or_interrupt(t, probe(ctx.stack, addr, ident, seq)).await? else {
            out!(t, "^C\n");
            break;
        };
        stats.add(result.ok());
        match result {
            Ok(us) => out!(t, "{} bytes from {}: seq={} time={} ms\n", PACKET_LEN, addr, seq, Ms(us)),
            Err(e) => out!(t, "seq={} {}\n", seq, e),
        }
        if seq < args.count && or_interrupt(t, Timer::at(next)).await?.is_none() {
            out!(t, "^C\n");
            break;
        }
    }
    out!(t, "--- {} ---\n{}\n", args.host, stats);
    Ok(())
}

/// Send one request and wait for its reply: round-trip time in
/// microseconds, or why there is none.
async fn probe(stack: Stack<'_>, addr: Ipv4Addr, ident: u16, seq: u16) -> Result<u64, &'static str> {
    let mut data = [0u8; DATA_LEN];
    for (b, c) in data.iter_mut().zip((b'a'..=b'w').cycle()) {
        *b = c;
    }

    // A socket of its own for every request, so that one still waiting to
    // be sent (no ARP reply) goes away with it. One transmit slot: the
    // socket can take a packet again only once the request has left.
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 1];
    let mut rx_buf = [0u8; 2 * PACKET_LEN];
    let mut tx_buf = [0u8; PACKET_LEN];
    let mut socket = IcmpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(IcmpEndpoint::Ident(ident)).map_err(|_| "could not open an ICMP socket")?;

    let mut packet = [0u8; PACKET_LEN];
    Icmpv4Repr::EchoRequest { ident, seq_no: seq, data: &data }
        .emit(&mut Icmpv4Packet::new_unchecked(&mut packet[..]), &ChecksumCapabilities::default());
    let start = Instant::now();
    socket.send_to(&packet, addr).await.map_err(|_| "could not send")?;

    let expected = Icmpv4Repr::EchoReply { ident, seq_no: seq, data: &data };
    let reply = async {
        loop {
            // Too long for the buffer: not our reply.
            let Ok((n, from)) = socket.recv_from(&mut packet).await else { continue };
            // (The stack has already checked the checksum.)
            if from == IpAddress::Ipv4(addr)
                && let Ok(p) = Icmpv4Packet::new_checked(&packet[..n])
                && Icmpv4Repr::parse(&p, &ChecksumCapabilities::ignored()) == Ok(expected)
            {
                return start.elapsed().as_micros();
            }
        }
    };
    match with_deadline(start + REPLY_TIMEOUT, reply).await {
        Ok(us) => Ok(us),
        Err(_) if !stack.is_link_up() => Err("no network link"),
        Err(_) if !socket.may_send() => Err("not reachable (no ARP reply)"),
        Err(_) => Err("no reply"),
    }
}
