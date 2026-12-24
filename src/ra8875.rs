//! RA8875 TFT controller (800x480) over 4-wire SPI, used in text mode.
//!
//! The character grid is 100 x 30 cells of 8x16 pixels using the internal
//! CGROM font (ISO 8859-1). Full-screen scrolling uses the RA8875 scroll
//! window (vertical offset register), so scrolling one line only redraws the
//! newly exposed row.
//!
//! Glyphs from the MCU-side font (16x16 full-width, 8x16 half-width) are drawn with the
//! BTE "MCU write with colour expansion" operation, which turns a 1 bpp
//! bitmap into foreground/background pixels inside the controller.
//!
//! Register values and the 800x480 panel timing follow the widely used
//! Adafruit RA8875 driver; the BTE sequence follows the RA8875 datasheet /
//! RAiO application note (not yet verified on hardware).

use defmt::{info, warn};
use embassy_stm32::gpio::Output;
use embassy_stm32::mode::Blocking;
use embassy_stm32::spi::Spi;
use embassy_stm32::spi::mode::Master;
use embassy_stm32::time::Hertz;
use embassy_time::{Duration, Instant, Timer, block_for};

pub const WIDTH: u16 = 800;
pub const HEIGHT: u16 = 480;
pub const CELL_W: u16 = 8;
pub const CELL_H: u16 = 16;

/// SPI clock before / after the RA8875 PLL is configured.
pub const SPI_INIT_HZ: u32 = 1_000_000;
pub const SPI_RUN_HZ: u32 = 4_000_000;

// SPI prefixes
const CMD_WRITE: u8 = 0x80;
const DATA_WRITE: u8 = 0x00;
const DATA_READ: u8 = 0x40;
const STATUS_READ: u8 = 0xC0;

// Registers
const PWRR: u8 = 0x01;
const MRWC: u8 = 0x02;
const PCSR: u8 = 0x04;
const SYSR: u8 = 0x10;
const HDWR: u8 = 0x14;
const HNDFTR: u8 = 0x15;
const HNDR: u8 = 0x16;
const HSTR: u8 = 0x17;
const HPWR: u8 = 0x18;
const VDHR0: u8 = 0x19;
const VNDR0: u8 = 0x1B;
const VSTR0: u8 = 0x1D;
const VPWR: u8 = 0x1F;
const FNCR0: u8 = 0x21;
const FNCR1: u8 = 0x22;
const HOFS0: u8 = 0x24;
const VOFS0: u8 = 0x26;
const FLDR: u8 = 0x29;
const F_CURXL: u8 = 0x2A;
const FWTSR: u8 = 0x2E;
const HSAW0: u8 = 0x30;
const VSAW0: u8 = 0x32;
const HEAW0: u8 = 0x34;
const VEAW0: u8 = 0x36;
const HSSW0: u8 = 0x38;
const VSSW0: u8 = 0x3A;
const HESW0: u8 = 0x3C;
const VESW0: u8 = 0x3E;
const MWCR0: u8 = 0x40;
const BECR0: u8 = 0x50;
const BECR1: u8 = 0x51;
const LTPR0: u8 = 0x52;
const HDBE0: u8 = 0x58;
const VDBE0: u8 = 0x5A;
const BEWR0: u8 = 0x5C;
const BEHR0: u8 = 0x5E;
const BGCR0: u8 = 0x60;
const FGCR0: u8 = 0x63;
const PLLC1: u8 = 0x88;
const PLLC2: u8 = 0x89;
const P1CR: u8 = 0x8A;
const P1DCR: u8 = 0x8B;
const MCLR: u8 = 0x8E;
const GPIOX: u8 = 0xC7;

/// Contents of register 0x00.
const CHIP_ID: u8 = 0x75;
/// Status polls (about 6 us each) before a wait counts as timed out.
const WAIT_POLLS: u32 = 1000;
/// Timeouts in a row after which a controller that still shows its ID is
/// given up as well.
const MAX_TIMEOUTS: u8 = 8;

/// RGB565 split into the RA8875 colour register fields (R 0-31, G 0-63, B 0-31).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub struct Ra8875 {
    spi: Spi<'static, Blocking, Master>,
    cs: Output<'static>,
    reset: Output<'static>,
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    text_mode: bool,
    /// `init` ran to its end (it can be cancelled half way).
    ready: bool,
    /// The controller stopped answering: transfers are skipped, so that
    /// drawing costs no time (every wait would run into its timeout, and
    /// they block all tasks).
    failed: bool,
    /// Waits timed out in a row.
    timeouts: u8,
}

#[derive(defmt::Format)]
pub enum InitError {
    NotFound(u8),
    Timeout,
}

impl Ra8875 {
    /// `reset` may be left unconnected on modules without a reset pin.
    pub fn new(spi: Spi<'static, Blocking, Master>, cs: Output<'static>, reset: Output<'static>) -> Self {
        Self { spi, cs, reset, fg: None, bg: None, text_mode: false, ready: false, failed: false, timeouts: 0 }
    }

    /// Whether it is initialised and has not stopped answering.
    pub fn usable(&self) -> bool {
        self.ready && !self.failed
    }

