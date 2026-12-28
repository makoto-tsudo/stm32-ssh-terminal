//! Stand-alone terminal: RA8875 LCD + keyboard, running the built-in shell
//! (with a login prompt) on the board itself.
//!
//! Input path:  keyboard source -> HID boot report -> `KeyboardState` -> INPUT pipe
//! Output path: shell writes -> `Vt` (emulator) -> render -> RA8875
//!
//! The keyboard source is pluggable: `ch9350_task` today; a USB host task
//! only needs to call `KeyboardInput::report()` with boot reports.

use core::convert::Infallible;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_futures::select::{Either, select};
use embassy_futures::yield_now;
use embassy_stm32::gpio::Output;
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::Spi;
use embassy_stm32::spi::mode::Master;
use embassy_stm32::usart::BufferedUart;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::pipe::Pipe;
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{ErrorType, Read, Write};

use crate::ch9350;
use crate::jfont::{self, Font};
use crate::ctx::Ctx;
use crate::keyboard::{KeyboardState, Layout, Out};
use crate::ra8875::{CELL_H, Ra8875, Rgb};
use crate::vt::{self, ROWS, Vt};
use term_core::render::{self, Op};

/// Japanese 16x16 font embedded by build.rs (empty if fonts/jfont16.bin
/// was not present at build time).
static FONT_DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/jfont16.bin"));

pub fn font() -> Font<'static> {
    Font::new(FONT_DATA).unwrap_or(Font::empty())
}

/// Draw Latin-1 from the 8x16 font as well, so that all text uses the
/// Shinonome design. Off by default: the CGROM is much faster (one byte per
/// character instead of a 16-byte bitmap).
const LATIN1_FROM_FONT: bool = false;

/// Use the RA8875 scroll window for full-screen scrolling. Set to false to
/// redraw the whole screen instead (slower) if scrolling looks wrong.
const HW_SCROLL: bool = true;

/// How often to check that the LCD is there, and to try to get it back.
const LCD_CHECK: Duration = Duration::from_secs(3);

const REPEAT_DELAY: Duration = Duration::from_millis(500);
const REPEAT_RATE: Duration = Duration::from_millis(33);

/// Bytes typed on the local keyboard (and terminal replies), read by the shell.
static INPUT: Pipe<CriticalSectionRawMutex, 256> = Pipe::new();

/// Queue keyboard bytes / terminal replies for the shell, all or nothing:
/// `Pipe::try_write` stops at the end of its ring buffer, which would cut
/// an escape sequence in two. (Producers run on one executor, so nothing
/// can write between the check and the write.)
fn push_input(bytes: &[u8]) {
    if INPUT.free_capacity() >= bytes.len() {
        // At most two pieces: the end of the ring, then its start.
        let mut rest = bytes;
        while let Ok(n) = INPUT.try_write(rest) {
            rest = &rest[n..];
            if rest.is_empty() || n == 0 {
                break;
            }
        }
    }
}

/// The RA8875 answered at boot / answers now.
static LCD_FOUND: AtomicBool = AtomicBool::new(false);
static LCD_OK: AtomicBool = AtomicBool::new(false);
static KBD_REPORTS: AtomicU32 = AtomicU32::new(0);
static KBD_ERRORS: AtomicU32 = AtomicU32::new(0);
static KBD_RESYNCS: AtomicU32 = AtomicU32::new(0);
static LAYOUT_JIS: AtomicBool = AtomicBool::new(true);
/// DECCKM state of the LCD terminal, copied from `Vt` for the keyboard task.
static APP_CURSOR: AtomicBool = AtomicBool::new(false);

