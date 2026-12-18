//! Built-in shell: line editor + board commands.
//!
//! Generic over `embedded_io_async::{Read, Write}`: used for SSH sessions
//! and for the local console on the ST-LINK VCP (USART3).

use core::fmt::{self, Write as _};

use embassy_time::{Instant, Timer};
use embedded_io_async::{Read, Write};
use heapless::{Deque, String};
use zeroize::Zeroize;

use crate::codec;
use crate::config::{AuthKey, COMMENT_MAX, PASSWORD_MAX, PwHash};
use crate::ctx::{Ctx, hostname};
use crate::hostkey::fingerprint;
use crate::uart::{self, End, ESCAPE_NAME, LineConfig, OpenError, Stats};

/// Who is running the shell: login name and terminal (`ssh0`, `console`).
pub struct Who<'a> {
    pub user: &'a str,
    pub tty: &'a str,
}

const LINE_MAX: usize = 128;
const HISTORY: usize = 8;

type Line = String<LINE_MAX>;

enum Flow {
    Continue,
    Exit,
}

/// Output helper. In a pty session `\n` is sent as `\r\n`.
pub(crate) struct Term<'a, T> {
    pub(crate) io: &'a mut T,
    crlf: bool,
}

impl<T: Write> Term<'_, T> {
    pub(crate) async fn raw(&mut self, b: &[u8]) -> Result<(), T::Error> {
        self.io.write_all(b).await
    }

    pub(crate) async fn write_str(&mut self, s: &str) -> Result<(), T::Error> {
        if !self.crlf {
            return self.io.write_all(s.as_bytes()).await;
        }
        let mut rest = s.as_bytes();
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            self.io.write_all(&rest[..pos]).await?;
            self.io.write_all(b"\r\n").await?;
            rest = &rest[pos + 1..];
        }
        self.io.write_all(rest).await
    }

    pub(crate) async fn print(&mut self, args: fmt::Arguments<'_>) -> Result<(), T::Error> {
        let mut s = String::<512>::new();
        let _ = s.write_fmt(args);
        self.write_str(&s).await
    }

    async fn prompt(&mut self, user: &str) -> Result<(), T::Error> {
        self.print(format_args!("{}@{}> ", user, hostname())).await
    }

    /// Clear the current line and redraw prompt + `line`.
    async fn redraw(&mut self, user: &str, line: &str) -> Result<(), T::Error> {
        self.raw(b"\r\x1b[2K").await?;
        self.prompt(user).await?;
        self.write_str(line).await
    }
}

/// Read one line (for prompts). Returns `None` on Ctrl-C / Ctrl-D / EOF.
/// With `echo == false` nothing is echoed (passwords).
pub(crate) async fn read_line<T: Read + Write, const N: usize>(
    t: &mut Term<'_, T>,
    echo: bool,
) -> Result<Option<String<N>>, T::Error> {
    let mut line = String::<N>::new();
    let mut b = [0u8; 1];
    loop {
        if t.io.read(&mut b).await? == 0 {
            return Ok(None);
        }
        match b[0] {
            b'\r' | b'\n' => {
                t.write_str("\n").await?;
                return Ok(Some(line));
            }
            0x03 | 0x04 => {
                t.write_str("^C\n").await?;
                line.as_mut_str().zeroize();
                return Ok(None);
            }
            0x7f | 0x08 => {
                if line.pop().is_some() && echo {
                    t.raw(b"\x08 \x08").await?;
                }
            }
            c @ 0x20..=0x7e => {
                if line.push(c as char).is_ok() && echo {
                    t.raw(&[c]).await?;
                }
            }
            _ => {}
        }
    }
}

macro_rules! out {
    ($t:expr, $($arg:tt)*) => { $t.print(format_args!($($arg)*)).await? };
}

