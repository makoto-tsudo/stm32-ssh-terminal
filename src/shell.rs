//! Built-in shell: line editor + board commands.
//!
//! Generic over `embedded_io_async::{Read, Write}`: used for SSH sessions,
//! the local console on the ST-LINK VCP (USART3) and the LCD terminal.
//! Commands are grouped in `shell/net.rs`, `shell/auth.rs` and
//! `shell/system.rs`; line editing itself is in `term_core::lineedit`.

use core::fmt::{self, Write as _};

use embassy_time::{Instant, Timer};
use embedded_io_async::{Read, Write};
use heapless::String;
use term_core::lineedit::{Action, ERASE_CHAR, LineEditor, PromptAction, prompt_feed};
use zeroize::Zeroize;

use crate::config::{PASSWORD_MAX, SaveError};
use crate::ctx::{Ctx, hostname};

/// Print formatted text on a `Term`, returning early on I/O errors.
macro_rules! out {
    ($t:expr, $($arg:tt)*) => { $t.print(format_args!($($arg)*)).await? };
}

mod auth;
mod net;
mod system;

/// Who is running the shell: login name and terminal (`ssh0`, `console`).
pub struct Who<'a> {
    pub user: &'a str,
    pub tty: &'a str,
}

/// Clear the screen and home the cursor.
const CLEAR_SCREEN: &[u8] = b"\x1b[2J\x1b[H";
/// Login name length on the LCD login prompt.
const LOGIN_NAME_MAX: usize = 32;
/// Delay after a failed local login.
const LOGIN_FAIL_DELAY_S: u64 = 2;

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

    /// Report the result of saving the settings.
    async fn saved(&mut self, r: Result<(), SaveError>) -> Result<(), T::Error> {
        match r {
            Ok(()) => out!(self, "saved.\n"),
            Err(e) => self.save_failed(e).await?,
        }
        Ok(())
    }

    /// Report a settings change that the update closure may refuse:
    /// `"<done> saved."`, `"<cmd>: <reason>"` or the flash error.
    async fn report(
        &mut self,
        cmd: &str,
        done: &str,
        r: Result<Result<(), &str>, SaveError>,
    ) -> Result<(), T::Error> {
        match r {
            Ok(Ok(())) => out!(self, "{} saved.\n", done),
            Ok(Err(e)) => out!(self, "{}: {}\n", cmd, e),
            Err(e) => self.save_failed(e).await?,
        }
        Ok(())
    }

    async fn save_failed(&mut self, e: SaveError) -> Result<(), T::Error> {
        self.print(format_args!("error: could not save settings ({:?})\n", e)).await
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
        match prompt_feed(&mut line, b[0]) {
            PromptAction::Done => {
                t.write_str("\n").await?;
                return Ok(Some(line));
            }
            PromptAction::Cancel => {
                t.write_str("^C\n").await?;
                line.as_mut_str().zeroize();
                return Ok(None);
            }
            PromptAction::Erase if echo => t.raw(ERASE_CHAR).await?,
            PromptAction::Echo(c) if echo => t.raw(&[c]).await?,
            _ => {}
        }
    }
}

/// Login prompt for the local LCD terminal; runs the shell after a
/// successful login and comes back to the prompt on logout.
pub async fn login_loop<T: Read + Write>(io: &mut T, ctx: &Ctx, tty: &str) -> Result<(), T::Error> {
    loop {
        let mut t = Term { io: &mut *io, crlf: true };
        t.raw(b"\x1b[0m").await?;
        t.raw(CLEAR_SCREEN).await?;
        out!(t, "STM32H753 SSH terminal ({})  {}\n\n{} login: ", env!("CARGO_PKG_VERSION"), tty, hostname());
        let Some(user) = read_line::<T, LOGIN_NAME_MAX>(&mut t, true).await? else { continue };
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
            Timer::after_secs(LOGIN_FAIL_DELAY_S).await;
        }
    }
}

/// Run a single command (`ssh admin@board status`), no pty.
pub async fn run_exec<T: Read + Write>(io: &mut T, ctx: &Ctx, who: &Who<'_>, cmd: &str) -> Result<(), T::Error> {
    let mut t = Term { io, crlf: false };
    let _ = execute(&mut t, ctx, who, cmd.trim()).await?;
    Ok(())
}

