//! SSH server (sunset) — one task per concurrent session.

use core::cell::RefCell;
use core::fmt::Write as _;

use defmt::{Debug2Format, info, warn};
use embassy_futures::select::{Either, select};
use embassy_net::IpEndpoint;
use embassy_net::tcp::TcpSocket;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer};
use heapless::String;
use subtle::ConstantTimeEq;
use sunset::{ChanHandle, PubKey, ServEvent};
use sunset_async::{ProgressHolder, SSHServer};

use crate::ctx::{Ctx, MAX_SESSIONS, SessionInfo, UserName};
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

/// Wrong passwords allowed per connection before disconnecting.
const MAX_AUTH_FAILURES: u32 = 3;
/// Delay after each failed password, to slow down guessing.
const AUTH_FAIL_DELAY: Duration = Duration::from_secs(1);

pub const EXEC_MAX: usize = 128;

fn ct_str_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Check a password against flash settings (or the build-time default),
/// regardless of whether password login over SSH is enabled.
pub(crate) fn password_matches(ctx: &Ctx, password: &str) -> bool {
    // Copy out first: PBKDF2 takes ~0.1 s and must not run inside the
    // critical section of the settings lock.
    let hash = ctx.config.with(|s| s.password.clone());
    match hash {
        Some(h) => h.verify(password),
        None => ct_str_eq(password, PASSWORD),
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

pub enum Request {
    Shell,
    Exec(String<EXEC_MAX>),
}

#[embassy_executor::task(pool_size = MAX_SESSIONS)]
pub async fn ssh_task(ctx: &'static Ctx, slot: usize) -> ! {
    let mut rx_tcp = [0u8; 1600];
    let mut tx_tcp = [0u8; 1600];

    loop {
        let mut socket = TcpSocket::new(ctx.stack, &mut rx_tcp, &mut tx_tcp);
        socket.set_nagle_enabled(false);
        socket.set_keep_alive(Some(Duration::from_secs(30)));
        socket.set_timeout(Some(Duration::from_secs(120)));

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

        // Make sure the peer sees the connection go away.
        socket.abort();
        let _ = socket.flush().await;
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
    let user = RefCell::new(UserName::new());

    // Answers protocol events: host key, auth, channel/pty/shell requests.
    let prog_loop = async {
        let mut sess: Option<ChanHandle> = None;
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
                        let ok = a.matches_username(USER) & password_ok(ctx, a.password().unwrap_or(""));
                        if ok {
                            let mut u = user.borrow_mut();
                            u.clear();
                            let _ = u.push_str(a.username().unwrap_or("?"));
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
                        let user_ok = ct_str_eq(a.username().unwrap_or(""), USER);
                        if key_ok & user_ok {
                            let mut u = user.borrow_mut();
                            u.clear();
                            let _ = u.push_str(USER);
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
                        if sess.is_none() {
                            sess = Some(a.accept()?);
                        } else {
                            // One channel per connection is enough for a terminal.
                            a.reject(sunset::ChanFail::SSH_OPEN_ADMINISTRATIVELY_PROHIBITED)?;
                        }
                    }
                    ServEvent::SessionPty(a) => a.succeed()?,
                    ServEvent::SessionEnv(a) => a.succeed()?,
                    ServEvent::SessionShell(a) => match sess.take() {
                        Some(ch) => {
                            a.succeed()?;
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

    // Runs the shell / exec once a channel is ready.
    let app = async {
        let (ch, req) = chan_pipe.receive().await;
        let mut stdio = serv.stdio(ch).await?;
        let name = user.borrow().clone();
        let mut tty = String::<8>::new();
        let _ = write!(tty, "ssh{}", slot);
        let who = shell::Who { user: &name, tty: &tty };
        match req {
            Request::Shell => shell::run_interactive(&mut stdio, ctx, &who).await?,
            Request::Exec(cmd) => shell::run_exec(&mut stdio, ctx, &who, &cmd).await?,
        }
        // Dropping the channel sends CHANNEL_CLOSE; the client then disconnects
        // (ends `serv.run`). Give it a moment before tearing down TCP.
        drop(stdio);
        Timer::after_secs(3).await;
        Ok(())
    };

    let (mut rsock, mut wsock) = socket.split();
    let run = serv.run(&mut rsock, &mut wsock);

    match select(run, select(prog_loop, app)).await {
        Either::First(r) => r,
        Either::Second(Either::First(r)) => r,
        Either::Second(Either::Second(r)) => r,
    }
}
