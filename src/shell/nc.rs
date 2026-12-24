//! `nc` command: TCP and UDP by hand.
//!
//! On a terminal, input is taken line by line, with echo and Backspace.
//! Without one (`ssh board nc ... < file`) the bytes pass through as they
//! are, and only errors are reported besides the received data.

use core::future::pending;
use core::net::Ipv4Addr;

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_net::IpEndpoint;
use embassy_net::tcp::{ConnectError, TcpSocket};
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_time::{Duration, Instant, Timer, with_deadline, with_timeout};
use embedded_io_async::{Read, Write};
use heapless::{Deque, Vec};
use term_core::lineedit::{ERASE_CHAR, Prompt, PromptAction};
use term_core::ncargs::{self, Args, Mode};
use term_core::ping::Ms;
use term_core::serial::{ESCAPE, ESCAPE_NAME};

use super::net::{Destination, find_host, or_interrupt};
use super::{CTRL_C, Term};
use crate::ctx::{Ctx, FLUSH_TIMEOUT, TCP_BUF, tune_tcp};

const CTRL_D: u8 = 0x04;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait at the end for queued input to be sent.
const DRAIN_AT_END: Duration = Duration::from_millis(500);
/// How long the peer may take no data while the input queue is full.
/// Input is not read meanwhile, so the end of the SSH session that runs
/// this `nc` would go unnoticed.
const STALLED_AFTER: Duration = Duration::from_secs(120);
/// Longest wait for room to send a datagram (none while ARP has no answer).
const UDP_SEND_TIMEOUT: Duration = Duration::from_secs(1);
/// Without a terminal: how long after the end of the input (or the last
/// datagram after it) UDP answers are waited for.
const UDP_QUIET: Duration = Duration::from_secs(2);
/// Longest typed line.
const LINE: usize = 256;
/// Input handled at a time: a line with CR LF.
type Chunk = Vec<u8, { LINE + 2 }>;
/// TCP input waiting to be sent.
const QUEUE: usize = 1024;
/// Largest datagram in one Ethernet frame.
const DATAGRAM: usize = 1472;

pub(super) async fn cmd_nc<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let args = match ncargs::parse(args) {
        Ok(a) => a,
        Err(e) => {
            out!(t, "nc: {}\n{}\n", e, ncargs::USAGE);
            return Ok(());
        }
    };
    let to = match args.mode {
        Mode::Connect(host) | Mode::Check(host) => match find_host(t, ctx, "nc", host, args.udp).await? {
            Some(to) => Some(to),
            None => return Ok(()),
        },
        Mode::Listen => {
            if t.crlf {
                match ctx.stack.config_v4() {
                    Some(c) => out!(t, "[listening on {} port {}; Ctrl-C ends]\n", c.address.address(), args.port),
                    None => out!(t, "[listening on port {}, but the network is not up; Ctrl-C ends]\n", args.port),
                }
            }
            None
        }
    };
    if args.udp { udp(t, ctx, &args, to).await } else { tcp(t, ctx, &args, to.map(|d| d.addr)).await }
}

/// Input from the terminal, or from a file or pipe.
struct Input {
    line: Prompt<LINE>,
    crlf: bool,
}

// (No heap to box the line; it lives only from one call to the next.)
#[allow(clippy::large_enum_variant)]
enum Typed {
    Nothing,
    Data(Chunk),
    /// End of the input.
    Eof,
    /// Leave `nc`.
    Quit,
}

impl Input {
    fn new(args: &Args<'_>) -> Self {
        Self { line: Prompt::new(), crlf: args.crlf }
    }

    /// Next key, or next bytes without a terminal; empty at EOF.
    /// May be dropped at any time without losing input.
    async fn read<T: Read>(t: &mut Term<'_, T>) -> Result<Chunk, T::Error> {
        let mut c = Chunk::new();
        if t.crlf {
            if let Some(b) = t.read_byte().await? {
                let _ = c.push(b);
            }
        } else {
            let mut buf = [0u8; LINE];
            let n = Read::read(t, &mut buf).await?;
            let _ = c.extend_from_slice(&buf[..n]);
        }
        Ok(c)
    }