/// Login prompt for the local LCD terminal; runs the shell after a
/// successful login and comes back to the prompt on logout.
pub async fn login_loop<T: Read + Write>(io: &mut T, ctx: &Ctx, tty: &str) -> Result<(), T::Error> {
    loop {
        let mut t = Term { io: &mut *io, crlf: true };
        t.raw(b"\x1b[0m\x1b[2J\x1b[H").await?;
        out!(t, "STM32H753 SSH terminal ({})  {}\n\n{} login: ", env!("CARGO_PKG_VERSION"), tty, hostname());
        let Some(user) = read_line::<T, 32>(&mut t, true).await? else { continue };
        out!(t, "Password: ");
        let Some(mut pw) = read_line::<T, PASSWORD_MAX>(&mut t, false).await? else { continue };
        // Evaluate both so timing does not reveal which one was wrong.
        let ok = crate::ssh::user_matches(&user) & crate::ssh::password_matches(ctx, &pw);
        pw.as_mut_str().zeroize();
        if ok {
            let who = Who { user: &user, tty };
            run_interactive(&mut *io, ctx, &who).await?;
        } else {
            out!(t, "\nLogin incorrect\n");
            Timer::after_secs(2).await;
        }
    }
}

/// Run a single command (`ssh admin@board status`), no pty.
pub async fn run_exec<T: Read + Write>(io: &mut T, ctx: &Ctx, who: &Who<'_>, cmd: &str) -> Result<(), T::Error> {
    let mut t = Term { io, crlf: false };
    let _ = execute(&mut t, ctx, who, cmd.trim()).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Esc {
    None,
    Esc,
    Csi,
}

/// Interactive shell with a small line editor.
///
/// Keys: Backspace, Ctrl-C (cancel line), Ctrl-D (logout on empty line),
/// Ctrl-U (kill line), Ctrl-L (clear screen), Up/Down (history).
pub async fn run_interactive<T: Read + Write>(io: &mut T, ctx: &Ctx, who: &Who<'_>) -> Result<(), T::Error> {
    let mut t = Term { io, crlf: true };
    let user = who.user;

    out!(t, "\nSTM32H753 SSH terminal ({})\nType 'help' for commands.\n\n", env!("CARGO_PKG_VERSION"));
    t.prompt(user).await?;

    let mut line = Line::new();
    let mut history: Deque<Line, HISTORY> = Deque::new();
    // Position while browsing history: None = editing a new line.
    let mut hist_pos: Option<usize> = None;
    let mut esc = Esc::None;
    let mut last_cr = false;
    let mut rbuf = [0u8; 64];

    loop {
        let n = t.io.read(&mut rbuf).await?;
        if n == 0 {
            return Ok(()); // channel EOF
        }
        for &b in &rbuf[..n] {
            // ANSI escape sequences (arrow keys etc.)
            match esc {
                Esc::Esc => {
                    esc = if b == b'[' || b == b'O' { Esc::Csi } else { Esc::None };
                    continue;
                }
                Esc::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        esc = Esc::None;
                        let len = history.len();
                        let new_pos = match (b, hist_pos) {
                            (b'A', None) if len > 0 => Some(Some(len - 1)),
                            (b'A', Some(p)) if p > 0 => Some(Some(p - 1)),
                            (b'B', Some(p)) if p + 1 < len => Some(Some(p + 1)),
                            (b'B', Some(_)) => Some(None),
                            _ => None,
                        };
                        if let Some(pos) = new_pos {
                            hist_pos = pos;
                            line = match pos {
                                Some(p) => history.iter().nth(p).cloned().unwrap_or_default(),
                                None => Line::new(),
                            };
                            t.redraw(user, &line).await?;
                        }
                    }
                    continue;
                }
                Esc::None => {}
            }

            let was_cr = last_cr;
            last_cr = b == b'\r';

            match b {
                b'\r' | b'\n' => {
                    if b == b'\n' && was_cr {
                        continue; // CR LF counts as one Enter
                    }
                    t.write_str("\n").await?;
                    let cmd = core::mem::take(&mut line);
                    hist_pos = None;
                    let trimmed = cmd.trim();
                    if !trimmed.is_empty() {
                        if history.back().map(|h| h.as_str()) != Some(trimmed) {
                            if history.is_full() {
                                history.pop_front();
                            }
                            let _ = history.push_back(Line::try_from(trimmed).unwrap_or_default());
                        }
                        if let Flow::Exit = execute(&mut t, ctx, who, trimmed).await? {
                            return Ok(());
                        }
                    }
                    t.prompt(user).await?;
                }
                0x7f | 0x08 => {
                    if line.pop().is_some() {
                        t.raw(b"\x08 \x08").await?;
                    }
                }
                0x03 => {
                    // Ctrl-C
                    t.write_str("^C\n").await?;
                    line.clear();
                    hist_pos = None;
                    t.prompt(user).await?;
                }
                0x04 => {
                    // Ctrl-D
                    if line.is_empty() {
                        t.write_str("logout\n").await?;
                        return Ok(());
                    }
                }
                0x15 => {
                    // Ctrl-U
                    line.clear();
                    t.redraw(user, "").await?;
                }
                0x0c => {
                    // Ctrl-L
                    t.raw(b"\x1b[2J\x1b[H").await?;
                    t.prompt(user).await?;
                    t.write_str(&line).await?;
                }
                0x1b => esc = Esc::Esc,
                0x20..=0x7e => {
                    if line.push(b as char).is_ok() {
                        t.raw(&[b]).await?;
                    } else {
                        t.raw(b"\x07").await?; // bell: line full
                    }
                }
                _ => {}
            }
        }
    }
}

