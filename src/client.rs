//! SSH client: `ssh [-p port] [-l user] [user@]host [command...]`.
//!
//! Runs inside a shell (SSH session or local console) and connects that
//! terminal to a remote host. Authentication tries the board's own client
//! key first (`clientkey` prints it), then asks for a password.
//! Host keys are trusted on first use and remembered in flash (`knownhosts`).

use core::cell::Cell;

use embassy_futures::select::{Either, select};
use embassy_net::IpAddress;
use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, with_timeout};
use embedded_io_async::{Read, Write};
use heapless::{String, Vec};
use sunset::{CliEvent, PubKey, SignKey};
use sunset_async::{ChanInOut, ProgressHolder, SSHClient};
use zeroize::Zeroize;

use crate::config::{HOST_MAX, KnownHost, PASSWORD_MAX};
use crate::ctx::Ctx;
use crate::hostkey::fingerprint;
use crate::shell::{Term, read_line};
use crate::uart::{ESCAPE, ESCAPE_NAME};

const CMD_MAX: usize = 128;
const MAX_PASSWORD_PROMPTS: u32 = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

enum Fail<E> {
    Ssh(sunset::Error),
    Term(E),
}

/// Parsed command line.
struct Target<'a> {
    user: &'a str,
    host: &'a str,
    port: u16,
    command: String<CMD_MAX>,
}

fn parse_args<'a>(mut args: impl Iterator<Item = &'a str>, default_user: &'a str) -> Result<Target<'a>, &'static str> {
    let mut port = 22u16;
    let mut user: Option<&str> = None;
    let dest = loop {
        match args.next() {
            Some("-p") => port = args.next().and_then(|p| p.parse().ok()).ok_or("-p needs a port number")?,
            Some("-l") => user = Some(args.next().ok_or("-l needs a user name")?),
            Some(a) if a.starts_with('-') => return Err("unknown option"),
            Some(a) => break a,
            None => return Err("missing destination"),
        }
    };
    let (user, host) = match dest.split_once('@') {
        Some((u, h)) => (u, h),
        None => (user.unwrap_or(default_user), dest),
    };
    if host.is_empty() || host.len() > HOST_MAX || user.is_empty() {
        return Err("bad destination");
    }
    let mut command = String::new();
    for (i, a) in args.enumerate() {
        if (i > 0 && command.push(' ').is_err()) || command.push_str(a).is_err() {
            return Err("command too long");
        }
    }
    Ok(Target { user, host, port, command })
}

pub async fn run<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let target = match parse_args(args, crate::ssh::USER) {
        Ok(t) => t,
        Err(e) => {
            t.print(format_args!("ssh: {}\nusage: ssh [-p port] [-l user] [user@]host [command...]\n", e)).await?;
            return Ok(());
        }
    };

    // Resolve.
    let addr: IpAddress = match target.host.parse::<core::net::Ipv4Addr>() {
        Ok(ip) => IpAddress::Ipv4(ip),
        Err(_) => match ctx.stack.dns_query(target.host, DnsQueryType::A).await {
            Ok(v) if !v.is_empty() => v[0],
            _ => {
                t.print(format_args!("ssh: could not resolve hostname {}\n", target.host)).await?;
                return Ok(());
            }
        },
    };

    // Connect.
    let mut rx_tcp = [0u8; 1600];
    let mut tx_tcp = [0u8; 1600];
    let mut socket = TcpSocket::new(ctx.stack, &mut rx_tcp, &mut tx_tcp);
    socket.set_nagle_enabled(false);
    socket.set_keep_alive(Some(Duration::from_secs(30)));
    socket.set_timeout(Some(Duration::from_secs(120)));
    match with_timeout(CONNECT_TIMEOUT, socket.connect((addr, target.port))).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            t.print(format_args!("ssh: connect to {} port {}: {:?}\n", target.host, target.port, Dbg(e))).await?;
            return Ok(());
        }
        Err(_) => {
            t.print(format_args!("ssh: connect to {} port {}: timed out\n", target.host, target.port)).await?;
            return Ok(());
        }
    }

    let outcome = session(t, ctx, &target, &mut socket).await;
    socket.abort();
    let _ = socket.flush().await;

    match outcome {
        Ok(msg) => t.print(format_args!("\nConnection to {} closed{}.\n", target.host, Msg(msg))).await,
        Err(Fail::Term(e)) => Err(e),
        Err(Fail::Ssh(e)) => t.print(format_args!("\nssh: {}: {:?}\n", target.host, Dbg(e))).await,
    }
}

