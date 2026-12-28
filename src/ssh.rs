//! SSH server (sunset) — one task per concurrent session.

use core::cell::{Cell, RefCell};
use core::fmt::Write as _;
use core::pin::pin;

use defmt::{Debug2Format, info, warn};
use embassy_futures::select::{Either, Either4, select, select4};
use embassy_net::IpEndpoint;
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use heapless::String;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use sunset::{ChanHandle, PubKey, ServEvent};
use sunset_async::{ProgressHolder, SSHServer};

use crate::config::PASSWORD_MAX;
use crate::ctx::{self, Ctx, FLUSH_TIMEOUT, MAX_SESSIONS, SessionInfo, TCP_BUF, UserName, tune_tcp};
use crate::duplex::{Duplex, Hangup};
use crate::shell;

const SSH_PORT: u16 = 22;

/// Login user name, fixed at build time. The initial password also comes
/// from the build; `passwd` replaces it with a hash stored in flash.
///   $env:SSH_USER="admin"; $env:SSH_PASSWORD="..."; cargo run --release
pub const USER: &str = match option_env!("SSH_USER") {
    Some(u) => u,
    None => "admin",
};
const PASSWORD: &str = match option_env!("SSH_PASSWORD") {
    Some(p) => p,
    None => "stm32h7",
};
/// True when the firmware was built without `SSH_PASSWORD`.
pub const DEFAULT_PASSWORD: bool = option_env!("SSH_PASSWORD").is_none();

// Stop the build for values nobody could log in with: sunset drops clients
// with longer user names, and the prompts take only ASCII up to a limit.
const _: () = {
    assert!(!USER.is_empty(), "SSH_USER is empty");
    assert!(USER.len() <= sunset::config::MAX_USERNAME, "SSH_USER is too long (at most 31 characters)");
    assert!(is_typeable(USER), "SSH_USER may contain only printable ASCII characters");
    assert!(!PASSWORD.is_empty(), "SSH_PASSWORD is empty");
    assert!(PASSWORD.len() <= PASSWORD_MAX, "SSH_PASSWORD is too long (at most 64 characters)");
    assert!(is_typeable(PASSWORD), "SSH_PASSWORD may contain only printable ASCII characters");
};

const fn is_typeable(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !matches!(b[i], 0x20..=0x7E) {
            return false;
        }
        i += 1;
    }
    true
}

/// Wrong passwords allowed per connection before disconnecting.
const MAX_AUTH_FAILURES: u32 = 3;
/// Delay after each failed password, to slow down guessing.
const AUTH_FAIL_DELAY: Duration = Duration::from_secs(1);

pub const EXEC_MAX: usize = 128;

/// Constant-time string comparison. Compares SHA-256 digests, because
/// comparing the strings directly returns early on different lengths and
/// so reveals the length of the secret.
fn ct_str_eq(a: &str, b: &str) -> bool {
    let (da, db) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    da.as_slice().ct_eq(db.as_slice()).into()
}

/// Check a password against flash settings (or the build-time default),
/// regardless of whether password login over SSH is enabled.
pub(crate) fn password_matches(ctx: &Ctx, password: &str) -> bool {
    // Copy out first: PBKDF2 takes ~0.1 s and must not run inside the
    // critical section of the settings lock.
    let hash = ctx.config.with(|s| s.password.clone());
    match hash {
        Some(h) => h.verify(password),
        None => {
            // Same PBKDF2 cost as a stored hash, so the response time does
            // not tell whether a password has been set with `passwd`.
            core::hint::black_box(crate::config::PwHash::with_salt(password, [0; 16]));
            ct_str_eq(password, PASSWORD)
        }
    }
}

/// SSH password login: password must match and password auth be enabled.
fn password_ok(ctx: &Ctx, password: &str) -> bool {
    let enabled = ctx.config.with(|s| s.password_auth);
    password_matches(ctx, password) & enabled
}

pub(crate) fn user_matches(user: &str) -> bool {
    ct_str_eq(user, USER)
}

/// Time for the last output to reach the client before the connection is
/// cut (see the end of `app` in `session`).
const CLOSE_GRACE: Duration = Duration::from_secs(3);
/// Time from TCP accept until a shell or command has started. Without it,
/// idle connections (before login, or logged in without a session, e.g.
/// `ssh -N`) could hold every session slot: sunset has no auth timeout,
/// and TCP keepalive does not end a live but silent peer. With only
/// `MAX_SESSIONS` slots this is short, just enough for a first host-key
/// prompt and a password; someone who keeps reconnecting still gets them.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// After the connection is gone: time for the shell to end by itself and
/// close its own connections (`ssh`, `nc`: up to 2.5 s).
const HANGUP_GRACE: Duration = Duration::from_secs(3);