const HELP: &str = "\
Commands:
  help              this help
  status            system summary
  net               network configuration
  ip [dhcp | static ADDR/PREFIX [gw GW] [dns D1[,D2,D3]]]
                    show / set IPv4 addressing (applied now, saved)
  hostname [NAME]   show / set the hostname (applied now, saved)
  uptime            time since boot
  date              current date and time
  ntp [on|off|sync|server <host>]
                    show / configure NTP time sync
  tz [+HH:MM|UTC]   show / set the local time offset
  who               active SSH sessions
  whoami            current user
  uart              list UART ports
  bridge <port> [baud] [8N1|8E1|8O1|7E1|7O1|8N2]
                    connect this terminal to a UART (Ctrl-] returns)
  ssh [-p port] [user@]host [cmd]
                    connect to another SSH server (Ctrl-] disconnects)
  passwd            change the login password (stored in flash)
  auth [password on|off]
                    show / set allowed login methods
  authkey [list|add <ssh-ed25519 ...>|del <n>]
                    public keys allowed to log in
  clientkey         this board's public key (for ssh to other hosts)
  knownhosts [list|del <n>]
                    host keys remembered by the ssh client
  kbd [us|jp]       local keyboard layout / status
  lcd               local LCD terminal status
  led [on|off|toggle]  red LED (LD3)
  button            user button (B1) state
  hostkey           SSH host key fingerprint
  echo <text>       print text
  clear             clear screen
  reboot            restart the board
  exit | logout     close this session
";

