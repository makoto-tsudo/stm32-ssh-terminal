//! Built-in shell: line editor + board commands.
//!
//! Generic over `embedded_io_async::{Read, Write}`: used for SSH sessions,
//! the local console on the ST-LINK VCP (USART3) and the LCD terminal.
//! Commands are grouped in `shell/net.rs`, `shell/ping.rs`,
//! `shell/dns.rs`, `shell/nc.rs`, `shell/auth.rs` and `shell/system.rs`;
//! line editing itself is in `term_core::lineedit`.

use core::fmt::{self, Write as _};

use embassy_time::{Duration, Instant, Timer, with_deadline, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use heapless::String;
use term_core::lineedit::{Action, ERASE_CHAR, LineEditor, Prompt, PromptAction, View, ViewOut, find_cpr};
use zeroize::Zeroize;

use crate::config::{PASSWORD_MAX, SaveError};
use crate::ctx::{Ctx, hostname};

/// Print formatted text on a `Term`, returning early on I/O errors.
macro_rules! out {
    ($t:expr, $($arg:tt)*) => { $t.print(format_args!($($arg)*)).await? };
}

mod auth;
mod dns;
mod nc;
mod net;
mod ping;
mod system;

/// Who is running the shell: login name, terminal (`ssh0`, `console`) and
/// the terminal size to assume.
pub struct Who<'a> {
    pub user: &'a str,
    pub tty: &'a str,
    pub cols: usize,
    pub rows: usize,
}

/// Terminal size assumed for SSH sessions and the serial console until
/// the terminal answers the size query (sunset does not pass on the pty
/// size). Wider terminals work too: the line editor breaks lines itself.
pub const REMOTE_COLS: usize = 80;
pub const REMOTE_ROWS: usize = 24;
/// Ask the terminal for its size: save cursor, move far down and right,
/// report the cursor position, restore.
const SIZE_QUERY: &[u8] = b"\x1b7\x1b[999;999H\x1b[6n\x1b8";
/// How long to wait for the answer (no answer: keep the assumed size).
const SIZE_QUERY_WAIT: Duration = Duration::from_millis(500);
/// Widths outside this range are not believed.
const WIDTH_RANGE: core::ops::RangeInclusive<usize> = 20..=1000;
/// The same for the height.
const HEIGHT_RANGE: core::ops::RangeInclusive<usize> = 5..=1000;

/// Clear the screen and home the cursor.
const CLEAR_SCREEN: &[u8] = b"\x1b[2J\x1b[H";
/// Full terminal reset (RIS): modes, charsets, scroll region, screen.
const RESET_TERMINAL: &[u8] = b"\x1bc";
/// Undo terminal modes a remote program or device may have left behind
/// (after `ssh` / `bridge`), keeping the screen and cursor position:
/// scroll region, origin mode, alternate screen, attributes, autowrap, insert mode,
/// visible cursor, normal cursor and keypad keys, mouse and focus reports,
/// bracketed paste, ASCII character set, tab stops every 8 columns.
///
/// `?1049l` comes right after a cursor save: where the alternate screen is
/// not in use, terminals may still restore the saved cursor.
const SANE_TERMINAL: &[u8] = b"\x1b7\x1b[?6l\x1b[r\x1b8\x1b[?1049l\x1b[0m\x1b[?7h\x1b[4l\x1b[?25h\x1b[?1l\x1b>\
    \x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b(B\x0f\x1b[?5W";
/// Login name length on the LCD login prompt.
const LOGIN_NAME_MAX: usize = 32;
/// Delay after a failed local login.
const LOGIN_FAIL_DELAY_S: u64 = 2;
/// Input read ahead from the terminal.
const IN_BUF: usize = 64;
/// `discard_typed`: input that comes within this time of the last was
/// already on its way.
const DISCARD_GAP: Duration = Duration::from_millis(20);
const CTRL_C: u8 = 0x03;

enum Flow {
    Continue,
    Exit,
}