    /// Check that the controller is still there. (A second try, in case
    /// noise hit the first.)
    pub fn responds(&mut self) -> bool {
        self.usable() && (self.read_reg(0x00) == CHIP_ID || self.read_reg(0x00) == CHIP_ID)
    }

    /// Reset (hardware pulse, then software reset) and initialise the
    /// controller; leaves it in text mode, scroll offset 0, with the
    /// screen cleared to `bg`. Also brings back one that had failed.
    pub async fn init(&mut self, bg: Rgb) -> Result<(), InitError> {
        let d = self;
        d.ready = false;
        d.failed = false;
        d.timeouts = 0;
        (d.fg, d.bg, d.text_mode) = (None, None, false);

        set_freq(&mut d.spi, SPI_INIT_HZ);
        d.reset.set_low();
        Timer::after_millis(100).await;
        d.reset.set_high();
        Timer::after_millis(100).await;

        let id = d.read_reg(0x00);
        if id != CHIP_ID {
            return Err(InitError::NotFound(id));
        }

        // Software reset (PWRR bit 0). Some modules (e.g. EastRising
        // ER-TFTM050-3 on its SPI header) have only an RC power-on reset and
        // no reset pin, so after an MCU-only reset the controller would
        // still hold its old state.
        d.write_reg(PWRR, 0x01);
        d.write_reg(PWRR, 0x00);
        Timer::after_millis(1).await;

        // PLL: 20 MHz crystal -> system clock.
        d.write_reg(PLLC1, 0x0B);
        Timer::after_millis(1).await;
        d.write_reg(PLLC2, 0x02);
        Timer::after_millis(1).await;
        set_freq(&mut d.spi, SPI_RUN_HZ);

        d.write_reg(SYSR, 0x0C); // 16 bpp, 8-bit MCU interface

        // 800x480 timing
        let (hsync_nondisp, hsync_start, hsync_pw, hsync_ft) = (26u16, 32u16, 96u16, 0u16);
        let (vsync_nondisp, vsync_start, vsync_pw) = (32u16, 23u16, 2u16);
        d.write_reg(PCSR, 0x81); // PDATL, 2 clocks
        Timer::after_millis(1).await;
        d.write_reg(HDWR, (WIDTH / 8 - 1) as u8);
        d.write_reg(HNDFTR, hsync_ft as u8);
        d.write_reg(HNDR, ((hsync_nondisp - hsync_ft - 2) / 8) as u8);
        d.write_reg(HSTR, (hsync_start / 8 - 1) as u8);
        d.write_reg(HPWR, (hsync_pw / 8 - 1) as u8);
        d.write_reg16(VDHR0, HEIGHT - 1);
        d.write_reg16(VNDR0, vsync_nondisp - 1);
        d.write_reg16(VSTR0, vsync_start - 1);
        d.write_reg(VPWR, (vsync_pw - 1) as u8);

        // Active window = whole screen.
        d.write_reg16(HSAW0, 0);
        d.write_reg16(VSAW0, 0);
        d.write_reg16(HEAW0, WIDTH - 1);
        d.write_reg16(VEAW0, HEIGHT - 1);

        // Scroll window = whole screen, offset 0, both layers together.
        d.write_reg16(HSSW0, 0);
        d.write_reg16(VSSW0, 0);
        d.write_reg16(HESW0, WIDTH - 1);
        d.write_reg16(VESW0, HEIGHT - 1);
        d.write_reg(LTPR0, 0x00);
        d.write_reg16(HOFS0, 0);
        d.write_reg16(VOFS0, 0);

        // Display on, backlight (GPIOX enables the panel on Adafruit boards).
        d.write_reg(PWRR, 0x80);
        d.write_reg(GPIOX, 0x01);
        d.write_reg(P1CR, 0x80 | 0x0A); // PWM1 on, clk/1024
        d.write_reg(P1DCR, 0xFF);

        // Text mode, internal CGROM ISO 8859-1, 8x16, opaque background.
        d.set_text_mode(true);
        d.write_reg(FNCR0, 0x00);
        d.write_reg(FNCR1, 0x00);
        d.write_reg(FWTSR, 0x00);
        d.write_reg(FLDR, 0x00);

        d.clear(bg);
        if d.failed {
            return Err(InitError::Timeout);
        }
        d.ready = true;
        info!("RA8875 ready ({}x{} text)", WIDTH / CELL_W, HEIGHT / CELL_H);
        Ok(())
    }

    /// Clear the whole display memory to `bg`.
    pub fn clear(&mut self, bg: Rgb) {
        self.set_bg(bg);
        self.write_reg(MCLR, 0x80);
        self.wait_reg(MCLR, 0x80, Duration::from_millis(500));
    }

    /// Vertical scroll offset in pixels (0..HEIGHT).
    pub fn set_vscroll(&mut self, y: u16) {
        self.write_reg16(VOFS0, y % HEIGHT);
    }

