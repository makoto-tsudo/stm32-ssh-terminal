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
use crate::vt::{self, COLS, NARROW, ROWS, Vt, WIDE_L, WIDE_R};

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

const REPEAT_DELAY: Duration = Duration::from_millis(500);
const REPEAT_RATE: Duration = Duration::from_millis(33);

/// Bytes typed on the local keyboard (and terminal replies), read by the shell.
static INPUT: Pipe<CriticalSectionRawMutex, 256> = Pipe::new();

pub static LCD_OK: AtomicBool = AtomicBool::new(false);
pub static KBD_REPORTS: AtomicU32 = AtomicU32::new(0);
pub static KBD_ERRORS: AtomicU32 = AtomicU32::new(0);
static LAYOUT_JIS: AtomicBool = AtomicBool::new(true);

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
}

impl LocalTty {
    fn new(lcd: Ra8875) -> Self {
        Self { vt: Vt::new(), lcd, top: 0, cursor_drawn: None, font: font() }
    }

    fn render(&mut self) {
        let scrolled = self.vt.take_scrolled();
        if scrolled > 0 {
            if HW_SCROLL {
                self.top = (self.top + scrolled) % ROWS;
                self.lcd.set_vscroll(self.top as u16 * CELL_H);
            } else {
                self.vt.mark_all_dirty();
            }
        }
        // Repaint the old cursor cell (it moved up with any scroll).
        if let Some((r, c)) = self.cursor_drawn.take() {
            if let Some(r) = r.checked_sub(if HW_SCROLL { scrolled } else { 0 }) {
                self.draw_cells(r, c, c + 1, false);
            }
        }
        for row in 0..ROWS {
            let dirty = self.vt.take_dirty(row);
            let mut bits = self.with_partners(row, dirty);
            while bits != 0 {
                let start = bits.trailing_zeros() as usize;
                let run = (!(bits >> start)).trailing_zeros() as usize;
                let end = (start + run).min(COLS);
                self.draw_cells(row, start, end, false);
                bits &= !(((1u128 << (end - start)) - 1) << start);
            }
        }
        if self.vt.cursor_visible {
            let (r, c) = (self.vt.cursor_y, self.vt.cursor_x);
            self.draw_cells(r, c, c + 1, true);
            self.cursor_drawn = Some((r, c));
        }
    }

    /// Whether a narrow character is drawn from the RA8875 CGROM.
    fn cgrom(&self, ch: u16) -> bool {
        ch < 0x100 && !(LATIN1_FROM_FONT && self.font.narrow(ch).is_some())
    }

    /// Add the other half of every wide character touched by `bits`.
    fn with_partners(&self, row: usize, mut bits: u128) -> u128 {
        let mut scan = bits;
        while scan != 0 {
            let c = scan.trailing_zeros() as usize;
            scan &= scan - 1;
            match self.vt.cell(row, c).width {
                WIDE_L if c + 1 < COLS => bits |= 1 << (c + 1),
                WIDE_R if c > 0 => bits |= 1 << (c - 1),
                _ => {}
            }
        }
        bits
    }

    /// Draw cells [from, to) of a logical row: runs of Latin-1 cells with the
    /// same colours through the CGROM, other characters as font glyphs.
    fn draw_cells(&mut self, row: usize, from: usize, to: usize, inverse: bool) {
        let mem_row = ((self.top + row) % ROWS) as u16;
        // Never start or end in the middle of a wide character.
        let mut col = if from > 0 && self.vt.cell(row, from).width == WIDE_R { from - 1 } else { from };
        let to = if to < COLS && to > 0 && self.vt.cell(row, to - 1).width == WIDE_L { to + 1 } else { to };
        while col < to {
            let first = self.vt.cell(row, col);
            let (fg, bg) = if inverse { (first.bg, first.fg) } else { (first.fg, first.bg) };
            let (fg, bg) = (PALETTE[usize::from(fg & 15)], PALETTE[usize::from(bg & 15)]);
            if first.width != NARROW {
                // WIDE_R here only if its left half is missing (should not happen).
                let glyph = if first.width == WIDE_L {
                    self.font.glyph(first.ch).unwrap_or(&jfont::TOFU)
                } else {
                    &jfont::TOFU
                };
                self.lcd.draw_glyph(col as u16, mem_row, fg, bg, glyph);
                col += 2;
                continue;
            }
            if !self.cgrom(first.ch) {
                match self.font.narrow_or_similar(first.ch) {
                    Some(g) => self.lcd.draw_glyph(col as u16, mem_row, fg, bg, g),
                    None => self.lcd.draw_text(col as u16, mem_row, fg, bg, &[jfont::ascii_approx(first.ch)]),
                }
                col += 1;
                continue;
            }
            let mut text = [0u8; COLS];
            let mut n = 0;
            while col + n < to {
                let c = self.vt.cell(row, col + n);
                if c.width != NARROW || !self.cgrom(c.ch) || c.fg != first.fg || c.bg != first.bg {
                    break;
                }
                text[n] = c.ch as u8;
                n += 1;
            }
            self.lcd.draw_text(col as u16, mem_row, fg, bg, &text[..n]);
            col += n;
        }
    }
}

impl ErrorType for LocalTty {
    type Error = Infallible;
}

impl Write for LocalTty {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Infallible> {
        self.vt.feed(buf);
        if !self.vt.replies.is_empty() {
            let _ = INPUT.try_write(&self.vt.replies);
            self.vt.replies.clear();
        }
        self.render();
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

impl Read for LocalTty {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Infallible> {
        Ok(INPUT.read(buf).await)
    }
}

#[embassy_executor::task]
pub async fn lcd_task(
    ctx: &'static Ctx,
    spi: Spi<'static, Blocking, Master>,
    cs: Output<'static>,
    reset: Output<'static>,
) -> ! {
    let lcd = match Ra8875::init(spi, cs, reset, PALETTE[usize::from(vt::DEFAULT_BG)]).await {
        Ok(l) => l,
        Err(e) => {
            warn!("RA8875 not found ({:?}); local terminal disabled", e);
            loop {
                Timer::after_secs(3600).await;
            }
        }
    };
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

    pub fn report(&mut self, r: &[u8; 8]) {
        KBD_REPORTS.fetch_add(1, Ordering::Relaxed);
        let mut out = Out::new();
        self.state.report(r, layout(), vt::APP_CURSOR.load(Ordering::Relaxed), &mut out);
        let _ = INPUT.try_write(&out);
    }

    pub fn repeat(&mut self) {
        let mut out = Out::new();
        self.state.repeat(layout(), vt::APP_CURSOR.load(Ordering::Relaxed), &mut out);
        let _ = INPUT.try_write(&out);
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
    let mut uart_errors = 0u32;

    loop {
        // While a key is held, also wake up for auto-repeat.
        let read = uart.read(&mut buf);
        let r = if kbd.is_repeating() {
            match select(read, Timer::at(repeat_at)).await {
                Either::First(r) => r,
                Either::Second(()) => {
                    kbd.repeat();
                    repeat_at += REPEAT_RATE;
                    continue;
                }
            }
        } else {
            read.await
        };
        match r {
            Ok(n) => {
                for &b in &buf[..n] {
                    if let Some(report) = parser.push(b) {
                        kbd.report(&report);
                        repeat_at = Instant::now() + REPEAT_DELAY;
                    }
                }
            }
            Err(e) => {
                uart_errors += 1;
                warn!("CH9350 uart: {:?}", e);
            }
        }
        KBD_ERRORS.store(parser.stats.checksum_errors + uart_errors, Ordering::Relaxed);
    }
}