/// The shell's terminal.
///
/// Output: in a pty session `\n` is sent as `\r\n`.
/// Input: buffered, so a command that reads its own input (`passwd`,
/// `ssh`, `bridge`, prompts) gets what was typed or pasted after the
/// command line; an LF right after a CR is dropped (CR LF = one Enter).
pub(crate) struct Term<'a, T> {
    pub(crate) io: &'a mut T,
    crlf: bool,
    inbuf: [u8; IN_BUF],
    in_pos: usize,
    in_len: usize,
    skip_lf: bool,
    view: View,
    rows: usize,
}

impl<'a, T> Term<'a, T> {
    pub(crate) fn new(io: &'a mut T, crlf: bool, cols: usize, rows: usize) -> Self {
        Self { io, crlf, inbuf: [0; IN_BUF], in_pos: 0, in_len: 0, skip_lf: false, view: View::new(cols), rows }
    }
}

impl<T: Read> Term<'_, T> {
    /// Make sure input is buffered and drop an LF that follows a CR.
    /// Returns false at EOF.
    async fn fill(&mut self) -> Result<bool, T::Error> {
        loop {
            if self.in_pos == self.in_len {
                self.inbuf.zeroize(); // may have been a password
                let n = self.io.read(&mut self.inbuf).await?;
                if n == 0 {
                    return Ok(false);
                }
                self.in_pos = 0;
                self.in_len = n;
            }
            if self.skip_lf {
                self.skip_lf = false;
                if self.inbuf[self.in_pos] == b'\n' {
                    self.in_pos += 1;
                    continue;
                }
            }
            return Ok(true);
        }
    }

    /// Drop what was typed so far (on a terminal), e.g. a password typed
    /// ahead for a prompt that does not come: the next reader would show it.
    pub(crate) async fn discard_typed(&mut self) -> Result<(), T::Error> {
        if !self.crlf {
            return Ok(()); // data, not keys
        }
        if self.in_pos < self.in_len {
            self.skip_lf = self.inbuf[self.in_len - 1] == b'\r';
        }
        self.in_pos = 0;
        self.in_len = 0;
        self.inbuf.zeroize();
        // More may wait in the layers below. (Bounded, for endless input.)
        for _ in 0..64 {
            match with_timeout(DISCARD_GAP, self.io.read(&mut self.inbuf)).await {
                Ok(Ok(n)) if n > 0 => {
                    self.skip_lf = self.inbuf[n - 1] == b'\r';
                    self.inbuf.zeroize();
                }
                Ok(Err(e)) => return Err(e),
                _ => break, // nothing more, or EOF (seen again by the next read)
            }
        }
        Ok(())
    }

    /// Give back the last `n` bytes returned by `Read::read` (they are
    /// still in the buffer), e.g. keys typed after the escape key.
    pub(crate) fn unread(&mut self, n: usize) {
        self.in_pos = self.in_pos.saturating_sub(n);
    }

    /// Query the terminal size (if there is a terminal); the width is for
    /// the line view, so not to be used while a line is edited. The answer
    /// is taken out of the input; keys typed meanwhile stay buffered.
    pub(crate) async fn probe_size(&mut self) -> Result<(), T::Error>
    where
        T: Write,
    {
        if !self.crlf {
            return Ok(());
        }
        self.io.write_all(SIZE_QUERY).await?;
        let _ = self.io.flush().await;
        let deadline = Instant::now() + SIZE_QUERY_WAIT;
        loop {
            let reply = find_cpr(&self.inbuf[self.in_pos..self.in_len], |c| WIDTH_RANGE.contains(&c));
            if let Some((range, rows, cols)) = reply {
                let (start, end) = (self.in_pos + range.start, self.in_pos + range.end);
                self.inbuf.copy_within(end..self.in_len, start);
                self.in_len -= end - start;
                self.view = View::new(cols);
                if HEIGHT_RANGE.contains(&rows) {
                    self.rows = rows;
                }
                return Ok(());
            }
            if !self.make_room() {
                return Ok(());
            }
            match with_deadline(deadline, self.io.read(&mut self.inbuf[self.in_len..])).await {
                Ok(Ok(n)) if n > 0 => self.in_len += n,
                Ok(Err(e)) => return Err(e),
                _ => return Ok(()), // timeout or EOF (seen again by the next read)
            }
        }
    }

    /// Make room at the end of the buffer for more input. False if the
    /// buffer is full of unread input.
    fn make_room(&mut self) -> bool {
        self.inbuf.copy_within(self.in_pos..self.in_len, 0);
        self.in_len -= self.in_pos;
        self.in_pos = 0;
        self.inbuf[self.in_len..].zeroize();
        self.in_len < IN_BUF
    }

    /// The input buffer is full of unread input.
    fn is_full(&self) -> bool {
        self.in_len - self.in_pos == IN_BUF
    }

    /// Wait for Ctrl-C (on a terminal) while a command runs. It takes
    /// everything typed before it along; without it, the input stays for
    /// the next command (and once the buffer is full, Ctrl-C is not seen
    /// any more: see `wait_interrupt_or_full`).
    /// May be dropped at any time. After EOF it waits forever: a command
    /// run as `ssh board cmd < /dev/null` goes on.
    async fn wait_interrupt(&mut self) -> Result<(), T::Error> {
        self.wait_interrupt_or_full().await?;
        if self.is_full() { core::future::pending().await } else { Ok(()) }
    }

    /// Also returns when the input buffer is full (`is_full`). For waits
    /// without an end: with input left unread, an SSH session does not
    /// notice that its client is gone, and would keep its slot forever.
    async fn wait_interrupt_or_full(&mut self) -> Result<(), T::Error> {
        loop {
            // (Without a terminal the input is data: nothing to look for.)
            let unread = &self.inbuf[self.in_pos..self.in_len];
            if self.crlf
                && let Some(i) = unread.iter().position(|&b| b == CTRL_C)
            {
                self.in_pos += i + 1;
                self.skip_lf = false;
                return Ok(());
            }
            if !self.make_room() {
                return Ok(());
            }
            match self.io.read(&mut self.inbuf[self.in_len..]).await? {
                0 => return core::future::pending().await,
                n => self.in_len += n,
            }
        }
    }

    /// Next input byte, None at EOF.
    async fn read_byte(&mut self) -> Result<Option<u8>, T::Error> {
        if !self.fill().await? {
            return Ok(None);
        }
        let b = core::mem::take(&mut self.inbuf[self.in_pos]);
        self.in_pos += 1;
        self.skip_lf = b == b'\r';
        Ok(Some(b))
    }
}