    /// Draw `text` (CGROM codes) starting at a cell position in display memory.
    pub fn draw_text(&mut self, col: u16, mem_row: u16, fg: Rgb, bg: Rgb, text: &[u8]) {
        self.set_text_mode(true);
        self.set_fg(fg);
        self.set_bg(bg);
        self.write_reg16(F_CURXL, col * CELL_W);
        self.write_reg16(F_CURXL + 2, mem_row * CELL_H);
        self.command(MRWC);
        for &c in text {
            self.data(c);
            self.wait_busy();
        }
    }

    /// Draw a 1 bpp glyph, 16 rows high and 8 or 16 pixels wide (1 or 2
    /// bytes per row, MSB left), at cell `col` of display-memory row
    /// `mem_row`. A 16-pixel glyph covers two cells.
    pub fn draw_glyph(&mut self, col: u16, mem_row: u16, fg: Rgb, bg: Rgb, bitmap: &[u8]) {
        let width = if bitmap.len() == 16 { 8 } else { 16 };
        self.set_text_mode(false);
        self.set_fg(fg);
        self.set_bg(bg);
        self.write_reg16(HDBE0, col * CELL_W);
        self.write_reg16(VDBE0, mem_row * CELL_H); // bit 15 = 0: layer 1
        self.write_reg16(BEWR0, width);
        self.write_reg16(BEHR0, 16);
        // ROP field = start bit 7 (8-bit MCU data), operation 8 = MCU write
        // with colour expansion.
        self.write_reg(BECR1, 0x78);
        self.write_reg(BECR0, 0x80);
        self.command(MRWC);
        for &b in bitmap {
            self.data(b);
            self.wait_busy();
        }
        self.wait_bte();
    }

    fn set_text_mode(&mut self, on: bool) {
        if self.text_mode != on {
            self.write_reg(MWCR0, if on { 0x80 } else { 0x00 });
            self.text_mode = on;
        }
    }

    /// Wait until a BTE operation has finished (status bit 6).
    fn wait_bte(&mut self) {
        self.wait_status(0x40);
    }

    fn set_fg(&mut self, c: Rgb) {
        if self.fg != Some(c) {
            self.write_reg(FGCR0, c.0);
            self.write_reg(FGCR0 + 1, c.1);
            self.write_reg(FGCR0 + 2, c.2);
            self.fg = Some(c);
        }
    }

    fn set_bg(&mut self, c: Rgb) {
        if self.bg != Some(c) {
            self.write_reg(BGCR0, c.0);
            self.write_reg(BGCR0 + 1, c.1);
            self.write_reg(BGCR0 + 2, c.2);
            self.bg = Some(c);
        }
    }

    // ---- low level -------------------------------------------------------

    /// Reads as 0 ("not busy") once the controller has failed.
    fn xfer(&mut self, prefix: u8, byte: u8) -> u8 {
        if self.failed {
            return 0;
        }
        let mut buf = [prefix, byte];
        self.cs.set_low();
        let _ = self.spi.blocking_transfer_in_place(&mut buf);
        self.cs.set_high();
        buf[1]
    }

    fn command(&mut self, reg: u8) {
        self.xfer(CMD_WRITE, reg);
    }

    fn data(&mut self, v: u8) {
        self.xfer(DATA_WRITE, v);
    }

    fn write_reg(&mut self, reg: u8, v: u8) {
        self.command(reg);
        self.data(v);
    }

    /// Write a 16-bit value to `reg` (low byte) and `reg + 1` (high byte).
    fn write_reg16(&mut self, reg: u8, v: u16) {
        self.write_reg(reg, v as u8);
        self.write_reg(reg + 1, (v >> 8) as u8);
    }

    fn read_reg(&mut self, reg: u8) -> u8 {
        self.command(reg);
        self.xfer(DATA_READ, 0)
    }

    fn status(&mut self) -> u8 {
        self.xfer(STATUS_READ, 0)
    }

    /// Wait until the memory write (font draw) has finished.
    fn wait_busy(&mut self) {
        self.wait_status(0x80);
    }

    /// Wait until the `busy` bit of the status is clear.
    fn wait_status(&mut self, busy: u8) {
        for _ in 0..WAIT_POLLS {
            if self.status() & busy == 0 {
                self.timeouts = 0;
                return;
            }
        }
        warn!("RA8875 busy timeout (status bit {=u8:#x})", busy);
        self.timeouts += 1;
        if self.timeouts >= MAX_TIMEOUTS || self.read_reg(0x00) != CHIP_ID {
            self.failed = true;
        } else {
            // Slow but there: go on with the memory write.
            self.command(MRWC);
        }
    }

    fn wait_reg(&mut self, reg: u8, mask: u8, timeout: Duration) {
        let start = Instant::now();
        while self.read_reg(reg) & mask != 0 {
            if start.elapsed() > timeout {
                warn!("RA8875 reg {=u8:#x} timeout", reg);
                self.failed = true;
                return;
            }
            block_for(Duration::from_micros(100));
        }
    }
}

fn set_freq(spi: &mut Spi<'static, Blocking, Master>, hz: u32) {
    let mut cfg = embassy_stm32::spi::Config::default();
    cfg.frequency = Hertz(hz);
    cfg.mode = embassy_stm32::spi::MODE_0;
    let _ = spi.set_config(&cfg);
}