/// Interactive shell; key handling is described at `LineEditor`.
pub async fn run_interactive<T: Read + Write>(io: &mut T, ctx: &Ctx, who: &Who<'_>) -> Result<(), T::Error> {
    let mut t = Term { io, crlf: true };
    let user = who.user;

    out!(t, "\nSTM32H753 SSH terminal ({})\nType 'help' for commands.\n\n", env!("CARGO_PKG_VERSION"));
    t.prompt(user).await?;

    let mut ed = LineEditor::new();
    let mut rbuf = [0u8; 64];
    loop {
        let n = t.io.read(&mut rbuf).await?;
        if n == 0 {
            return Ok(()); // channel EOF
        }
        for &b in &rbuf[..n] {
            match ed.feed(b) {
                Action::Nothing => {}
                Action::Echo(c) => t.raw(&[c]).await?,
                Action::Erase => t.raw(ERASE_CHAR).await?,
                Action::Bell => t.raw(b"\x07").await?,
                Action::Redraw => t.redraw(user, ed.line()).await?,
                Action::Submit => {
                    t.write_str("\n").await?;
                    let cmd = ed.take_command();
                    if !cmd.is_empty()
                        && let Flow::Exit = execute(&mut t, ctx, who, &cmd).await?
                    {
                        return Ok(());
                    }
                    t.prompt(user).await?;
                }
                Action::Cancel => {
                    t.write_str("^C\n").await?;
                    t.prompt(user).await?;
                }
                Action::Logout => {
                    t.write_str("logout\n").await?;
                    return Ok(());
                }
                Action::ClearScreen => {
                    t.raw(CLEAR_SCREEN).await?;
                    t.prompt(user).await?;
                    t.write_str(ed.line()).await?;
                }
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
    // Everything after the command word, for commands that take free text.
    let rest = cmdline[cmd.len()..].trim_start();

    match cmd {
        "help" | "?" => t.write_str(HELP).await?,
        "status" => system::cmd_status(t, ctx).await?,
        "net" | "ifconfig" => net::print_net(t, ctx).await?,
        "ip" => net::cmd_ip(t, ctx, args).await?,
        "hostname" => net::cmd_hostname(t, ctx, args.next()).await?,
        "uptime" => out!(t, "{}\n", Uptime(Instant::now())),
        "date" => net::print_date(t, ctx).await?,
        "ntp" => net::cmd_ntp(t, ctx, args).await?,
        "tz" => net::cmd_tz(t, ctx, args.next()).await?,
        "who" => system::cmd_who(t, ctx).await?,
        "whoami" => out!(t, "{} ({})\n", who.user, who.tty),
        "uart" => system::cmd_uart(t, ctx).await?,
        "bridge" => return system::cmd_bridge(t, ctx, who, args).await,
        "ssh" => crate::client::run(t, ctx, args).await?,
        "passwd" => auth::cmd_passwd(t, ctx).await?,
        "auth" => auth::cmd_auth(t, ctx, args).await?,
        "authkey" => auth::cmd_authkey(t, ctx, rest.trim_end()).await?,
        "clientkey" => auth::cmd_clientkey(t, ctx).await?,
        "knownhosts" => auth::cmd_knownhosts(t, ctx, args).await?,
        "kbd" => system::cmd_kbd(t, ctx, args.next()).await?,
        "lcd" => system::cmd_lcd(t).await?,
        "led" => system::cmd_led(t, ctx, args.next()).await?,
        "button" => out!(t, "B1 {}\n", if ctx.button.is_high() { "pressed" } else { "released" }),
        "hostkey" => out!(t, "ssh-ed25519 {}\n", ctx.fingerprint.as_str()),
        "echo" => out!(t, "{}\n", rest),
        "clear" => t.raw(CLEAR_SCREEN).await?,
        "reboot" => system::cmd_reboot(t).await?,
        "exit" | "logout" | "quit" => return Ok(Flow::Exit),
        _ => out!(t, "{}: command not found (type 'help')\n", cmd),
    }
    Ok(Flow::Continue)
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