fn app_cursor() -> bool {
    APP_CURSOR.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LcdState {
    /// Not found at boot: not used until the next restart.
    Absent,
    Ok,
    /// Stopped answering; tried again every `LCD_CHECK`.
    Lost,
}

pub fn lcd_state() -> LcdState {
    match (LCD_FOUND.load(Ordering::Relaxed), LCD_OK.load(Ordering::Relaxed)) {
        (false, _) => LcdState::Absent,
        (true, true) => LcdState::Ok,
        (true, false) => LcdState::Lost,
    }
}

/// Keyboard input counters since boot.
pub struct KbdStats {
    /// HID reports received.
    pub reports: u32,
    /// CH9350L frames with a bad checksum.
    pub errors: u32,
    /// Frame headers from the CH9350L followed by an unknown command or a
    /// bad length (line noise, or a frame type the parser does not know).
    pub resyncs: u32,
}

pub fn kbd_stats() -> KbdStats {
    KbdStats {
        reports: KBD_REPORTS.load(Ordering::Relaxed),
        errors: KBD_ERRORS.load(Ordering::Relaxed),
        resyncs: KBD_RESYNCS.load(Ordering::Relaxed),
    }
}

pub fn layout() -> Layout {
    if LAYOUT_JIS.load(Ordering::Relaxed) { Layout::Jis } else { Layout::Us }
}

pub fn set_layout(l: Layout) {
    LAYOUT_JIS.store(l == Layout::Jis, Ordering::Relaxed);
}

/// 16-colour palette (xterm-like), as RA8875 colour register values.
const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb(r >> 3, g >> 2, b >> 3)
}
const PALETTE: [Rgb; 16] = [
    rgb(0x00, 0x00, 0x00),
    rgb(0xcd, 0x00, 0x00),
    rgb(0x00, 0xcd, 0x00),
    rgb(0xcd, 0xcd, 0x00),
    rgb(0x3b, 0x78, 0xff),
    rgb(0xcd, 0x00, 0xcd),
    rgb(0x00, 0xcd, 0xcd),
    rgb(0xe5, 0xe5, 0xe5),
    rgb(0x7f, 0x7f, 0x7f),
    rgb(0xff, 0x00, 0x00),
    rgb(0x00, 0xff, 0x00),
    rgb(0xff, 0xff, 0x00),
    rgb(0x5c, 0x5c, 0xff),
    rgb(0xff, 0x00, 0xff),
    rgb(0x00, 0xff, 0xff),
    rgb(0xff, 0xff, 0xff),
];

// ------------------------------------------------------------------ output

/// The LCD terminal as an `embedded_io_async` stream for the shell.
pub struct LocalTty {
    vt: Vt,
    lcd: Ra8875,
    /// Display-memory row currently shown at the top of the screen.
    top: usize,
    /// Cell where the cursor block is currently drawn.
    cursor_drawn: Option<(usize, usize)>,
    font: Font<'static>,
    /// Next `check_lcd`.
    check_at: Instant,
    /// The LCD is back, but not all of the screen is drawn yet.
    redraw: bool,
}

/// Output interpreted before other tasks get a turn: some sequences move
/// the whole screen with a few bytes.
const FEED_CHUNK: usize = 64;

/// Screen colour after `Ra8875::init`, the same as after `Vt::new`.
const LCD_BG: Rgb = PALETTE[vt::DEFAULT_BG as usize];

impl LocalTty {
    fn new(lcd: Ra8875) -> Self {
        Self {
            vt: Vt::new(),
            lcd,
            top: 0,
            cursor_drawn: None,
            font: font(),
            check_at: Instant::now() + LCD_CHECK,
            redraw: false,
        }
    }

    /// If the LCD no longer answers (cable, power), try to initialise it
    /// again. The emulator keeps running meanwhile, so the screen comes
    /// back with its current contents.
    async fn check_lcd(&mut self) {
        self.check_at = Instant::now() + LCD_CHECK;
        if self.lcd.responds() {
            return;
        }
        if LCD_OK.swap(false, Ordering::Relaxed) {
            warn!("RA8875 stopped answering; trying again every {} s", LCD_CHECK.as_secs());
        }
        if self.lcd.init(LCD_BG).await.is_ok() {
            // Everything is drawn anew, from scroll offset 0.
            self.top = 0;
            self.cursor_drawn = None;
            self.vt.take_scrolled();
            self.vt.mark_all_dirty();
            self.redraw = true;
            LCD_OK.store(true, Ordering::Relaxed);
        }
    }