pub enum Request {
    Shell,
    Exec(String<EXEC_MAX>),
}

#[embassy_executor::task(pool_size = MAX_SESSIONS)]
pub async fn ssh_task(ctx: &'static Ctx, slot: usize) -> ! {
    let mut rx_tcp = [0u8; TCP_BUF];
    let mut tx_tcp = [0u8; TCP_BUF];

    loop {
        let mut socket = TcpSocket::new(ctx.stack, &mut rx_tcp, &mut tx_tcp);
        tune_tcp(&mut socket);

        if let Err(e) = socket.accept(SSH_PORT).await {
            warn!("[ssh{}] accept error: {:?}", slot, e);
            Timer::after_millis(100).await;
            continue;
        }
        let remote = socket.remote_endpoint();
        info!("[ssh{}] connection from {:?}", slot, remote);

        match session(ctx, slot, remote, &mut socket).await {
            Ok(()) => info!("[ssh{}] session closed", slot),
            Err(e) => warn!("[ssh{}] session ended: {:?}", slot, Debug2Format(&e)),
        }
        ctx.clear_session(slot);

        if ctx::rebooting() {
            // An orderly close (FIN), so that the client ends at once. The
            // board resets shortly: take no new connection.
            socket.close();
            let _ = with_timeout(FLUSH_TIMEOUT, socket.flush()).await;
            core::future::pending::<()>().await;
        }

        // Make sure the peer sees the connection go away. Bounded: if the
        // peer is gone (no ARP reply) the RST is never sent and flush()
        // would wait forever, losing this session slot.
        socket.abort();
        let _ = with_timeout(FLUSH_TIMEOUT, socket.flush()).await;
    }
}