/// Runs the SSH protocol. Returns a short note for the closing message.
async fn session<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    target: &Target<'_>,
    socket: &mut TcpSocket<'_>,
) -> Result<Note, Fail<T::Error>> {
    let mut ssh_rx = [0u8; 2048];
    let mut ssh_tx = [0u8; 2048];
    let cli = SSHClient::new(&mut ssh_rx, &mut ssh_tx);

    // The terminal is used by the event loop (host key / password prompts)
    // until the session opens, then exclusively by the data pump.
    let term = Mutex::<NoopRawMutex, &mut Term<'_, T>>::new(t);
    let launch = Channel::<NoopRawMutex, ChanInOut<'_>, 1>::new();
    let note = Cell::new(Note::None);
    let session_open = Cell::new(false);
    let client_key = SignKey::Ed25519(ctx.config.with(|s| s.client_key()));

    let prog_loop = async {
        let mut io: Option<ChanInOut<'_>> = None;
        let mut pubkey_offered = false;
        let mut password_prompts = 0u32;
        loop {
            let mut ph = ProgressHolder::new();
            let ev = cli.progress(&mut ph).await.map_err(Fail::Ssh)?;
            match ev {
                CliEvent::Hostkey(h) => {
                    let key = match h.hostkey().map_err(Fail::Ssh)? {
                        PubKey::Ed25519(k) => Some(k.key.0),
                        _ => None,
                    };
                    let accept = match key {
                        Some(key) => check_hostkey(&term, ctx, target, &key, session_open.get(), &note).await?,
                        None => {
                            note.set(Note::UnsupportedHostKey);
                            false
                        }
                    };
                    if accept { h.accept() } else { h.reject() }.map_err(Fail::Ssh)?;
                }
                CliEvent::Banner(b) => {
                    if let Ok(text) = b.banner() {
                        let mut t = term.lock().await;
                        for c in text.chars().filter(|c| *c == '\n' || !c.is_control()) {
                            let mut s = [0u8; 4];
                            t.write_str(c.encode_utf8(&mut s)).await.map_err(Fail::Term)?;
                        }
                    }
                }
                CliEvent::Username(u) => u.username(target.user).map_err(Fail::Ssh)?,
                CliEvent::Pubkey(p) => {
                    if !pubkey_offered {
                        pubkey_offered = true;
                        p.pubkey(client_key.clone())
                    } else {
                        p.skip()
                    }
                    .map_err(Fail::Ssh)?
                }
                CliEvent::AgentSign(k) => k.skip().map_err(Fail::Ssh)?,
                CliEvent::Password(p) => {
                    if password_prompts >= MAX_PASSWORD_PROMPTS {
                        note.set(Note::AuthFailed);
                        p.skip().map_err(Fail::Ssh)?;
                        continue;
                    }
                    password_prompts += 1;
                    let mut t = term.lock().await;
                    t.print(format_args!("{}@{}'s password: ", target.user, target.host)).await.map_err(Fail::Term)?;
                    let pw = read_line::<T, PASSWORD_MAX>(&mut t, false).await.map_err(Fail::Term)?;
                    drop(t);
                    match pw {
                        Some(mut pw) => {
                            let r = p.password(pw.as_str());
                            pw.as_mut_str().zeroize();
                            r.map_err(Fail::Ssh)?;
                        }
                        None => {
                            note.set(Note::Cancelled);
                            p.skip().map_err(Fail::Ssh)?;
                        }
                    }
                }
                CliEvent::Authenticated => {
                    // Release the session lock so we can open a channel.
                    drop(ph);
                    io = Some(cli.open_session_pty().await.map_err(Fail::Ssh)?);
                }
                CliEvent::SessionOpened(mut opener) => {
                    let pty = sunset::Pty {
                        term: String::try_from("xterm-256color").unwrap_or_default(),
                        cols: 80,
                        rows: 24,
                        width: 0,
                        height: 0,
                        modes: Vec::new(),
                    };
                    opener.pty(pty).map_err(Fail::Ssh)?;
                    if target.command.is_empty() {
                        opener.shell()
                    } else {
                        opener.exec(target.command.as_str())
                    }
                    .map_err(Fail::Ssh)?;
                    if let Some(io) = io.take() {
                        session_open.set(true);
                        let _ = launch.try_send(io);
                    }
                }
                CliEvent::SessionExit(ex) => {
                    if let sunset::CliSessionExit::Status(code) = ex {
                        note.set(Note::Exit(code));
                    }
                }
                CliEvent::Defunct => return Ok::<_, Fail<T::Error>>(()),
                CliEvent::PollAgain => {}
            }
        }
    };

    let pump = async {
        let mut io = launch.receive().await;
        let mut t = term.lock().await;
        t.print(format_args!("[connected to {}; {} disconnects]\n", target.host, ESCAPE_NAME))
            .await
            .map_err(Fail::Term)?;
        let mut from_term = [0u8; 256];
        let mut from_remote = [0u8; 512];
        loop {
            match select(t.io.read(&mut from_term), io.read(&mut from_remote)).await {
                Either::First(r) => {
                    let n = r.map_err(Fail::Term)?;
                    if n == 0 {
                        return Ok(());
                    }
                    let data = &from_term[..n];
                    let (data, escaped) = match data.iter().position(|&b| b == ESCAPE) {
                        Some(p) => (&data[..p], true),
                        None => (data, false),
                    };
                    if !data.is_empty() && io.write_all(data).await.is_err() {
                        return Ok(());
                    }
                    if escaped {
                        if !matches!(note.get(), Note::Exit(_)) {
                            note.set(Note::Escaped);
                        }
                        return Ok(());
                    }
                }
                Either::Second(r) => match r {
                    Ok(n) if n > 0 => t.raw(&from_remote[..n]).await.map_err(Fail::Term)?,
                    _ => return Ok(()), // remote closed the channel
                },
            }
        }
    };

    let (mut rsock, mut wsock) = socket.split();
    let run = cli.run(&mut rsock, &mut wsock);
    let r = match select(run, select(prog_loop, pump)).await {
        Either::First(r) => r.map_err(Fail::Ssh),
        Either::Second(Either::First(r)) => r,
        Either::Second(Either::Second(r)) => r,
    };
    // A closed connection after a normal exit is not an error.
    match (r, note.get()) {
        // We already know why it ended (exit status, escape, auth failure...).
        (Err(Fail::Ssh(_)), n) if !matches!(n, Note::None) => Ok(n),
        (Err(e), _) => Err(e),
        (Ok(()), n) => Ok(n),
    }
}