impl<T: Write> Term<'_, T> {
    pub(crate) async fn raw(&mut self, b: &[u8]) -> Result<(), T::Error> {
        self.io.write_all(b).await
    }

    pub(crate) async fn write_str(&mut self, s: &str) -> Result<(), T::Error> {
        self.write_bytes(s.as_bytes()).await
    }

    /// Text that may not be valid UTF-8, or be cut inside a character.
    async fn write_bytes(&mut self, mut rest: &[u8]) -> Result<(), T::Error> {
        if !self.crlf {
            return self.io.write_all(rest).await;
        }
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

    /// After `ssh` / `bridge`: undo modes the other side may have set.
    /// Only on a terminal (not for `ssh board cmd` output).
    pub(crate) async fn restore_modes(&mut self) -> Result<(), T::Error> {
        if self.crlf { self.raw(SANE_TERMINAL).await } else { Ok(()) }
    }

    /// Terminal width in use (probed, or assumed).
    pub(crate) fn cols(&self) -> usize {
        self.view.cols()
    }

    /// Terminal height (probed, or assumed).
    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    /// Text on the command line, through the line view.
    async fn put(&mut self, text: &str) -> Result<(), T::Error> {
        let mut out = ViewOut::new();
        self.view.put(text, &mut out);
        self.raw(out.as_bytes()).await
    }

    async fn prompt(&mut self, user: &str) -> Result<(), T::Error> {
        let mut p = String::<128>::new();
        let _ = write!(p, "{}@{}> ", user, hostname());
        self.view.start();
        self.put(&p).await
    }

    /// Clear prompt + line (all rows) and draw them again with `line`.
    async fn redraw(&mut self, user: &str, line: &str) -> Result<(), T::Error> {
        let mut out = ViewOut::new();
        self.view.rewind(&mut out);
        self.raw(out.as_bytes()).await?;
        self.prompt(user).await?;
        self.put(line).await
    }

    /// Show an edit of the command line.
    async fn show(&mut self, action: Action, ed: &LineEditor) -> Result<(), T::Error> {
        let mut out = ViewOut::new();
        self.view.show(action, ed, &mut out);
        self.raw(out.as_bytes()).await
    }

    /// Move to the end of the command line, before other output.
    async fn go_to_end(&mut self) -> Result<(), T::Error> {
        let mut out = ViewOut::new();
        self.view.go_to_end(&mut out);
        self.raw(out.as_bytes()).await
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

/// Raw access (data pumps of `ssh` and `bridge`): buffered input first.
impl<T: ErrorType> ErrorType for Term<'_, T> {
    type Error = T::Error;
}

impl<T: Read> Read for Term<'_, T> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, T::Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Raw data: drop the LF of a CR LF Enter only if it has already
        // arrived with the CR; never hold back a later, real LF.
        if self.skip_lf {
            self.skip_lf = false;
            if self.in_pos < self.in_len && self.inbuf[self.in_pos] == b'\n' {
                self.in_pos += 1;
            }
        }
        if !self.fill().await? {
            return Ok(0);
        }
        let n = buf.len().min(self.in_len - self.in_pos);
        buf[..n].copy_from_slice(&self.inbuf[self.in_pos..self.in_pos + n]);
        self.in_pos += n;
        Ok(n)
    }
}