    /// Handle what `read` returned.
    async fn feed<T: Read + Write>(&mut self, t: &mut Term<'_, T>, c: Chunk) -> Result<Typed, T::Error> {
        if !t.crlf {
            return Ok(if c.is_empty() { Typed::Eof } else { Typed::Data(c) });
        }
        let Some(&b) = c.first() else { return Ok(Typed::Quit) };
        match b {
            CTRL_C | ESCAPE => return Ok(Typed::Quit),
            CTRL_D if self.line.line_mut().is_empty() => return Ok(Typed::Eof),
            CTRL_D => return Ok(Typed::Nothing),
            _ => {}
        }
        match self.line.feed(b) {
            PromptAction::Echo(c) => t.raw(&[c]).await?,
            PromptAction::Erase => t.raw(ERASE_CHAR).await?,
            PromptAction::Done => {
                t.write_str("\n").await?;
                let mut line = core::mem::replace(&mut self.line, Prompt::new());
                if line.too_long() {
                    out!(t, "nc: not sent: longer than {} characters\n", LINE);
                } else if line.non_ascii() {
                    out!(t, "nc: not sent: only ASCII characters are supported here\n");
                } else {
                    let mut data = Chunk::new();
                    // (Always fits, see `Chunk`.)
                    let _ = data.extend_from_slice(line.line_mut().as_bytes());
                    let _ = data.extend_from_slice(if self.crlf { b"\r\n" } else { b"\n" });
                    return Ok(Typed::Data(data));
                }
            }
            PromptAction::Cancel | PromptAction::Nothing => {}
        }
        Ok(Typed::Nothing)
    }
}

async fn tcp<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: &Args<'_>,
    to: Option<Ipv4Addr>,
) -> Result<(), T::Error> {
    let mut rx_buf = [0u8; TCP_BUF];
    let mut tx_buf = [0u8; TCP_BUF];
    let mut socket = TcpSocket::new(ctx.stack, &mut rx_buf, &mut tx_buf);
    tune_tcp(&mut socket);
    let check = matches!(args.mode, Mode::Check(_));

    if let Some(addr) = to {
        let start = Instant::now();
        let timeout = if check { CHECK_TIMEOUT } else { CONNECT_TIMEOUT };
        let Some(r) = or_interrupt(t, with_timeout(timeout, socket.connect((addr, args.port)))).await? else {
            out!(t, "^C\n");
            return Ok(());
        };
        let us = start.elapsed().as_micros();
        let failed = match r {
            Ok(Ok(())) => None,
            Ok(Err(ConnectError::ConnectionReset)) => Some("closed (connection refused)"),
            Ok(Err(_)) => Some("could not connect"),
            Err(_) => Some("no answer (host down, or blocked by a firewall)"),
        };
        match failed {
            Some(e) => out!(t, "nc: {} port {}: {}\n", addr, args.port, e),
            None if check => out!(t, "{} port {}: open ({} ms)\n", addr, args.port, Ms(us)),
            None if t.crlf => {
                out!(t, "[connected to {} port {}; {} or Ctrl-C ends]\n", addr, args.port, ESCAPE_NAME)
            }
            None => {}
        }
        if failed.is_some() || check {
            socket.abort();
            let _ = with_timeout(FLUSH_TIMEOUT, socket.flush()).await;
            return Ok(());
        }
    } else {
        match select(t.wait_interrupt_or_full(), socket.accept(args.port)).await {
            Either::First(r) => {
                r?;
                if t.is_full() {
                    out!(t, "nc: too much input before a connection came\n");
                } else {
                    out!(t, "^C\n");
                }
                return Ok(());
            }
            Either::Second(Err(_)) => {
                out!(t, "nc: could not listen\n");
                return Ok(());
            }
            Either::Second(Ok(())) => {}
        }
        if t.crlf
            && let Some(r) = socket.remote_endpoint()
        {
            out!(t, "[connection from {}; {} or Ctrl-C ends]\n", r, ESCAPE_NAME);
        }
    }

    let mut queue = Deque::new();
    let end = tcp_pump(t, &mut socket, args, &mut queue).await;
    let _ = with_timeout(DRAIN_AT_END, async {
        let (a, b) = queue.as_slices();
        socket.write_all(a).await?;
        socket.write_all(b).await
    })
    .await;
    socket.close();
    // Bounded: the peer may have vanished, or stopped reading.
    if with_timeout(FLUSH_TIMEOUT, socket.flush()).await.is_err() {
        socket.abort();
        let _ = with_timeout(FLUSH_TIMEOUT, socket.flush()).await;
    }
    let end = end?;
    if t.crlf {
        t.restore_modes().await?;
        out!(t, "\n[{}]\n", end);
    }
    Ok(())
}