async fn execute<T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    who: &Who<'_>,
    cmdline: &str,
) -> Result<Flow, T::Error> {
    let mut args = cmdline.split_ascii_whitespace();
    let Some(cmd) = args.next() else { return Ok(Flow::Continue) };

    match cmd {
        "help" | "?" => t.write_str(HELP).await?,
        "status" => {
            out!(t, "board     NUCLEO-H753ZI, Cortex-M7 @ 400 MHz\n");
            out!(t, "firmware  {} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            out!(t, "uptime    {}\n", Uptime(Instant::now()));
            out!(t, "time      ");
            print_date(t, ctx).await?;
            print_net(t, ctx).await?;
            let n = ctx.sessions().iter().filter(|s| s.is_some()).count();
            out!(t, "sessions  {}/{}\n", n, crate::ctx::MAX_SESSIONS);
            out!(t, "hostkey   {}\n", ctx.fingerprint.as_str());
        }
        "net" | "ifconfig" => print_net(t, ctx).await?,
        "ip" => cmd_ip(t, ctx, args).await?,
        "hostname" => cmd_hostname(t, ctx, args.next()).await?,
        "uptime" => out!(t, "{}\n", Uptime(Instant::now())),
        "date" => print_date(t, ctx).await?,
        "ntp" => cmd_ntp(t, ctx, args).await?,
        "tz" => {
            match args.next() {
                None => {}
                Some(s) => match crate::sntp::parse_tz(s) {
                    Ok(m) => {
                        let r = ctx.config.update(|st| {
                            st.tz_min = m;
                            Ok::<_, ()>(())
                        });
                        saved(t, r.await.map(|_| ())).await?;
                    }
                    Err(e) => {
                        out!(t, "tz: {}\n", e);
                        return Ok(Flow::Continue);
                    }
                },
            }
            out!(t, "UTC{}\n", crate::sntp::TzOffset(ctx.config.with(|s| s.tz_min)));
        }
        "who" => {
            let now = Instant::now();
            for (slot, s) in ctx.sessions().iter().enumerate() {
                if let Some(s) = s {
                    out!(t, "ssh{}  {:<10} ", slot, s.user.as_str());
                    match s.remote {
                        Some(r) => out!(t, "{:<22}", Display(r)),
                        None => out!(t, "{:<22}", "?"),
                    }
                    out!(t, " {}\n", Uptime(Instant::from_ticks(now.as_ticks() - s.since.as_ticks())));
                }
            }
        }
        "whoami" => out!(t, "{} ({})\n", who.user, who.tty),
        "uart" => {
            for port in ctx.ports {
                out!(t, "{:<6} {:<26} {:<14} ", port.name, port.pins, Display(port.config()));
                match port.owner() {
                    Some(o) => out!(t, "in use by {}\n", o.as_str()),
                    None => out!(t, "idle\n"),
                }
            }
        }
        "bridge" => return cmd_bridge(t, ctx, who, args).await,
        "ssh" => crate::client::run(t, ctx, args).await?,
        "passwd" => cmd_passwd(t, ctx).await?,
        "auth" => cmd_auth(t, ctx, args).await?,
        "authkey" => cmd_authkey(t, ctx, cmdline[cmd.len()..].trim()).await?,
        "clientkey" => {
            let pk = ctx.config.with(|s| s.client_key().verifying_key().to_bytes());
            out!(t, "{}\n", codec::openssh_pubkey_line(&pk, &hostname()).as_str());
            out!(t, "# add this line to ~/.ssh/authorized_keys on the remote host\n");
        }
        "knownhosts" => cmd_knownhosts(t, ctx, args).await?,
        "kbd" => {
            use crate::keyboard::Layout;
            let new = match args.next() {
                Some("us") => Some(Layout::Us),
                Some("jp" | "jis") => Some(Layout::Jis),
                Some(_) => {
                    out!(t, "usage: kbd [us|jp]\n");
                    return Ok(Flow::Continue);
                }
                None => None,
            };
            if let Some(l) = new {
                crate::local::set_layout(l);
                let r = ctx.config.update(|s| {
                    s.kbd_jis = l == Layout::Jis;
                    Ok::<_, ()>(())
                });
                saved(t, r.await.map(|_| ())).await?;
            }
            out!(
                t,
                "layout {}, {} reports, {} errors\n",
                if crate::local::layout() == Layout::Jis { "jp" } else { "us" },
                crate::local::KBD_REPORTS.load(core::sync::atomic::Ordering::Relaxed),
                crate::local::KBD_ERRORS.load(core::sync::atomic::Ordering::Relaxed)
            );
        }
        "lcd" => {
            let ok = crate::local::LCD_OK.load(core::sync::atomic::Ordering::Relaxed);
            out!(
                t,
                "RA8875 {}\n",
                if ok { "detected, 800x480, 100x30 text" } else { "not detected (check wiring)" }
            );
            let f = crate::local::font();
            out!(t, "font   {} full-width + {} half-width glyphs\n", f.wide_len(), f.narrow_len());
        }
        "led" => {
            let state = ctx.led.lock(|l| {
                let mut l = l.borrow_mut();
                match args.next() {
                    Some("on") => l.set_high(),
                    Some("off") => l.set_low(),
                    Some("toggle") => l.toggle(),
                    _ => {}
                }
                l.is_set_high()
            });
            out!(t, "LD3 {}\n", if state { "on" } else { "off" });
        }
        "button" => out!(t, "B1 {}\n", if ctx.button.is_high() { "pressed" } else { "released" }),
        "hostkey" => out!(t, "ssh-ed25519 {}\n", ctx.fingerprint.as_str()),
        "echo" => {
            let rest = cmdline[cmd.len()..].trim_start();
            out!(t, "{}\n", rest);
        }
        "clear" => t.raw(b"\x1b[2J\x1b[H").await?,
        "reboot" => {
            t.write_str("rebooting...\n").await?;
            // Let the message go out before resetting.
            Timer::after_millis(300).await;
            cortex_m::peripheral::SCB::sys_reset();
        }
        "exit" | "logout" | "quit" => return Ok(Flow::Exit),
        _ => out!(t, "{}: command not found (type 'help')\n", cmd),
    }
    Ok(Flow::Continue)
}

async fn saved<T: Write>(t: &mut Term<'_, T>, r: Result<(), crate::config::SaveError>) -> Result<(), T::Error> {
    match r {
        Ok(()) => out!(t, "saved.\n"),
        Err(e) => out!(t, "error: could not save settings ({:?})\n", e),
    }
    Ok(())
}

async fn cmd_passwd<T: Read + Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    out!(t, "New password: ");
    let Some(mut p1) = read_line::<T, PASSWORD_MAX>(t, false).await? else { return Ok(()) };
    out!(t, "Retype new password: ");
    let Some(mut p2) = read_line::<T, PASSWORD_MAX>(t, false).await? else {
        p1.as_mut_str().zeroize();
        return Ok(());
    };
    let result = if p1 != p2 {
        Err("passwords do not match")
    } else if p1.len() < 8 {
        Err("password must be at least 8 characters")
    } else {
        Ok(PwHash::new(&p1)) // ~0.1 s, outside the settings lock
    };
    p1.as_mut_str().zeroize();
    p2.as_mut_str().zeroize();
    match result {
        Err(e) => out!(t, "passwd: {}\n", e),
        Ok(h) => {
            let r = ctx.config.update(|s| {
                s.password = Some(h);
                Ok::<_, ()>(())
            });
            saved(t, r.await.map(|_| ())).await?;
        }
    }
    Ok(())
}

