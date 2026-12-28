//! SSH client: `ssh [-p port] [-l user] [user@]host [command...]`.
//!
//! Runs inside a shell (SSH session or local console) and connects that
//! terminal to a remote host. Authentication tries the board's own client
//! key first (`clientkey` prints it), then asks for a password.
//! Host keys are trusted on first use and remembered in flash (`knownhosts`).

use core::cell::Cell;
use core::pin::pin;

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Timer, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use heapless::{Deque, String, Vec};
use sunset::{CliEvent, PubKey, SignKey};
use sunset_async::{ChanInOut, ProgressHolder, SSHClient};
use term_core::serial::{ESCAPE_NAME, split_escape};
use term_core::sshargs::{self, Target};
use zeroize::Zeroize;

use crate::config::{KnownHost, PASSWORD_MAX};
use crate::ctx::{Ctx, FLUSH_TIMEOUT, TCP_BUF, tune_tcp};
use crate::hostkey::fingerprint;
use crate::shell::{Term, read_line};

const MAX_PASSWORD_PROMPTS: u32 = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Keys waiting for the remote host to accept them.
const TO_REMOTE_QUEUE: usize = 512;
/// Longest wait at the end for queued keys to be sent.
const DRAIN_AT_END: Duration = Duration::from_millis(500);
/// After the server closed the connection: time to take the last data out
/// of sunset, which drops it once it has seen the end of the stream.
const EOF_DELAY: Duration = Duration::from_millis(500);
/// Then the longest time to finish showing what was received.
const SHOW_AT_END: Duration = Duration::from_secs(2);
const PTY_TERM: &str = "xterm-256color";

enum Fail<E> {
    Ssh(sunset::Error),
    Term(E),
}

impl<E> From<sunset::Error> for Fail<E> {
    fn from(e: sunset::Error) -> Self {
        Fail::Ssh(e)
    }
}

/// The shell's terminal, shared between the protocol loop and the data pump.
type SharedTerm<'t, 'io, T> = Mutex<NoopRawMutex, &'t mut Term<'io, T>>;

pub async fn run<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let target = match sshargs::parse(args, crate::ssh::USER) {
        Ok(t) => t,
        Err(e) => {
            t.print(format_args!("ssh: {}\n{}\n", e, sshargs::USAGE)).await?;
            return Ok(());
        }
    };

    // Whenever no session comes about, what was typed meanwhile is dropped:
    // it may be the password, and the shell would show and run it.
    let Some(addr) = ctx.resolve(target.host).await else {
        t.print(format_args!("ssh: could not resolve hostname {}\n", target.host)).await?;
        return t.discard_typed().await;
    };

    // For the remote pty: the window may have changed since the shell started,
    // and a single command (`ssh -t board ssh host`) has not asked yet.
    t.probe_size().await?;

    let mut rx_tcp = [0u8; TCP_BUF];
    let mut tx_tcp = [0u8; TCP_BUF];
    let mut socket = TcpSocket::new(ctx.stack, &mut rx_tcp, &mut tx_tcp);
    tune_tcp(&mut socket);
    match with_timeout(CONNECT_TIMEOUT, socket.connect((addr, target.port))).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            t.print(format_args!("ssh: connect to {} port {}: {:?}\n", target.host, target.port, Dbg(e))).await?;
            return t.discard_typed().await;
        }
        Err(_) => {
            t.print(format_args!("ssh: connect to {} port {}: timed out\n", target.host, target.port)).await?;
            return t.discard_typed().await;
        }
    }

    let session_open = Cell::new(false);
    let outcome = session(t, ctx, &target, &mut socket, &session_open).await;
    socket.abort();
    // Bounded: a vanished peer would keep flush() (and this shell) waiting.
    let _ = with_timeout(FLUSH_TIMEOUT, socket.flush()).await;

    // The remote program may have left modes set (scroll region, hidden
    // cursor, line-drawing charset...), e.g. when left with the escape key.
    t.restore_modes().await?;
    match outcome {
        Ok(msg) => t.print(format_args!("\nConnection to {} closed{}.\n", target.host, Msg(msg))).await,
        Err(Fail::Term(e)) => Err(e),
        Err(Fail::Ssh(e)) => t.print(format_args!("\nssh: {}: {:?}\n", target.host, Dbg(e))).await,
    }?;
    if session_open.get() { Ok(()) } else { t.discard_typed().await }
}