/// Copy data both ways until the peer closes the connection or the user
/// leaves; returns what happened. Input goes through `queue`, so received
/// data is still shown while the peer does not take any.
async fn tcp_pump<T: Read + Write>(
    t: &mut Term<'_, T>,
    socket: &mut TcpSocket<'_>,
    args: &Args<'_>,
    queue: &mut Deque<u8, QUEUE>,
) -> Result<&'static str, T::Error> {
    let mut input = Input::new(args);
    let mut buf = [0u8; 512];
    let mut eof = false;
    let mut closed = false;
    let mut room_at = Instant::now();
    loop {
        if eof && !closed && queue.is_empty() {
            // Tell the peer that no more follows; its answer still can.
            socket.close();
            closed = true;
        }
        let event = {
            let (mut rx, mut tx) = socket.split();
            let room = QUEUE - queue.len() >= LINE + 2;
            if room {
                room_at = Instant::now();
            }
            let (front, _) = queue.as_slices();
            // On a terminal, keys are read even after the end of the
            // input: Ctrl-C.
            let read = async {
                if room && (!eof || t.crlf) { Input::read(t).await } else { pending().await }
            };
            let send = async {
                if front.is_empty() {
                    pending().await
                } else if room {
                    Ok(tx.write(front).await)
                } else {
                    with_deadline(room_at + STALLED_AFTER, tx.write(front)).await
                }
            };
            // Sending comes before receiving, so input gets through while
            // the peer floods the terminal.
            select3(read, send, rx.read(&mut buf)).await
        };
        match event {
            Either3::First(c) => match input.feed(t, c?).await? {
                Typed::Data(d) if !eof => {
                    for b in d {
                        let _ = queue.push_back(b); // room was checked
                    }
                }
                Typed::Eof => eof = true,
                Typed::Quit => return Ok("connection closed"),
                Typed::Data(_) | Typed::Nothing => {}
            },
            Either3::Second(Ok(Ok(n))) => {
                for _ in 0..n {
                    queue.pop_front();
                }
            }
            Either3::Third(Ok(0)) => return Ok("closed by the other side"),
            Either3::Third(Ok(n)) => t.write_bytes(&buf[..n]).await?,
            Either3::Second(Err(_)) => return Ok("the other side takes no more data"),
            Either3::Second(Ok(Err(_))) | Either3::Third(Err(_)) => return Ok("connection lost"),
        }
    }
}

async fn udp<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: &Args<'_>,
    to: Option<Destination>,
) -> Result<(), T::Error> {
    let mut rx_meta = [PacketMetadata::EMPTY; 8];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx_buf = [0u8; 2 * DATAGRAM];
    let mut tx_buf = [0u8; DATAGRAM];
    let mut socket = UdpSocket::new(ctx.stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    // (Port 0: any free one.)
    if socket.bind(if to.is_some() { 0 } else { args.port }).is_err() {
        out!(t, "nc: could not open the port\n");
        return Ok(());
    }
    // Where input goes: listening, to whoever sent the last datagram.
    let mut peer = to.as_ref().map(|d| IpEndpoint::new(d.addr.into(), args.port));
    // Datagrams from anyone are shown, with their sender.
    let from_anyone = to.as_ref().is_none_or(|d| d.broadcast);
    if t.crlf
        && let Some(p) = peer
    {
        out!(t, "[each line is sent to {} as a datagram; {} or Ctrl-C ends]\n", p, ESCAPE_NAME);
    }

    let mut input = Input::new(args);
    let mut buf = [0u8; DATAGRAM];
    let mut shown_sender = None;
    let mut eof = false;
    // Set at the end of the input.
    let mut quiet_at = None;
    loop {
        let read = async {
            if eof { pending().await } else { Input::read(t).await }
        };
        let quiet = async {
            match quiet_at {
                Some(at) => Timer::at(at).await,
                None => pending().await,
            }
        };
        match select3(read, socket.recv_from(&mut buf), quiet).await {
            Either3::First(c) => match input.feed(t, c?).await? {
                Typed::Data(d) => match peer {
                    Some(p) => {
                        if !matches!(with_timeout(UDP_SEND_TIMEOUT, socket.send_to(&d, p)).await, Ok(Ok(()))) {
                            out!(t, "nc: not sent ({} not reachable)\n", p.addr);
                        }
                    }
                    None => out!(t, "nc: not sent: nobody has sent anything yet\n"),
                },
                Typed::Quit => break,
                Typed::Eof if t.crlf => break,
                Typed::Eof => {
                    eof = true;
                    // Listening goes on until the SSH client is stopped.
                    quiet_at = to.as_ref().map(|_| Instant::now() + UDP_QUIET);
                }
                Typed::Nothing => {}
            },
            Either3::Second(Ok((n, meta))) => {
                let sender = meta.endpoint;
                if from_anyone {
                    if t.crlf && shown_sender != Some(sender) {
                        out!(t, "[from {}]\n", sender);
                        shown_sender = Some(sender);
                    }
                    if to.is_none() {
                        peer = Some(sender);
                    }
                } else if peer != Some(sender) {
                    continue;
                }
                let data = &buf[..n];
                t.write_bytes(data).await?;
                if t.crlf && !data.ends_with(b"\n") {
                    t.write_str("\n").await?;
                }
                if eof {
                    quiet_at = quiet_at.map(|_| Instant::now() + UDP_QUIET);
                }
            }
            Either3::Second(Err(_)) => {} // longer than one frame: cannot happen
            Either3::Third(()) => break,
        }
    }
    let _ = with_timeout(DRAIN_AT_END, socket.flush()).await;
    if t.crlf {
        t.restore_modes().await?;
        out!(t, "\n[closed]\n");
    }
    Ok(())
}