async fn session(
    ctx: &'static Ctx,
    slot: usize,
    remote: Option<IpEndpoint>,
    socket: &mut TcpSocket<'_>,
) -> sunset::Result<()> {
    // SSH packet encode/decode buffers.
    let mut ssh_rx = [0u8; 2048];
    let mut ssh_tx = [0u8; 2048];
    let serv = SSHServer::new(&mut ssh_rx, &mut ssh_tx);

    let chan_pipe = Channel::<NoopRawMutex, (ChanHandle, Request), 1>::new();
    // Set on successful authentication. Only `USER` can log in.
    let user = RefCell::new(UserName::new());
    // A shell or exec request was accepted (ends the login timeout).
    let started = Cell::new(false);
    // The client asked for a pty: its terminal is in raw mode.
    let pty = Cell::new(false);
    let set_user = || {
        let mut u = user.borrow_mut();
        u.clear();
        let _ = u.push_str(USER);
    };

    // Answers protocol events: host key, auth, channel/pty/shell requests.
    let prog_loop = async {
        let mut sess: Option<ChanHandle> = None;
        // A session channel was opened (`sess` is emptied once it starts).
        let mut opened = false;
        let mut failures = 0u32;
        loop {
            let mut ph = ProgressHolder::new();
            let mut auth_failed = false;
            {
                let ev = serv.progress(&mut ph).await?;
                match ev {
                    ServEvent::Hostkeys(h) => h.hostkeys(&[&ctx.hostkey])?,
                    ServEvent::FirstAuth(mut a) => {
                        let (pw, pk) = ctx.config.with(|s| (s.password_auth, !s.auth_keys.is_empty()));
                        a.enable_password_auth(pw)?;
                        a.enable_pubkey_auth(pk)?;
                    }
                    ServEvent::PasswordAuth(a) => {
                        // Non-short-circuit `&`: timing does not reveal which part failed.
                        let ok = user_matches(a.username().unwrap_or("")) & password_ok(ctx, a.password().unwrap_or(""));
                        if ok {
                            set_user();
                            a.allow()?;
                        } else {
                            warn!("[ssh{}] password auth failed", slot);
                            a.reject()?;
                            auth_failed = true;
                        }
                    }
                    ServEvent::PubkeyAuth(a) => {
                        // sunset has already verified the signature (if any);
                        // we only decide whether this key may log in.
                        let key_ok = match a.pubkey()? {
                            PubKey::Ed25519(k) => ctx.config.with(|s| s.is_authorized(&k.key.0)),
                            _ => false,
                        };
                        let user_ok = user_matches(a.username().unwrap_or(""));
                        if key_ok & user_ok {
                            set_user();
                            a.allow()?;
                        } else {
                            a.reject()?;
                        }
                    }
                    ServEvent::Authenticated => {
                        info!("[ssh{}] authenticated as {}", slot, user.borrow().as_str());
                        ctx.set_session(
                            slot,
                            SessionInfo { user: user.borrow().clone(), remote, since: Instant::now() },
                        );
                    }
                    ServEvent::OpenSession(a) => {
                        if !opened {
                            opened = true;
                            sess = Some(a.accept()?);
                        } else {
                            // One channel per connection is enough for a terminal.
                            a.reject(sunset::ChanFail::SSH_OPEN_ADMINISTRATIVELY_PROHIBITED)?;
                        }
                    }
                    ServEvent::SessionPty(a) => {
                        a.succeed()?;
                        pty.set(true);
                    }
                    ServEvent::SessionEnv(a) => a.succeed()?,
                    ServEvent::SessionShell(a) => match sess.take() {
                        Some(ch) => {
                            a.succeed()?;
                            started.set(true);
                            let _ = chan_pipe.try_send((ch, Request::Shell));
                        }
                        None => a.fail()?,
                    },
                    ServEvent::SessionExec(a) => {
                        let mut cmd = String::<EXEC_MAX>::new();
                        let fits = cmd.push_str(a.command()?).is_ok();
                        match (fits, sess.take()) {
                            (true, Some(ch)) => {
                                a.succeed()?;
                                started.set(true);
                                let _ = chan_pipe.try_send((ch, Request::Exec(cmd)));
                            }
                            (_, ch) => {
                                sess = ch;
                                a.fail()?;
                            }
                        }
                    }
                    // No sftp etc.
                    ServEvent::SessionSubsystem(a) => a.fail()?,
                    ServEvent::Defunct => return Ok(()),
                    ServEvent::PollAgain => {}
                }
            }
            // Release the session lock before sleeping.
            drop(ph);
            if auth_failed {
                failures += 1;
                Timer::after(AUTH_FAIL_DELAY).await;
                if failures >= MAX_AUTH_FAILURES {
                    warn!("[ssh{}] too many auth failures, disconnecting", slot);
                    return Ok(());
                }
            }
        }
    };

    let hangup = Hangup::new();
    // Runs the shell / exec once a channel is ready.
    let app = async {
        let (ch, req) = chan_pipe.receive().await;
        let mut stdio = Duplex::new(serv.stdio(ch).await?, &hangup);
        let name = user.borrow().clone();
        let mut tty = String::<8>::new();
        let _ = write!(tty, "ssh{}", slot);
        let who = shell::Who { user: &name, tty: &tty, cols: shell::REMOTE_COLS, rows: shell::REMOTE_ROWS };
        match req {
            Request::Shell => shell::run_interactive(&mut stdio, ctx, &who).await?,
            Request::Exec(cmd) => shell::run_exec(&mut stdio, ctx, &who, &cmd, pty.get()).await?,
        }
        // sunset 0.6 does not tell the client that the channel is done: no
        // CHANNEL_CLOSE on drop, and no way to send one or an exit status.
        // So the client waits until TCP is reset after this delay, and
        // reports a lost connection. (sunset's main branch sends both;
        // use them once that is released.)
        drop(stdio);
        Timer::after(CLOSE_GRACE).await;
        Ok(())
    };

    let (mut rsock, mut wsock) = socket.split();
    let run = serv.run(&mut rsock, &mut wsock);

    let login_timeout = async {
        Timer::after(LOGIN_TIMEOUT).await;
        if !started.get() {
            warn!("[ssh{}] no session started within {} s, disconnecting", slot, LOGIN_TIMEOUT.as_secs());
            return Ok(());
        }
        core::future::pending().await
    };

    let mut app = pin!(app);
    // (`let`: drops `run` and `prog_loop`, and the locks they hold.)
    let ended = select4(run, select(prog_loop, app.as_mut()), login_timeout, ctx::session_close(slot)).await;
    let result = match ended {
        Either4::First(r) => r,
        Either4::Second(Either::First(r)) => r,
        // The shell has ended.
        Either4::Second(Either::Second(r)) => return r,
        Either4::Third(r) => r,
        // Reboot: the client has to get its FIN in time.
        Either4::Fourth(()) => return Ok(()),
    };
    if started.get() {
        hangup.set();
        let _ = with_timeout(HANGUP_GRACE, app).await;
    }
    result
}