impl<T: Write> Write for Term<'_, T> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, T::Error> {
        self.io.write(buf).await
    }

    async fn flush(&mut self) -> Result<(), T::Error> {
        self.io.flush().await
    }
}

/// Read one line (for prompts). Returns `None` on Ctrl-C / Ctrl-D / EOF,
/// and, with a message, for more than `N` or non-ASCII characters.
/// With `echo == false` nothing is echoed (passwords).
pub(crate) async fn read_line<T: Read + Write, const N: usize>(
    t: &mut Term<'_, T>,
    echo: bool,
) -> Result<Option<String<N>>, T::Error> {
    let mut p = Prompt::<N>::new();
    let r = prompt_loop(t, &mut p, echo).await;
    let ok = matches!(r, Ok(true));
    if !ok {
        p.line_mut().as_mut_str().zeroize();
    }
    r?;
    if !ok {
        return Ok(None);
    }
    if p.too_long() {
        p.line_mut().as_mut_str().zeroize();
        out!(t, "input too long (max {} characters)\n", N);
        return Ok(None);
    }
    if p.non_ascii() {
        p.line_mut().as_mut_str().zeroize();
        out!(t, "only ASCII characters are supported here\n");
        return Ok(None);
    }
    Ok(Some(p.take()))
}

/// Feed keys to `p` until Enter (true) or cancel / EOF (false).
async fn prompt_loop<T: Read + Write, const N: usize>(
    t: &mut Term<'_, T>,
    p: &mut Prompt<N>,
    echo: bool,
) -> Result<bool, T::Error> {
    loop {
        let Some(b) = t.read_byte().await? else { return Ok(false) };
        match p.feed(b) {
            PromptAction::Done => {
                t.write_str("\n").await?;
                return Ok(true);
            }
            PromptAction::Cancel => {
                t.write_str("^C\n").await?;
                return Ok(false);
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
    let mut t = Term::new(io, true, crate::vt::COLS, crate::vt::ROWS);
    // Clear the screen only for a new login after a session, so messages
    // ("Login incorrect", "input too long", ^C) stay readable.
    let mut fresh = true;
    loop {
        if fresh {
            // Whatever the last session left behind (modes, charsets, colours).
            t.raw(RESET_TERMINAL).await?;
            out!(t, "STM32H753 SSH terminal ({})  {}\n", env!("CARGO_PKG_VERSION"), tty);
            fresh = false;
        }
        out!(t, "\n{} login: ", hostname());
        let Some(user) = read_line::<T, LOGIN_NAME_MAX>(&mut t, true).await? else { continue };
        out!(t, "Password: ");
        let Some(mut pw) = read_line::<T, PASSWORD_MAX>(&mut t, false).await? else {
            // Cancelled or too long: a failed attempt, with the same delay.
            out!(t, "Login incorrect\n");
            Timer::after_secs(LOGIN_FAIL_DELAY_S).await;
            continue;
        };
        // Evaluate both so timing does not reveal which one was wrong.
        let ok = crate::ssh::user_matches(&user) & crate::ssh::password_matches(ctx, &pw);
        pw.as_mut_str().zeroize();
        if ok {
            let who = Who { user: &user, tty, cols: crate::vt::COLS, rows: crate::vt::ROWS };
            interactive(&mut t, ctx, &who).await?;
            fresh = true;
        } else {
            out!(t, "\nLogin incorrect\n");
            Timer::after_secs(LOGIN_FAIL_DELAY_S).await;
        }
    }
}

/// Run a single command (`ssh admin@board status`). With a pty (`ssh -t`)
/// the output goes to a terminal in raw mode, as in an interactive shell.
pub async fn run_exec<T: Read + Write>(
    io: &mut T,
    ctx: &Ctx,
    who: &Who<'_>,
    cmd: &str,
    pty: bool,
) -> Result<(), T::Error> {
    let mut t = Term::new(io, pty, who.cols, who.rows);
    let _ = execute(&mut t, ctx, who, cmd.trim()).await?;
    Ok(())
}

/// Interactive shell; key handling is described at `LineEditor`.
pub async fn run_interactive<T: Read + Write>(io: &mut T, ctx: &Ctx, who: &Who<'_>) -> Result<(), T::Error> {
    let mut t = Term::new(io, true, who.cols, who.rows);
    interactive(&mut t, ctx, who).await
}

async fn interactive<T: Read + Write>(t: &mut Term<'_, T>, ctx: &Ctx, who: &Who<'_>) -> Result<(), T::Error> {
    let user = who.user;

    t.probe_size().await?;
    out!(t, "\nSTM32H753 SSH terminal ({})\nType 'help' for commands.\n\n", env!("CARGO_PKG_VERSION"));
    t.prompt(user).await?;

    let mut ed = LineEditor::new();
    loop {
        let Some(b) = t.read_byte().await? else {
            return Ok(()); // channel EOF
        };
        match ed.feed(b) {
            Action::Nothing => {}
            action @ (Action::Echo(_) | Action::Erase | Action::Delete | Action::Move(_)) => {
                t.show(action, &ed).await?;
            }
            Action::Bell => t.raw(b"\x07").await?,
            Action::Redraw => t.redraw(user, ed.line()).await?,
            Action::Submit => {
                t.go_to_end().await?;
                t.write_str("\n").await?;
                let cmd = ed.take_command();
                if !cmd.is_empty()
                    && let Flow::Exit = execute(t, ctx, who, &cmd).await?
                {
                    return Ok(());
                }
                t.prompt(user).await?;
            }
            Action::Cancel => {
                t.go_to_end().await?;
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
                t.put(ed.line()).await?;
                t.show(Action::Move(-(ed.tail().len() as isize)), &ed).await?;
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
  ping [-c count] <host>
                    check that a host answers (Ctrl-C stops)
  nslookup <name|address> [server]
                    ask a DNS server
  nc [-u] [-C] <host> <port>
                    send lines over TCP (-u: UDP; -C: end lines with CR LF)
  nc -z <host> <port>
                    check whether a TCP port is open
  nc -l [-u] [-C] <port>
                    wait for a connection (-u: for datagrams)
  uptime            time since boot
  date              current date and time
  ntp [on|off|sync|server <host>]
                    show / configure NTP time sync
  tz [+HH:MM|UTC]   show / set the local time offset
  who               active SSH sessions
  whoami            current user
  uart              list UART ports
  bridge <port> [baud] [8N1|8E1|8O1|8N2|7N1|7E1|7O1]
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
        "ping" => ping::cmd_ping(t, ctx, args).await?,
        "nslookup" => dns::cmd_nslookup(t, ctx, args).await?,
        "nc" => nc::cmd_nc(t, ctx, args).await?,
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