/// Trust-on-first-use host key check against `knownhosts` in flash.
async fn check_hostkey<T: Read + Write>(
    term: &Mutex<NoopRawMutex, &mut Term<'_, T>>,
    ctx: &Ctx,
    target: &Target<'_>,
    key: &[u8; 32],
    session_open: bool,
    note: &Cell<Note>,
) -> Result<bool, Fail<T::Error>> {
    let known = ctx.config.with(|s| s.known_host(target.host, target.port).map(|h| h.key));
    let fp = fingerprint(key);
    match known {
        Some(k) if k == *key => return Ok(true),
        Some(_) => {
            note.set(Note::HostKeyChanged);
            if session_open {
                // Re-key with a different key mid-session: refuse silently,
                // the data pump owns the terminal.
                return Ok(false);
            }
            let mut t = term.lock().await;
            t.print(format_args!(
                "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                 @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                 @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                 The ED25519 host key for {} has changed.\n\
                 New fingerprint: {}\n\
                 If this is expected, remove the old entry with 'knownhosts del'.\n",
                target.host,
                fp.as_str()
            ))
            .await
            .map_err(Fail::Term)?;
            return Ok(false);
        }
        None if session_open => return Ok(false),
        None => {}
    }

    let mut t = term.lock().await;
    t.print(format_args!(
        "The authenticity of host '{}' can't be established.\n\
         ED25519 key fingerprint is {}.\n\
         Are you sure you want to continue connecting (yes/no)? ",
        target.host,
        fp.as_str()
    ))
    .await
    .map_err(Fail::Term)?;
    let answer = read_line::<T, 8>(&mut t, true).await.map_err(Fail::Term)?;
    if answer.as_deref() != Some("yes") {
        note.set(Note::HostKeyRejected);
        return Ok(false);
    }

    let entry = KnownHost {
        host: String::try_from(target.host).unwrap_or_default(),
        port: target.port,
        key: *key,
    };
    let saved = ctx
        .config
        .update(|s| {
            s.known_hosts.retain(|h| !(h.port == entry.port && h.host.eq_ignore_ascii_case(&entry.host)));
            s.known_hosts.push(entry).map_err(|_| ())
        })
        .await;
    match saved {
        Ok(Ok(())) => {
            t.print(format_args!("Warning: Permanently added '{}' (ED25519) to the list of known hosts.\n", target.host))
                .await
                .map_err(Fail::Term)?;
        }
        Ok(Err(())) => {
            t.print(format_args!("Warning: known hosts list is full; key not saved ('knownhosts del').\n"))
                .await
                .map_err(Fail::Term)?;
        }
        Err(_) => {
            t.print(format_args!("Warning: could not save the host key to flash.\n")).await.map_err(Fail::Term)?;
        }
    }
    Ok(true)
}

#[derive(Clone, Copy)]
enum Note {
    None,
    Exit(u32),
    Escaped,
    Cancelled,
    AuthFailed,
    HostKeyRejected,
    HostKeyChanged,
    UnsupportedHostKey,
}

struct Msg(Note);
impl core::fmt::Display for Msg {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Note::None => Ok(()),
            Note::Exit(c) => write!(f, " (exit status {})", c),
            Note::Escaped => write!(f, " (disconnected by {})", ESCAPE_NAME),
            Note::Cancelled => write!(f, " (cancelled)"),
            Note::AuthFailed => write!(f, " (authentication failed)"),
            Note::HostKeyRejected => write!(f, " (host key not accepted)"),
            Note::HostKeyChanged => write!(f, " (HOST KEY CHANGED, refused)"),
            Note::UnsupportedHostKey => write!(f, " (server has no ed25519 host key)"),
        }
    }
}

/// `core::fmt::Debug` adapter for error values in messages.
struct Dbg<D>(D);
impl<D: core::fmt::Debug> core::fmt::Debug for Dbg<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}