/// Runs the SSH protocol. Returns a short note for the closing message.
async fn session<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    target: &Target<'_>,
    socket: &mut TcpSocket<'_>,
    session_open: &Cell<bool>,
) -> Result<Note, Fail<T::Error>> {
    let mut ssh_rx = [0u8; 2048];
    let mut ssh_tx = [0u8; 2048];
    let cli = SSHClient::new(&mut ssh_rx, &mut ssh_tx);

    // The terminal is used by the event loop (host key / password prompts)
    // until the session opens, then exclusively by the data pump.
    let (cols, rows) = (t.cols() as u32, t.rows() as u32);
    let term: SharedTerm<'_, '_, T> = Mutex::new(t);
    let launch = Channel::<NoopRawMutex, ChanInOut<'_>, 1>::new();
    let note = Cell::new(Note::None);
    // Host key the user accepted for this connection, so a re-key with the
    // same key works even if it could not be saved to `knownhosts`.
    let accepted = Cell::new(None);
    let client_key = SignKey::Ed25519(ctx.config.with(crate::config::client_key));

    let prog_loop = async {
        let mut io: Option<ChanInOut<'_>> = None;
        let mut pubkey_offered = false;
        let mut password_prompts = 0u32;
        loop {
            let mut ph = ProgressHolder::new();
            match cli.progress(&mut ph).await? {
                CliEvent::Hostkey(h) => {
                    let accept = match h.hostkey()? {
                        PubKey::Ed25519(k) => {
                            check_hostkey(&term, ctx, target, &k.key.0, session_open.get(), &accepted, &note).await?
                        }
                        _ => {
                            note.set(Note::UnsupportedHostKey);
                            false
                        }
                    };
                    if accept { h.accept() } else { h.reject() }?;
                }
                CliEvent::Banner(b) => {
                    if let Ok(text) = b.banner() {
                        print_banner(&term, text).await.map_err(Fail::Term)?;
                    }
                }
                CliEvent::Username(u) => u.username(target.user)?,
                CliEvent::Pubkey(p) => {
                    if !pubkey_offered {
                        pubkey_offered = true;
                        p.pubkey(client_key.clone())?
                    } else {
                        p.skip()?
                    }
                }
                CliEvent::AgentSign(k) => k.skip()?,
                CliEvent::Password(p) => {
                    if password_prompts >= MAX_PASSWORD_PROMPTS {
                        note.set(Note::AuthFailed);
                        p.skip()?;
                        continue;
                    }
                    password_prompts += 1;
                    match ask_password(&term, target).await.map_err(Fail::Term)? {
                        Some(mut pw) => {
                            let r = p.password(pw.as_str());
                            pw.as_mut_str().zeroize();
                            r?;
                        }
                        None => {
                            note.set(Note::Cancelled);
                            p.skip()?;
                        }
                    }
                }
                CliEvent::Authenticated => {
                    // Release the session lock so we can open a channel.
                    drop(ph);
                    io = Some(cli.open_session_pty().await?);
                }
                CliEvent::SessionOpened(mut opener) => {
                    opener.pty(pty_request(cols, rows))?;
                    if target.command.is_empty() { opener.shell() } else { opener.exec(target.command.as_str()) }?;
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
        pump(&mut t, &mut io, target, &note).await
    };

    let (rsock, mut wsock) = socket.split();
    let mut rsock = LateEof(rsock);
    let run = cli.run(&mut rsock, &mut wsock);
    let mut pump = pin!(pump);
    // (`let`: drops `run` and `prog_loop`, and the locks they hold.)
    let ended = select(run, select(prog_loop, pump.as_mut())).await;
    let (r, pumping) = match ended {
        Either::First(r) => (r.map_err(Fail::Ssh), true),
        Either::Second(Either::First(r)) => (r, true),
        Either::Second(Either::Second(r)) => (r, false),
    };
    // The connection ended while the pump may still be showing the last
    // output on a slow terminal: let it finish.
    if pumping
        && session_open.get()
        && let Ok(Err(e @ Fail::Term(_))) = with_timeout(SHOW_AT_END, pump).await
    {
        return Err(e);
    }
    // A closed connection after a normal exit is not an error.
    match (r, note.get()) {
        // We already know why it ended (exit status, escape, auth failure...).
        (Err(Fail::Ssh(_)), n) if !matches!(n, Note::None) => Ok(n),
        (Err(e), _) => Err(e),
        (Ok(()), n) => Ok(n),
    }
}

/// Socket reader that reports the end of the stream a little late.
struct LateEof<R>(R);

impl<R: ErrorType> ErrorType for LateEof<R> {
    type Error = R::Error;
}

impl<R: Read> Read for LateEof<R> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, R::Error> {
        let n = self.0.read(buf).await?;
        if n == 0 && !buf.is_empty() {
            Timer::after(EOF_DELAY).await;
        }
        Ok(n)
    }
}

fn pty_request(cols: u32, rows: u32) -> sunset::Pty {
    sunset::Pty {
        term: String::try_from(PTY_TERM).unwrap_or_default(),
        cols,
        rows,
        width: 0,
        height: 0,
        modes: Vec::new(),
    }
}

/// Show the server's banner, without control characters.
async fn print_banner<T: Read + Write>(term: &SharedTerm<'_, '_, T>, text: &str) -> Result<(), T::Error> {
    let mut t = term.lock().await;
    for c in text.chars().filter(|c| *c == '\n' || !c.is_control()) {
        let mut s = [0u8; 4];
        t.write_str(c.encode_utf8(&mut s)).await?;
    }
    Ok(())
}

/// Prompt for the remote password. None if the user cancelled.
async fn ask_password<T: Read + Write>(
    term: &SharedTerm<'_, '_, T>,
    target: &Target<'_>,
) -> Result<Option<String<PASSWORD_MAX>>, T::Error> {
    let mut t = term.lock().await;
    t.print(format_args!("{}@{}'s password: ", target.user, target.host)).await?;
    read_line::<T, PASSWORD_MAX>(&mut t, false).await
}

/// Copy data between the terminal and the session channel until either side
/// closes or the user presses the escape key.
///
/// Keys go through a queue, so remote output is still read while they wait
/// for the SSH window: the packet that opens the window may be behind it.
async fn pump<T: Read + Write>(
    t: &mut Term<'_, T>,
    io: &mut ChanInOut<'_>,
    target: &Target<'_>,
    note: &Cell<Note>,
) -> Result<(), Fail<T::Error>> {
    t.print(format_args!("[connected to {}; {} disconnects]\n", target.host, ESCAPE_NAME))
        .await
        .map_err(Fail::Term)?;
    let mut from_term = [0u8; 256];
    let mut from_remote = [0u8; 512];
    let mut queue = Deque::<u8, TO_REMOTE_QUEUE>::new();
    // A second handle of the channel, to read and write at the same time.
    let mut tx = io.clone();
    loop {
        let room = TO_REMOTE_QUEUE - queue.len();
        let (front, _) = queue.as_slices();
        // Through `Term` (not `t.io`): keys typed ahead of the session come first.
        let term_read = async {
            if room == 0 {
                core::future::pending().await
            } else {
                Read::read(t, &mut from_term[..room.min(256)]).await
            }
        };
        let send = async {
            if front.is_empty() {
                core::future::pending().await
            } else {
                tx.write(front).await
            }
        };
        // Sending comes before reading, so keys (Ctrl-C) get through while
        // the remote side floods the terminal.
        match select3(term_read, send, io.read(&mut from_remote)).await {
            Either3::First(r) => {
                let n = r.map_err(Fail::Term)?;
                let (data, escaped) = split_escape(&from_term[..n]);
                for &b in data {
                    let _ = queue.push_back(b); // room was checked
                }
                if n == 0 || escaped {
                    let _ = with_timeout(DRAIN_AT_END, async {
                        let (a, b) = queue.as_slices();
                        tx.write_all(a).await?;
                        tx.write_all(b).await
                    })
                    .await;
                }
                if n == 0 {
                    return Ok(());
                }
                if escaped {
                    // Keys typed after the escape key go back to the shell.
                    t.unread(n - data.len() - 1);
                    if !matches!(note.get(), Note::Exit(_)) {
                        note.set(Note::Escaped);
                    }
                    return Ok(());
                }
            }
            Either3::Second(r) => match r {
                Ok(n) => {
                    for _ in 0..n {
                        queue.pop_front();
                    }
                }
                Err(_) => return Ok(()), // remote closed the channel
            },
            Either3::Third(r) => match r {
                Ok(n) if n > 0 => t.raw(&from_remote[..n]).await.map_err(Fail::Term)?,
                _ => return Ok(()), // remote closed the channel
            },
        }
    }
}

/// Trust-on-first-use host key check against `knownhosts` in flash.
async fn check_hostkey<T: Read + Write>(
    term: &SharedTerm<'_, '_, T>,
    ctx: &Ctx,
    target: &Target<'_>,
    key: &[u8; 32],
    session_open: bool,
    accepted: &Cell<Option<[u8; 32]>>,
    note: &Cell<Note>,
) -> Result<bool, Fail<T::Error>> {
    if accepted.get() == Some(*key) {
        return Ok(true);
    }
    let known = ctx.config.with(|s| s.known_host(target.host, target.port).map(|h| h.key));
    let fp = fingerprint(key);
    match known {
        Some(k) if k == *key => {
            accepted.set(Some(*key));
            return Ok(true);
        }
        Some(_) => {
            note.set(Note::HostKeyChanged);
            if session_open {
                // Re-key with a different key mid-session: refuse silently,
                // the data pump owns the terminal.
                return Ok(false);
            }
            let mut t = term.lock().await;
            warn_changed(&mut t, target, &fp).await.map_err(Fail::Term)?;
            return Ok(false);
        }
        None if session_open => return Ok(false),
        None => {}
    }

    let mut t = term.lock().await;
    // A password typed ahead is not the answer, and would be shown.
    t.discard_typed().await.map_err(Fail::Term)?;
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
            // Another session may have added the host during the question.
            match s.known_host(&entry.host, entry.port) {
                Some(h) if h.key == entry.key => Err(NotAdded::Known),
                Some(_) => Err(NotAdded::Changed),
                None => s.known_hosts.push(entry).map_err(|_| NotAdded::Full),
            }
        })
        .await;
    if let Ok(Err(NotAdded::Changed)) = saved {
        note.set(Note::HostKeyChanged);
        warn_changed(&mut t, target, &fp).await.map_err(Fail::Term)?;
        return Ok(false);
    }
    accepted.set(Some(*key));
    match saved {
        Ok(Ok(())) => {
            t.print(format_args!("Warning: Permanently added '{}' (ED25519) to the list of known hosts.\n", target.host))
                .await
        }
        Ok(Err(NotAdded::Known | NotAdded::Changed)) => Ok(()),
        Ok(Err(NotAdded::Full)) => t.write_str("Warning: known hosts list is full; key not saved ('knownhosts del').\n").await,
        Err(_) => t.write_str("Warning: could not save the host key to flash.\n").await,
    }
    .map_err(Fail::Term)?;
    Ok(true)
}

/// Why an accepted host key was not added to `knownhosts`.
enum NotAdded {
    /// It is there already.
    Known,
    /// The host is there with a different key.
    Changed,
    Full,
}

async fn warn_changed<T: Read + Write>(
    t: &mut Term<'_, T>,
    target: &Target<'_>,
    fingerprint: &str,
) -> Result<(), T::Error> {
    t.print(format_args!(
        "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
         @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
         @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
         The ED25519 host key for {} has changed.\n\
         New fingerprint: {}\n\
         If this is expected, remove the old entry with 'knownhosts del'.\n",
        target.host, fingerprint
    ))
    .await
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