async fn cmd_auth<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    match (args.next(), args.next()) {
        (None, _) => {
            let (pw, pw_set, keys) = ctx.config.with(|s| (s.password_auth, s.password.is_some(), s.auth_keys.len()));
            out!(t, "user       {}\n", crate::ssh::USER);
            out!(
                t,
                "password   {} ({})\n",
                if pw { "enabled" } else { "disabled" },
                if pw_set { "set with passwd" } else { "build-time default" }
            );
            out!(t, "publickey  {} authorized key(s)\n", keys);
        }
        (Some("password"), Some(v @ ("on" | "off"))) => {
            let on = v == "on";
            let r = ctx.config.update(|s| {
                if !on && s.auth_keys.is_empty() {
                    return Err("add an authorized key first (authkey add), or you would be locked out");
                }
                s.password_auth = on;
                Ok(())
            });
            match r.await {
                Ok(Ok(())) => out!(t, "password login {}. saved.\n", if on { "enabled" } else { "disabled" }),
                Ok(Err(e)) => out!(t, "auth: {}\n", e),
                Err(e) => out!(t, "error: could not save settings ({:?})\n", e),
            }
        }
        _ => out!(t, "usage: auth [password on|off]\n"),
    }
    Ok(())
}

async fn cmd_authkey<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, rest: &str) -> Result<(), T::Error> {
    let (sub, arg) = rest.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
    match sub {
        "" | "list" => {
            let keys = ctx.config.with(|s| s.auth_keys.clone());
            if keys.is_empty() {
                out!(t, "no authorized keys (add one with: authkey add ssh-ed25519 AAAA... comment)\n");
            }
            for (i, k) in keys.iter().enumerate() {
                out!(t, "{}  {}  {}\n", i + 1, fingerprint(&k.key).as_str(), k.comment.as_str());
            }
        }
        "add" => match codec::parse_openssh_pubkey(arg) {
            Err(e) => out!(t, "authkey: {}\n", e),
            Ok((key, comment)) => {
                let mut c = String::<COMMENT_MAX>::new();
                for ch in comment.chars() {
                    if c.push(ch).is_err() {
                        break;
                    }
                }
                let r = ctx.config.update(|s| {
                    if s.is_authorized(&key) {
                        return Err("key already present");
                    }
                    s.auth_keys.push(AuthKey { key, comment: c }).map_err(|_| "too many keys (max 8)")
                });
                match r.await {
                    Ok(Ok(())) => out!(t, "added {}. saved.\n", fingerprint(&key).as_str()),
                    Ok(Err(e)) => out!(t, "authkey: {}\n", e),
                    Err(e) => out!(t, "error: could not save settings ({:?})\n", e),
                }
            }
        },
        "del" => {
            let Some(n) = arg.parse::<usize>().ok().filter(|n| *n >= 1) else {
                out!(t, "usage: authkey del <n>   (numbers from 'authkey list')\n");
                return Ok(());
            };
            let r = ctx.config.update(|s| {
                if n > s.auth_keys.len() {
                    return Err("no such key");
                }
                if s.auth_keys.len() == 1 && !s.password_auth {
                    return Err("this is the last key and password login is off (auth password on)");
                }
                s.auth_keys.remove(n - 1);
                Ok(())
            });
            match r.await {
                Ok(Ok(())) => out!(t, "removed. saved.\n"),
                Ok(Err(e)) => out!(t, "authkey: {}\n", e),
                Err(e) => out!(t, "error: could not save settings ({:?})\n", e),
            }
        }
        _ => out!(t, "usage: authkey [list|add <ssh-ed25519 AAAA... [comment]>|del <n>]\n"),
    }
    Ok(())
}

