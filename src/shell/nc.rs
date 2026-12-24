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
/// How long input may be left unread: because the peer takes no data and
/// the queue is full, or because there is no peer yet. The end of the SSH
/// session that runs this `nc` goes unnoticed meanwhile.
const STALLED_AFTER: Duration = Duration::from_secs(120);
/// On a terminal, input is read again (and dropped) after this time, to
/// get at a Ctrl-C behind it.
const DROP_AFTER: Duration = Duration::from_secs(5);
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
/// Without a terminal, a peer that has finished sending may still take
/// data: go on until there has been no input for this long.
const INPUT_QUIET: Duration = Duration::from_secs(1);
/// Largest datagram in one Ethernet frame.
const DATAGRAM: usize = 1472;
/// Without a terminal, input goes into one datagram until it pauses for
/// this long (or the datagram is full): it arrives in small pieces.
const GATHER: Duration = Duration::from_millis(100);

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

    /// Next key, or up to `max` bytes without a terminal; empty at EOF.
    /// May be dropped at any time without losing input.
    async fn read<T: Read>(t: &mut Term<'_, T>, max: usize) -> Result<Chunk, T::Error> {
        let mut c = Chunk::new();
        if t.crlf {
            if let Some(b) = t.read_byte().await? {
                let _ = c.push(b);
            }
        } else {
            let mut buf = [0u8; LINE];
            let n = Read::read(t, &mut buf[..max.min(LINE)]).await?;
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
        let stop = async {
            t.wait_interrupt_or_full().await?;
            if t.is_full() && !t.crlf {
                // A file to send: give the peer some time to connect.
                Timer::after(STALLED_AFTER).await;
            }
            Ok(())
        };
        match select(stop, socket.accept(args.port)).await {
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
    let drained = with_timeout(DRAIN_AT_END, async {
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
        out!(t, "\n[{}]\n", end.as_str());
    } else {
        match end {
            End::Failed(e) => out!(t, "nc: {}\n", e),
            End::PeerClosed if !matches!(drained, Ok(Ok(()))) => {
                out!(t, "nc: closed by the other side before all input was sent\n")
            }
            End::PeerClosed | End::Quit => {}
        }
    }
    Ok(())
}

/// How a TCP connection ended.
enum End {
    Quit,
    PeerClosed,
    Failed(&'static str),
}

impl End {
    fn as_str(&self) -> &'static str {
        match self {
            End::Quit => "connection closed",
            End::PeerClosed => "closed by the other side",
            End::Failed(e) => e,
        }
    }
}

/// Copy data both ways until the peer closes the connection or the user
/// leaves; returns what happened. Input goes through `queue`, so received
/// data is still shown while the peer does not take any.
async fn tcp_pump<T: Read + Write>(
    t: &mut Term<'_, T>,
    socket: &mut TcpSocket<'_>,
    args: &Args<'_>,
    queue: &mut Deque<u8, QUEUE>,
) -> Result<End, T::Error> {
    let mut input = Input::new(args);
    let mut buf = [0u8; 512];
    let mut eof = false;
    let mut closed = false;
    // Without a terminal: the peer has finished sending.
    let mut peer_done = false;
    // Last time the peer took data, or there was room for more input.
    let mut progress_at = Instant::now();
    // On a terminal: input was dropped, so the rest of its line goes too.
    let mut dropping = false;
    loop {
        if eof && !closed && queue.is_empty() {
            // Tell the peer that no more follows; its answer still can.
            socket.close();
            closed = true;
        }
        if closed && peer_done {
            return Ok(End::PeerClosed);
        }
        let room = QUEUE - queue.len() >= LINE + 2;
        if room {
            progress_at = Instant::now();
        }
        let event = {
            let (mut rx, mut tx) = socket.split();
            let (front, _) = queue.as_slices();
            // On a terminal, keys are read even after the end of the
            // input: Ctrl-C.
            let read = async {
                if !t.crlf && (eof || !room) {
                    return pending().await;
                }
                if !room {
                    Timer::at(progress_at + DROP_AFTER).await;
                }
                Input::read(t, LINE).await
            };
            let send = async {
                if front.is_empty() {
                    pending().await
                } else if room {
                    Ok(tx.write(front).await)
                } else {
                    with_deadline(progress_at + STALLED_AFTER, tx.write(front)).await
                }
            };
            let receive = async {
                if !peer_done {
                    rx.read(&mut buf).await
                } else if front.is_empty() {
                    Timer::after(INPUT_QUIET).await;
                    Ok(0)
                } else {
                    pending().await
                }
            };
            // Sending comes before receiving, so input gets through while
            // the peer floods the terminal.
            select3(read, send, receive).await
        };
        match event {
            Either3::First(c) if t.crlf && (dropping || !room) => match c?.first() {
                None | Some(&(CTRL_C | ESCAPE)) => return Ok(End::Quit),
                Some(b) => {
                    if !dropping {
                        dropping = true;
                        input.line = Prompt::new();
                        out!(t, "\nnc: the other side takes no data: input dropped\n");
                    }
                    if room && matches!(b, b'\r' | b'\n') {
                        dropping = false;
                    }
                }
            },
            Either3::First(c) => match input.feed(t, c?).await? {
                Typed::Data(d) if !eof => {
                    for b in d {
                        let _ = queue.push_back(b); // room was checked
                    }
                }
                Typed::Eof => eof = true,
                Typed::Quit => return Ok(End::Quit),
                Typed::Data(_) | Typed::Nothing => {}
            },
            Either3::Second(Ok(Ok(n))) => {
                progress_at = Instant::now();
                for _ in 0..n {
                    queue.pop_front();
                }
            }
            Either3::Third(Ok(0)) if !t.crlf && !peer_done => peer_done = true,
            Either3::Third(Ok(0)) => return Ok(End::PeerClosed),
            Either3::Third(Ok(n)) => t.write_bytes(&buf[..n]).await?,
            Either3::Second(Err(_)) => return Ok(End::Failed("the other side takes no more data")),
            Either3::Second(Ok(Err(_))) | Either3::Third(Err(_)) => return Ok(End::Failed("connection lost")),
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
    // Without a terminal: input for the next datagram.
    let mut out = Vec::<u8, DATAGRAM>::new();
    // Last input or received data.
    let mut active_at = Instant::now();
    loop {
        // When to send `out`, or else to give up or finish.
        let act_at = match (out.is_empty(), peer) {
            (false, Some(_)) if eof || out.is_full() => Some(Instant::MIN),
            (false, Some(_)) => Some(active_at + GATHER),
            (false, None) if out.is_full() => Some(active_at + STALLED_AFTER),
            // Listening goes on until the SSH client is stopped.
            (true, _) if eof && to.is_some() => Some(active_at + UDP_QUIET),
            _ => None,
        };
        let act = async {
            match act_at {
                Some(at) => Timer::at(at).await,
                None => pending().await,
            }
        };
        let read = async {
            if eof || out.is_full() { pending().await } else { Input::read(t, DATAGRAM - out.len()).await }
        };
        match select3(act, read, socket.recv_from(&mut buf)).await {
            Either3::First(()) => match peer {
                _ if out.is_empty() => break,
                Some(p) => {
                    udp_send(t, &socket, &out, p).await?;
                    out.clear();
                    active_at = Instant::now();
                }
                None => {
                    out!(t, "nc: too much input before a datagram came\n");
                    break;
                }
            },
            Either3::Second(c) if !t.crlf => {
                let c = c?;
                eof = c.is_empty();
                let _ = out.extend_from_slice(&c); // `read` got no more than fits
                active_at = Instant::now();
            }
            Either3::Second(c) => match input.feed(t, c?).await? {
                Typed::Data(d) => match peer {
                    Some(p) => udp_send(t, &socket, &d, p).await?,
                    None => out!(t, "nc: not sent: nobody has sent anything yet\n"),
                },
                Typed::Quit | Typed::Eof => break,
                Typed::Nothing => {}
            },
            Either3::Third(Ok((n, meta))) => {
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
                    active_at = Instant::now();
                }
            }
            Either3::Third(Err(_)) => {} // longer than one frame: cannot happen
        }
    }
    let _ = with_timeout(DRAIN_AT_END, socket.flush()).await;
    if t.crlf {
        t.restore_modes().await?;
        out!(t, "\n[closed]\n");
    }
    Ok(())
}

/// Send one datagram, or tell that it could not be sent.
async fn udp_send<T: Read + Write>(
    t: &mut Term<'_, T>,
    socket: &UdpSocket<'_>,
    data: &[u8],
    to: IpEndpoint,
) -> Result<(), T::Error> {
    if !matches!(with_timeout(UDP_SEND_TIMEOUT, socket.send_to(data, to)).await, Ok(Ok(()))) {
        out!(t, "nc: not sent ({} not reachable)\n", to.addr);
    }
    Ok(())
}