    /// Bring the LCD up to date with the emulator.
    ///
    /// SPI to the RA8875 is blocking and everything (SSH, network, UART
    /// bridges) runs on one executor: a screen of wide glyphs takes about a
    /// second. So give the other tasks a turn after every row.
    async fn render(&mut self) {
        let scrolled = self.vt.take_scrolled();
        if !self.lcd.usable() {
            return; // `check_lcd` has everything drawn once it is back
        }
        if scrolled > 0 {
            if HW_SCROLL {
                self.top = (self.top + scrolled) % ROWS;
                self.lcd.set_vscroll(self.top as u16 * CELL_H);
            } else {
                self.vt.mark_all_dirty();
            }
        }
        // Repaint the old cursor cell (it moved up with any scroll).
        if let Some((r, c)) = self.cursor_drawn.take()
            && let Some(r) = r.checked_sub(if HW_SCROLL { scrolled } else { 0 })
        {
            self.draw_cells(r, c, c + 1, false);
        }
        for row in 0..ROWS {
            let dirty = self.vt.take_dirty(row);
            if dirty == 0 {
                continue;
            }
            let bits = render::with_wide_partners(&self.vt, row, dirty);
            for (start, end) in render::runs(bits) {
                self.draw_cells(row, start, end, false);
            }
            yield_now().await;
        }
        if self.vt.cursor_visible {
            let (r, c) = (self.vt.cursor_y, self.vt.cursor_x);
            self.draw_cells(r, c, c + 1, true);
            self.cursor_drawn = Some((r, c));
        }
        self.redraw = false;
    }

    /// Draw cells [from, to) of a logical row: runs of Latin-1 cells with the
    /// same colours through the CGROM, other characters as font glyphs.
    fn draw_cells(&mut self, row: usize, from: usize, to: usize, inverse: bool) {
        let mem_row = ((self.top + row) % ROWS) as u16;
        let (lcd, font) = (&mut self.lcd, &self.font);
        // Whether a narrow character is drawn from the RA8875 CGROM.
        let cgrom = |ch: u16| ch < 0x100 && !(LATIN1_FROM_FONT && font.narrow(ch).is_some());
        let colour = |i: u8| PALETTE[usize::from(i & 15)];
        render::plan(&self.vt, row, from, to, inverse, cgrom, |op| match op {
            Op::Wide { col, ch, fg, bg } => {
                let glyph = ch.and_then(|ch| font.glyph(ch)).unwrap_or(&jfont::TOFU);
                lcd.draw_glyph(col as u16, mem_row, colour(fg), colour(bg), glyph);
            }
            Op::Narrow { col, ch, fg, bg } => match font.narrow_or_similar(ch) {
                Some(g) => lcd.draw_glyph(col as u16, mem_row, colour(fg), colour(bg), g),
                None => lcd.draw_text(col as u16, mem_row, colour(fg), colour(bg), &[jfont::ascii_approx(ch)]),
            },
            Op::Text { col, text, fg, bg } => lcd.draw_text(col as u16, mem_row, colour(fg), colour(bg), text),
        });
    }
}

impl ErrorType for LocalTty {
    type Error = Infallible;
}