async fn cmd_knownhosts<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    match args.next() {
        None | Some("list") => {
            let hosts = ctx.config.with(|s| s.known_hosts.clone());
            if hosts.is_empty() {
                out!(t, "no known hosts\n");
            }
            for (i, h) in hosts.iter().enumerate() {
                out!(t, "{}  {}:{}  {}\n", i + 1, h.host.as_str(), h.port, fingerprint(&h.key).as_str());
            }
        }
        Some("del") => {
            let Some(n) = args.next().and_then(|a| a.parse::<usize>().ok()).filter(|n| *n >= 1) else {
                out!(t, "usage: knownhosts del <n>\n");
                return Ok(());
            };
            let r = ctx.config.update(|s| {
                if n > s.known_hosts.len() {
                    return Err("no such entry");
                }
                s.known_hosts.remove(n - 1);
                Ok(())
            });
            match r.await {
                Ok(Ok(())) => out!(t, "removed. saved.\n"),
                Ok(Err(e)) => out!(t, "knownhosts: {}\n", e),
                Err(e) => out!(t, "error: could not save settings ({:?})\n", e),
            }
        }
        _ => out!(t, "usage: knownhosts [list|del <n>]\n"),
    }
    Ok(())
}

async fn cmd_bridge<'a, T: Read + Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    who: &Who<'_>,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<Flow, T::Error> {
    let Some(name) = args.next() else {
        out!(t, "usage: bridge <port> [baud] [8N1|8E1|8O1|7E1|7O1|8N2]   (see 'uart')\n");
        return Ok(Flow::Continue);
    };
    let Some(port) = ctx.port(name) else {
        out!(t, "bridge: unknown port '{}' (see 'uart')\n", name);
        return Ok(Flow::Continue);
    };

    let mut cfg: LineConfig = port.config();
    for a in args {
        if let Ok(baud) = a.parse::<u32>() {
            cfg.baud = baud;
        } else if let Some(c) = cfg.with_format(a) {
            cfg = c;
        } else {
            out!(t, "bridge: bad argument '{}'\n", a);
            return Ok(Flow::Continue);
        }
    }
    if !(300..=10_000_000).contains(&cfg.baud) {
        out!(t, "bridge: baud rate out of range (300..10000000)\n");
        return Ok(Flow::Continue);
    }

    let mut owner = String::<24>::new();
    let _ = write!(owner, "{}@{}", who.user, who.tty);
    let mut guard = match port.open(&owner, cfg) {
        Ok(g) => g,
        Err(OpenError::Busy(o)) => {
            out!(t, "bridge: {} is busy (used by {})\n", port.name, o.as_str());
            return Ok(Flow::Continue);
        }
        Err(OpenError::BadConfig) => {
            out!(t, "bridge: {} not supported by {}\n", Display(cfg), port.name);
            return Ok(Flow::Continue);
        }
    };

    out!(t, "Connected to {} ({}, {}). Press {} to return.\n", port.name, port.pins, Display(cfg), ESCAPE_NAME);
    let mut stats = Stats::default();
    let end = uart::bridge(&mut *t.io, &mut guard, &mut stats).await?;
    drop(guard);

    out!(
        t,
        "\n[{} closed: {} bytes received, {} bytes sent, {} line errors]\n",
        port.name,
        stats.from_uart,
        stats.to_uart,
        stats.uart_errors
    );
    Ok(match end {
        End::Escape => Flow::Continue,
        End::Eof => Flow::Exit,
    })
}

async fn cmd_hostname<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx, name: Option<&str>) -> Result<(), T::Error> {
    let Some(name) = name else {
        out!(t, "{}\n", hostname());
        return Ok(());
    };
    if let Err(e) = crate::netcfg::validate_hostname(name) {
        out!(t, "hostname: {}\n", e);
        return Ok(());
    }
    let r = ctx.config.update(|s| {
        s.hostname = String::try_from(name).map_err(|_| ())?;
        Ok::<_, ()>(())
    });
    saved(t, r.await.map(|_| ())).await?;
    crate::ctx::set_hostname(name);
    if !ctx_static() {
        // The DHCP hostname option is only sent when the client restarts.
        out!(t, "restarting DHCP to announce the new name\n");
        out!(t, "(IPv4 is down for a moment; SSH connections may drop if the address changes)\n");
        let _ = t.io.flush().await;
        Timer::after_millis(300).await;
        ctx.stack.set_config_v4(crate::ctx::ipv4_config(None));
    }
    Ok(())
}

async fn print_date<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    match crate::clock::now_unix() {
        Some(unix) => {
            let tz_min = ctx.config.with(|s| s.tz_min);
            out!(t, "{}\n", crate::sntp::LocalTime { unix, tz_min });
        }
        None => out!(t, "(clock not set: waiting for NTP)\n"),
    }
    Ok(())
}