impl Write for LocalTty {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Infallible> {
        // (Drawn by the next read, should this write be dropped halfway.)
        self.redraw = true;
        for chunk in buf.chunks(FEED_CHUNK) {
            self.vt.feed(chunk);
            APP_CURSOR.store(self.vt.app_cursor, Ordering::Relaxed);
            if !self.vt.replies.is_empty() {
                push_input(&self.vt.replies);
                self.vt.replies.clear();
            }
            yield_now().await;
        }
        if Instant::now() >= self.check_at {
            self.check_lcd().await;
        }
        self.render().await;
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

impl Read for LocalTty {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Infallible> {
        loop {
            // (Again if this read was cancelled while drawing.)
            if self.redraw {
                self.render().await;
            }
            match select(INPUT.read(buf), Timer::at(self.check_at)).await {
                Either::First(n) => return Ok(n),
                Either::Second(()) => self.check_lcd().await,
            }
        }
    }
}

#[embassy_executor::task]
pub async fn lcd_task(
    ctx: &'static Ctx,
    spi: Spi<'static, Blocking, Master>,
    cs: Output<'static>,
    reset: Output<'static>,
) -> ! {
    let mut lcd = Ra8875::new(spi, cs, reset);
    if let Err(e) = lcd.init(LCD_BG).await {
        warn!("RA8875 not found ({:?}); local terminal disabled", e);
        loop {
            Timer::after_secs(3600).await;
        }
    }
    LCD_FOUND.store(true, Ordering::Relaxed);
    LCD_OK.store(true, Ordering::Relaxed);
    let mut tty = LocalTty::new(lcd);
    loop {
        // Infallible I/O: the login loop only returns on a bug.
        let _ = crate::shell::login_loop(&mut tty, ctx, "tty1").await;
    }
}

// ------------------------------------------------------------------- input

/// Shared HID report -> bytes step, used by every keyboard source.
pub struct KeyboardInput {
    state: KeyboardState,
}

impl KeyboardInput {
    pub const fn new() -> Self {
        Self { state: KeyboardState::new() }
    }

    /// Returns true if a different key (or none) is now the one to
    /// auto-repeat, i.e. the repeat delay starts over.
    pub fn report(&mut self, r: &[u8; 8]) -> bool {
        KBD_REPORTS.fetch_add(1, Ordering::Relaxed);
        let before = self.state.repeat_key();
        let mut out = Out::new();
        self.state.report(r, layout(), app_cursor(), &mut out);
        push_input(&out);
        self.state.repeat_key() != before
    }

    pub fn repeat(&mut self) {
        let mut out = Out::new();
        self.state.repeat(layout(), app_cursor(), &mut out);
        push_input(&out);
    }

    /// See `KeyboardState::report_lost`.
    pub fn report_lost(&mut self) {
        self.state.report_lost();
    }

    pub fn is_repeating(&self) -> bool {
        self.state.is_repeating()
    }
}

/// CH9350L keyboard source on a UART (115200 8N1, module in state 0..4).
#[embassy_executor::task]
pub async fn ch9350_task(mut uart: BufferedUart<'static>) -> ! {
    info!("CH9350L keyboard input on UART4 (115200 8N1)");
    let mut parser = ch9350::Parser::new();
    let mut kbd = KeyboardInput::new();
    let mut buf = [0u8; 64];
    let mut repeat_at = Instant::now();

    loop {
        // While a key is held, also wake up for auto-repeat.
        let read = uart.read(&mut buf);
        let r = if kbd.is_repeating() {
            match select(read, Timer::at(repeat_at)).await {
                Either::First(r) => r,
                Either::Second(()) => {
                    kbd.repeat();
                    // If drawing held us up, do not catch up with a burst
                    // of repeats: carry on at the normal rate from now.
                    repeat_at = (repeat_at + REPEAT_RATE).max(Instant::now() + REPEAT_RATE / 2);
                    continue;
                }
            }
        } else {
            read.await
        };
        // (The buffered driver never returns line errors; it only logs them.)
        if let Ok(n) = r {
            for &b in &buf[..n] {
                let errors = parser.stats.checksum_errors;
                // Only a newly held key restarts the delay: other reports
                // (modifiers, a second key, idle repeats) must not.
                if let Some(report) = parser.push(b)
                    && kbd.report(&report)
                {
                    repeat_at = Instant::now() + REPEAT_DELAY;
                }
                if parser.stats.checksum_errors != errors {
                    kbd.report_lost();
                }
            }
        }
        KBD_ERRORS.store(parser.stats.checksum_errors, Ordering::Relaxed);
        KBD_RESYNCS.store(parser.stats.resyncs, Ordering::Relaxed);
    }
}