async fn cmd_ntp<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    use crate::clock;
    match args.next() {
        None => {}
        Some(sw @ ("on" | "off")) => {
            let on = sw == "on";
            let r = ctx.config.update(|s| {
                s.ntp_enabled = on;
                Ok::<_, ()>(())
            });
            saved(t, r.await.map(|_| ())).await?;
            if on {
                clock::SYNC_NOW.signal(());
            }
        }
        Some("server") => {
            let Some(host) = args.next() else {
                out!(t, "usage: ntp server <host|address>\n");
                return Ok(());
            };
            let Ok(h) = String::<{ crate::config::HOST_MAX }>::try_from(host) else {
                out!(t, "ntp: server name too long\n");
                return Ok(());
            };
            let r = ctx.config.update(|s| {
                s.ntp_server = h.clone();
                Ok::<_, ()>(())
            });
            saved(t, r.await.map(|_| ())).await?;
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
            // A sync takes at most DNS + 3 x 3 s; wait for it to finish.
            let start = Instant::now();
            while start.elapsed().as_secs() < 20 {
                Timer::after_millis(200).await;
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

fn ctx_static() -> bool {
    crate::ctx::NET_STATIC.load(core::sync::atomic::Ordering::Relaxed)
}

async fn cmd_ip<'a, T: Write>(
    t: &mut Term<'_, T>,
    ctx: &Ctx,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), T::Error> {
    let new = match args.next() {
        None => {
            match ctx.config.with(|s| s.ip.clone()) {
                Some(ip) => out!(t, "saved     static {}\n", ip),
                None => out!(t, "saved     dhcp\n"),
            }
            if ctx.config.with(|s| s.ip.is_some()) != ctx_static() {
                out!(t, "          (not in use: B1 was held at boot)\n");
            }
            return print_net(t, ctx).await;
        }
        Some("dhcp") => None,
        Some("static") => match crate::netcfg::parse(args) {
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
    let r = ctx.config.update(|s| {
        s.ip = new.clone();
        Ok::<_, ()>(())
    });
    saved(t, r.await.map(|_| ())).await?;
    match &new {
        Some(ip) => out!(t, "switching to static {}\n", ip),
        None => out!(t, "switching to DHCP\n"),
    }
    out!(t, "(SSH connections to the old address will be dropped)\n");
    let _ = t.io.flush().await;
    // Give the reply a moment to leave before the address changes.
    Timer::after_millis(300).await;
    ctx.stack.set_config_v4(crate::ctx::ipv4_config(new.as_ref()));
    crate::ctx::NET_STATIC.store(new.is_some(), core::sync::atomic::Ordering::Relaxed);
    Ok(())
}

async fn print_net<T: Write>(t: &mut Term<'_, T>, ctx: &Ctx) -> Result<(), T::Error> {
    let m = ctx.mac;
    out!(t, "hostname  {}\n", hostname());
    out!(t, "mac       {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n", m[0], m[1], m[2], m[3], m[4], m[5]);
    out!(t, "link      {}\n", if ctx.stack.is_link_up() { "up" } else { "down" });
    match ctx.stack.config_v4() {
        Some(c) => {
            let mode = if ctx_static() { "static" } else { "dhcp" };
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

/// Wrapper to use `core::fmt::Display` for network types inside `out!`.
struct Display<D>(D);
impl<D: fmt::Display> fmt::Display for Display<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Render first so width/alignment specifiers apply to the whole text.
        let mut s = String::<48>::new();
        let _ = write!(s, "{}", self.0);
        f.pad(&s)
    }
}

struct Uptime(Instant);
impl fmt::Display for Uptime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.0.as_secs();
        let (d, h, m, sec) = (s / 86400, (s / 3600) % 24, (s / 60) % 60, s % 60);
        if d > 0 {
            write!(f, "{}d {:02}:{:02}:{:02}", d, h, m, sec)
        } else {
            write!(f, "{:02}:{:02}:{:02}", h, m, sec)
        }
    }
}
